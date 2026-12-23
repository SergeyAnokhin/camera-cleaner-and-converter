//! Stage `escalate` (docs/design.md §4 step 6, §7): doubtful clips of the detector go to AI.
//! READ ONLY on the share.
//!
//! Queue: clips whose *detector* verdict is `unsure` (an animal of unknown species, a weak box,
//! a night blob). Nine clips of one epoch make one picture (`grid.rs`). Two passes:
//!
//! 1. **Ollama** on this PC (free, slow) answers every doubtful clip.
//! 2. **Cloud** (Gemini) gets what the local model could not decide and what matters most
//!    (a possible predator), only frames on which the local detector sees no person (`people.rs`),
//!    and only while the money spent stays under the hard cap. `cloud = "dry"` (default) builds the pictures and the
//!    forecast but sends nothing.
//!
//! Every request is written before it is sent (the reserved cost counts against the budget) and
//! completed right after, every answer right after its request: the stage resumes where it stopped.

use crate::ai::{self, Cell};
use crate::config::Config;
use crate::grid;
use crate::motion::AnErr;
use crate::people::{self, Gate};
use crate::providers::{self, Provider};
use crate::stage::{share_alive, wait_for_share, StageJob, Unit};
use crate::{db, sys};
use rusqlite::{params, Connection};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Seconds per local request when nothing has been measured yet.
pub const DEFAULT_OLLAMA_SECS: f64 = 120.0;
const PER_GRID: usize = 9;

/// A doubtful clip as the stage needs it.
#[derive(Clone, Debug)]
pub struct Item {
    pub camera_id: i64,
    pub camera: String,
    pub path: String,
    pub ts: i64,
    pub epoch_id: i64,
    pub role: String,
    pub dhash: String,
    /// The detector's best class (a person-like box keeps a clip local).
    pub cls: Option<String>,
    pub t: f64,
    pub bbox: Option<[f32; 4]>,
    pub map: Option<Vec<u8>>,
    /// The epoch's method (stage M5): its question version, threshold and distrusted classes.
    pub method: crate::method::Method,
    /// The frame of this clip was shown to the person gate and nobody is on it. Set only where the
    /// picture is built (`picture`); without it nothing leaves the PC.
    pub clean: bool,
}

impl Item {
    pub fn pver(&self) -> &str {
        self.method.prompt()
    }
}

impl Item {
    pub fn person_like(&self) -> bool {
        self.cls.as_deref() == Some("person")
    }
}

/// Clips whose detector verdict is doubtful, most important first. `epochs` = only these.
pub fn queue(conn: &Connection, epochs: Option<&[i64]>) -> rusqlite::Result<Vec<Item>> {
    let mut st = conn.prepare(
        "SELECT d.camera_id, c.name, d.path, d.ts, d.epoch_id, e.role, d.hash, coalesce(json_extract(d.yolo,'$.prio'), d.prio),
                coalesce(json_extract(d.yolo,'$.cls'), d.cls), d.t, d.x0, d.y0, d.x1, d.y1, m.peak, m.map, e.method
         FROM detect d JOIN cameras c ON c.id=d.camera_id JOIN epochs e ON e.id=d.epoch_id
         JOIN files f ON f.camera_id=d.camera_id AND f.path=d.path AND f.missing=0
         LEFT JOIN motion m ON m.camera_id=d.camera_id AND m.path=d.path
         WHERE d.state=1 AND e.role<>'' AND (coalesce(json_extract(d.yolo,'$.verdict'), d.verdict)='unsure'
                OR (coalesce(json_extract(d.yolo,'$.verdict'), d.verdict)='animal' AND e.role='coop'))
         ORDER BY 8, d.epoch_id, d.ts",
    )?;
    let rows = st.query_map([], |r| {
        let b = (r.get::<_, Option<f64>>(10)?, r.get::<_, Option<f64>>(11)?, r.get::<_, Option<f64>>(12)?, r.get::<_, Option<f64>>(13)?);
        Ok(Item {
            camera_id: r.get(0)?,
            camera: r.get(1)?,
            path: r.get(2)?,
            ts: r.get(3)?,
            epoch_id: r.get(4)?,
            role: r.get(5)?,
            dhash: r.get(6)?,
            cls: r.get(8)?,
            t: r.get::<_, Option<f64>>(9)?.or(r.get::<_, Option<f64>>(14)?).unwrap_or(1.0),
            bbox: match b {
                (Some(a), Some(b), Some(c), Some(d)) => Some([a as f32, b as f32, c as f32, d as f32]),
                _ => None,
            },
            map: r.get(15)?,
            method: crate::method::Method::parse(&r.get::<_, String>(16)?),
            clean: false,
        })
    })?;
    let mut out = Vec::new();
    for r in rows {
        let it = r?;
        if epochs.is_none_or(|ids| ids.contains(&it.epoch_id)) {
            out.push(it);
        }
    }
    Ok(out)
}

fn answered(conn: &Connection, it: &Item, provider: &str, model: &str) -> rusqlite::Result<bool> {
    conn.query_row(
        "SELECT count(*) FROM ai_verdicts WHERE camera_id=?1 AND path=?2 AND provider=?3 AND model=?4 AND pver=?5 AND dhash=?6",
        params![it.camera_id, it.path, provider, model, it.pver(), it.dhash],
        |r| r.get::<_, i64>(0),
    )
    .map(|n| n > 0)
}

/// The clip sits in a cloud request still waiting for its answer (batch mode).
fn in_batch(conn: &Connection, it: &Item, model: &str) -> rusqlite::Result<bool> {
    conn.query_row(
        "SELECT count(*) FROM ai_batch_items i JOIN ai_requests r ON r.id=i.request_id
         WHERE r.state='batch' AND r.provider='gemini' AND r.model=?1 AND i.camera_id=?2 AND i.path=?3 AND i.pver=?4 AND i.dhash=?5",
        params![model, it.camera_id, it.path, it.pver(), it.dhash],
        |r| r.get::<_, i64>(0),
    )
    .map(|n| n > 0)
}

/// Doubtful clips of an epoch the local model has not answered in the epoch's question version.
pub fn unanswered(conn: &Connection, cfg: &Config, epoch_id: i64) -> rusqlite::Result<usize> {
    let mut n = 0;
    for it in queue(conn, Some(&[epoch_id]))? {
        if !answered(conn, &it, "ollama", &cfg.ai.ollama.model)? {
            n += 1;
        }
    }
    Ok(n)
}

/// The local answer about this detector result: (class, decides under the epoch's method).
fn local_answer(conn: &Connection, it: &Item) -> rusqlite::Result<Option<(String, bool)>> {
    use rusqlite::OptionalExtension;
    conn.query_row(
        "SELECT cls, conf, resolved FROM ai_verdicts WHERE camera_id=?1 AND path=?2 AND provider='ollama' AND dhash=?3 ORDER BY id DESC LIMIT 1",
        params![it.camera_id, it.path, it.dhash],
        |r| Ok((r.get::<_, String>(0)?, r.get::<_, Option<f64>>(1)?, r.get::<_, i64>(2)? == 1)),
    )
    .optional()
    .map(|o| o.map(|(cls, conf, res)| {
        let ok = ai::decides("ollama", &cls, conf, res, &it.method);
        (cls, ok)
    }))
}

/// Why a clip does not go to the cloud (`None` = it is a cloud candidate).
pub fn cloud_skip(conn: &Connection, cfg: &Config, it: &Item, refusals: &HashMap<i64, Option<String>>) -> rusqlite::Result<Option<&'static str>> {
    if refusals.get(&it.epoch_id).cloned().flatten().is_some() {
        return Ok(Some("epoch"));
    }
    if it.person_like() {
        return Ok(Some("person"));
    }
    if answered(conn, it, "gemini", &cfg.ai.gemini.model)? {
        return Ok(Some("done"));
    }
    // Already sent in a batch that Google has not answered yet: asking again would pay twice.
    if in_batch(conn, it, &cfg.ai.gemini.model)? {
        return Ok(Some("batch"));
    }
    // Decided locally, and not a predator (a predator is worth a second, better opinion).
    if let Some((cls, true)) = local_answer(conn, it)? {
        if cls != "predator" {
            return Ok(Some("local"));
        }
    }
    Ok(None)
}

/// Sends a picture to a provider. A cloud provider is refused unless the cloud is switched on
/// and **every** clip of the picture comes from an epoch that may leave the PC — checked here, on
/// the epoch rows as they are at this moment, whatever the caller selected.
pub fn ask_checked(conn: &Connection, cfg: &Config, p: &dyn Provider, items: &[Item], jpeg: &[u8], prompt: &str) -> Result<providers::Reply, String> {
    if p.is_cloud() {
        check_cloud(conn, cfg, items)?;
    }
    p.ask(jpeg, prompt)
}

/// The one gate every picture passes before it may leave the PC (a synchronous request and a
/// batch alike): the cloud is switched on, every clip's epoch is allowed to go, and the local
/// detector has looked at every frame and found nobody.
pub fn check_cloud(conn: &Connection, cfg: &Config, items: &[Item]) -> Result<(), String> {
    if cfg.ai.cloud_mode() != "on" {
        return Err("облачный ИИ не включён (Настройки → ИИ)".into());
    }
    for it in items {
        if let Some(why) = ai::epoch_refusal(conn, cfg, it.epoch_id) {
            return Err(format!("отказ отправки в облако: {} — {why}", it.camera));
        }
        if it.person_like() || !it.clean {
            return Err("отказ отправки в облако: кадр не проверен на людей или на нём может быть человек".into());
        }
    }
    Ok(())
}

// ---------------------------------------------------------------- pictures

pub struct Picture {
    pub items: Vec<Item>,
    pub jpeg: Vec<u8>,
    pub hash: String,
    pub file: PathBuf,
    /// Clips whose frame could not be read (left for the next run).
    pub failed: Vec<(Item, String)>,
}

pub(crate) fn grab_with_share_wait(job: &StageJob, root: &Path, ffmpeg: &str, clip: &Path, t: f64) -> Result<Vec<u8>, AnErr> {
    let mut failures = 0;
    loop {
        match grid::grab_one(ffmpeg, clip, t, &|| job.cancelled()) {
            Ok(f) => return Ok(f),
            Err(AnErr::Cancelled) => return Err(AnErr::Cancelled),
            Err(AnErr::Failed(msg)) => {
                if !share_alive(root) {
                    if !wait_for_share(job, root) {
                        return Err(AnErr::Cancelled);
                    }
                    continue;
                }
                failures += 1;
                if failures >= 2 || !clip.exists() {
                    return Err(AnErr::Failed(msg));
                }
                std::thread::sleep(Duration::from_secs(2));
            }
        }
    }
}

/// Reads one frame per clip (in parallel, `workers` at a time) and builds the numbered grid.
/// `gate`: the picture is meant for a cloud; frames with a person (or not checkable) are left out.
pub(crate) fn picture(job: &StageJob, cfg: &Config, batch: &[Item], provider: &str, model: &str, prompt: &str, gate: Option<(&Connection, &mut Gate)>) -> Result<Picture, AnErr> {
    type Cell2 = (Vec<u8>, Vec<u8>);
    let guarded = gate.is_some();
    let root = PathBuf::from(&cfg.archive.root);
    let frames: Mutex<Vec<Option<Result<Cell2, String>>>> = Mutex::new(vec![None; batch.len()]);
    let next = AtomicUsize::new(0);
    let cancelled = AtomicUsize::new(0);
    std::thread::scope(|s| {
        for _ in 0..cfg.resources.workers.clamp(1, 8).min(batch.len()) {
            s.spawn(|| loop {
                let i = next.fetch_add(1, Ordering::SeqCst);
                if i >= batch.len() {
                    return;
                }
                let it = &batch[i];
                let clip = root.join(&it.camera).join(&it.path);
                let r = match grab_with_share_wait(job, &root, &cfg.tools.ffmpeg, &clip, it.t) {
                    Ok(f) => Ok((grid::cell(&f, grid::crop_rect(it.bbox, it.map.as_deref().and_then(grid::hot_spot))), if guarded { f } else { Vec::new() })),
                    Err(AnErr::Cancelled) => {
                        cancelled.fetch_add(1, Ordering::SeqCst);
                        return;
                    }
                    Err(AnErr::Failed(m)) => Err(m),
                };
                frames.lock().unwrap()[i] = Some(r);
            });
        }
    });
    if cancelled.load(Ordering::SeqCst) > 0 || job.cancelled() {
        return Err(AnErr::Cancelled);
    }
    let mut items = Vec::new();
    let mut cells = Vec::new();
    let mut failed = Vec::new();
    let mut gate = gate;
    for (it, f) in batch.iter().zip(frames.into_inner().unwrap()) {
        match f {
            Some(Ok((c, frame))) => {
                let mut it = it.clone();
                if let Some((conn, g)) = gate.as_mut() {
                    if let Err(why) = g.check(conn, &people::frame_key(it.camera_id, &it.path, it.t), &frame, people::care_for(&it.role)) {
                        failed.push((it, format!("🔒 {why}")));
                        continue;
                    }
                    it.clean = true;
                }
                items.push(it);
                cells.push(c);
            }
            Some(Err(m)) => failed.push((it.clone(), m)),
            None => failed.push((it.clone(), "кадр не получен".into())),
        }
    }
    if items.is_empty() {
        return Ok(Picture { items, jpeg: Vec::new(), hash: String::new(), file: PathBuf::new(), failed });
    }
    let rgb = grid::compose(&cells);
    let jpeg = grid::encode_jpeg(&cfg.tools.ffmpeg, &rgb, grid::GW, grid::GH).map_err(AnErr::Failed)?;
    let hash = db::fnv_hex(&[provider.as_bytes(), model.as_bytes(), prompt.as_bytes(), &jpeg]);
    let file = PathBuf::from(&cfg.storage.cache).join("ai").join(format!("{hash}.jpg"));
    if let Some(d) = file.parent() {
        let _ = std::fs::create_dir_all(d);
    }
    let _ = std::fs::write(&file, &jpeg);
    Ok(Picture { items, jpeg, hash, file, failed })
}

/// Records the answer of one request: one row per clip, then the verdicts on top of the detector.
fn record(conn: &Connection, cfg: &Config, req: i64, p: &dyn Provider, pic: &Picture, cells: &[Cell], reply: &providers::Reply) -> rusqlite::Result<usize> {
    let recs: Vec<Rec> = pic.items.iter().map(Rec::of).collect();
    record_rows(conn, cfg, req, p.id(), p.model(), &pic.hash, &recs, cells, reply)
}

/// What the verdicts of a request need to know about a clip (kept in `ai_batch_items` while a
/// batch is waiting, so the answer can be written after a restart).
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub(crate) struct Rec {
    pub camera_id: i64,
    pub path: String,
    pub ts: i64,
    pub epoch_id: i64,
    pub pver: String,
    pub dhash: String,
    pub min_conf: Option<f64>,
}

impl Rec {
    pub fn of(it: &Item) -> Rec {
        Rec { camera_id: it.camera_id, path: it.path.clone(), ts: it.ts, epoch_id: it.epoch_id, pver: it.pver().to_string(), dhash: it.dhash.clone(), min_conf: it.method.min_conf() }
    }
}

/// Writes the answer of one request (a synchronous one, or one collected from a batch). The
/// request must still be open (`sending` or `batch`): an answer is never written twice. Returns
/// the number of clips the answer decided.
#[allow(clippy::too_many_arguments)]
fn record_rows(conn: &Connection, cfg: &Config, req: i64, provider: &str, model: &str, hash: &str, recs: &[Rec], cells: &[Cell], reply: &providers::Reply) -> rusqlite::Result<usize> {
    conn.execute_batch("BEGIN IMMEDIATE")?;
    match write_rows(conn, cfg, req, provider, model, hash, recs, cells, reply) {
        Ok(n) => conn.execute_batch("COMMIT").map(|_| n),
        Err(e) => {
            let _ = conn.execute_batch("ROLLBACK");
            Err(e)
        }
    }
}

/// The rows themselves; the caller holds the transaction.
#[allow(clippy::too_many_arguments)]
pub(crate) fn write_rows(conn: &Connection, cfg: &Config, req: i64, provider: &str, model: &str, hash: &str, recs: &[Rec], cells: &[Cell], reply: &providers::Reply) -> rusqlite::Result<usize> {
    let opened = conn.execute(
        "UPDATE ai_requests SET state='ok', tokens_in=?2, tokens_out=?3, cost_eur=?4, ms=?5 WHERE id=?1 AND state IN ('sending','batch')",
        params![req, reply.tokens_in, reply.tokens_out, reply.cost_eur, reply.ms],
    )?;
    if opened == 0 {
        return Ok(0);
    }
    let share = reply.cost_eur / recs.len().max(1) as f64;
    let mut resolved = 0;
    for (it, c) in recs.iter().zip(cells) {
        let ok = ai::resolves(c, it.min_conf.unwrap_or(cfg.ai.min_conf));
        resolved += ok as usize;
        conn.execute(
            "INSERT INTO ai_verdicts(camera_id,path,ts,epoch_id,request_id,cell,provider,model,pver,dhash,cls,species,conf,text,resolved,cost_eur,req_hash,at)
             VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18)",
            params![it.camera_id, it.path, it.ts, it.epoch_id, req, c.n as i64, provider, model, it.pver, it.dhash, c.cls, c.species, c.conf, c.note, ok as i64, share, hash, db::now()],
        )?;
        ai::apply_effective(conn, it.camera_id, &it.path)?;
    }
    Ok(resolved)
}

fn begin_request(conn: &Connection, p_id: &str, model: &str, state: &str, pic: &Picture, est: f64) -> rusqlite::Result<i64> {
    conn.execute(
        "INSERT INTO ai_requests(provider,model,state,clips,grid,hash,est_eur,at) VALUES(?1,?2,?3,?4,?5,?6,?7,?8)",
        params![p_id, model, state, pic.items.len() as i64, pic.file.file_name().map(|f| f.to_string_lossy().to_string()), pic.hash, est, db::now()],
    )?;
    Ok(conn.last_insert_rowid())
}

/// Batches of at most nine clips of the same epoch (the question names the camera's role).
pub(crate) fn batches(items: &[Item]) -> Vec<Vec<Item>> {
    let mut by_epoch: Vec<(i64, Vec<Item>)> = Vec::new();
    for it in items {
        match by_epoch.iter_mut().find(|(e, _)| *e == it.epoch_id) {
            Some((_, v)) => v.push(it.clone()),
            None => by_epoch.push((it.epoch_id, vec![it.clone()])),
        }
    }
    by_epoch.into_iter().flat_map(|(_, v)| v.chunks(PER_GRID).map(|c| c.to_vec()).collect::<Vec<_>>()).collect()
}

// ---------------------------------------------------------------- the stage

pub struct EscOpts {
    /// Trial run: at most this many clips (the most important first).
    pub limit: Option<usize>,
    pub local: bool,
    pub cloud: bool,
    /// Monthly mode: only clips from these days on (camera id -> first day).
    pub since: Option<HashMap<i64, i64>>,
}

pub fn start(job: Arc<StageJob>, cfg: Config, db_path: PathBuf, epoch_ids: Option<Vec<i64>>, opts: EscOpts) -> Result<(), String> {
    crate::analysis::check_ready(&cfg)?;
    let conn = db::open(&db_path).map_err(|e| e.to_string())?;
    let mut items = queue(&conn, epoch_ids.as_deref()).map_err(|e| e.to_string())?;
    if let Some(since) = &opts.since {
        items.retain(|it| since.get(&it.camera_id).is_some_and(|d| it.ts >= d * 86400));
    }
    if items.is_empty() {
        return Err("Спорных клипов нет: сначала этап «Люди и звери (YOLO)» по эпохам с ролью".into());
    }
    if let Some(k) = opts.limit {
        items.truncate(k);
    }
    job.begin("escalate", cfg.resources.workers.clamp(1, 8), 0, units(&cfg, &opts))?;
    std::thread::spawn(move || {
        if cfg.resources.prevent_sleep {
            sys::keep_awake(true);
        }
        let r = run(&job, &cfg, &db_path, items, &opts);
        sys::keep_awake(false);
        job.end(r);
    });
    Ok(())
}

/// The two lines of the progress table: the local pass and the cloud pass.
pub fn units(cfg: &Config, opts: &EscOpts) -> Vec<Unit> {
    vec![
        Unit { name: format!("🖥️ Ollama · {}", cfg.ai.ollama.model), state: if opts.local && cfg.ai.ollama.enabled { "queued".into() } else { "done".into() }, message: if opts.local && cfg.ai.ollama.enabled { String::new() } else { "не запускалась".into() }, ..Default::default() },
        Unit { name: format!("☁️ Облако · {} ({})", cfg.ai.gemini.model, match cfg.ai.cloud_mode() { "on" => "включено", "off" => "выключено", _ => "сухой прогон" }), state: "queued".into(), ..Default::default() },
    ]
}

fn note(job: &StageJob, s: String) {
    job.state.lock().unwrap().notes.push(s);
}

pub(crate) fn run(job: &Arc<StageJob>, cfg: &Config, db_path: &Path, items: Vec<Item>, opts: &EscOpts) -> Result<(), String> {
    let conn = db::open(db_path).map_err(|e| e.to_string())?;
    let e2s = |x: rusqlite::Error| x.to_string();
    conn.execute("INSERT INTO runs(kind,started,state) VALUES('escalate',?1,'running')", [db::now()]).map_err(e2s)?;
    let run_id = conn.last_insert_rowid();

    // Answers of earlier batches are taken first: they free the "waiting" clips and the reserved money.
    match collect(&conn, cfg) {
        Ok(c) => {
            if let Some(s) = c.summary() {
                note(job, s);
            }
        }
        Err(e) => note(job, format!("Пакеты Gemini: {e}")),
    }

    // ---- pass 1: the local model
    if opts.local && cfg.ai.ollama.enabled {
        let todo: Vec<Item> = items.iter().filter(|it| !answered(&conn, it, "ollama", &cfg.ai.ollama.model).unwrap_or(true)).cloned().collect();
        job.add_todo(todo.len() as u64);
        job.unit(0, |u| u.total = todo.len() as u64);
        if todo.is_empty() {
            job.unit(0, |u| {
                u.state = "done".into();
                u.message = "все спорные клипы уже разобраны этой моделью".into();
            });
        } else {
            match providers::Ollama::connect(&cfg.ai.ollama) {
                Err(msg) => {
                    job.unit(0, |u| {
                        u.state = "error".into();
                        u.message = msg.clone();
                    });
                    note(job, format!("Ollama: {msg}"));
                }
                Ok(ol) => {
                    job.unit(0, |u| u.state = "working".into());
                    let (mut fails, mut resolved, mut asked) = (0, 0usize, 0usize);
                    for b in batches(&todo) {
                        if job.cancelled() {
                            break;
                        }
                        let prompt = ai::prompt_for(b[0].pver(), b.len(), &b[0].role);
                        let pic = match picture(job, cfg, &b, ol.id(), ol.model(), &prompt, None) {
                            Ok(p) => p,
                            Err(AnErr::Cancelled) => break,
                            Err(AnErr::Failed(m)) => {
                                note(job, format!("сетка не собрана: {m}"));
                                for _ in &b {
                                    job.tick(0, false, Some(m.clone()));
                                }
                                continue;
                            }
                        };
                        for (it, m) in &pic.failed {
                            job.tick(0, false, Some(format!("{}: {m}", it.path)));
                        }
                        if pic.items.is_empty() {
                            continue;
                        }
                        // The prompt counts the cells actually shown.
                        let prompt = ai::prompt_for(pic.items[0].pver(), pic.items.len(), &pic.items[0].role);
                        let t0 = Instant::now();
                        let req = begin_request(&conn, ol.id(), ol.model(), "sending", &pic, 0.0).map_err(e2s)?;
                        match ask_checked(&conn, cfg, &ol, &pic.items, &pic.jpeg, &prompt) {
                            Ok(reply) => {
                                fails = 0;
                                asked += 1;
                                let cells = ai::parse_answer(&reply.text, pic.items.len());
                                resolved += record(&conn, cfg, req, &ol, &pic, &cells, &reply).map_err(e2s)?;
                                let secs = t0.elapsed().as_secs_f64();
                                for _ in &pic.items {
                                    job.timed((secs * 1e6 / pic.items.len() as f64) as u64);
                                }
                                let _ = db::kv_set(&conn, "ai_ollama_req_secs", &format!("{secs:.1}"));
                                for (it, c) in pic.items.iter().zip(&cells) {
                                    job.tick(0, true, Some(format!("{}: {} {:.0} %", it.path, ai::class_label(c.cls), c.conf * 100.0)));
                                }
                            }
                            Err(msg) => {
                                fails += 1;
                                let _ = conn.execute("UPDATE ai_requests SET state='error', err=?2, ms=?3 WHERE id=?1", params![req, msg, t0.elapsed().as_millis() as i64]);
                                for _ in &pic.items {
                                    job.tick(0, false, Some(msg.clone()));
                                }
                                if fails >= 3 {
                                    note(job, format!("Ollama трижды подряд не ответила, проход остановлен: {msg}"));
                                    break;
                                }
                            }
                        }
                    }
                    let stopped = job.cancelled();
                    job.unit(0, |u| {
                        if u.state != "error" {
                            u.state = if stopped { "stopped".into() } else { "done".into() };
                        }
                    });
                    note(job, format!("Ollama: запросов {asked}, решено клипов {resolved}"));
                }
            }
        }
    }

    // ---- pass 2: the cloud
    let mode = cfg.ai.cloud_mode();
    if !opts.cloud || mode == "off" || job.cancelled() {
        job.unit(1, |u| {
            u.state = if job.cancelled() { "stopped".into() } else { "done".into() };
            u.message = if mode == "off" { "облако выключено в Настройках".into() } else if !opts.cloud { "не запускалось".into() } else { "остановлено".into() };
        });
    } else {
        let mut refusals: HashMap<i64, Option<String>> = HashMap::new();
        for it in &items {
            refusals.entry(it.epoch_id).or_insert_with(|| ai::epoch_refusal(&conn, cfg, it.epoch_id));
        }
        let mut skipped: HashMap<&'static str, usize> = HashMap::new();
        let mut cands = Vec::new();
        for it in &items {
            match cloud_skip(&conn, cfg, it, &refusals).map_err(e2s)? {
                None => cands.push(it.clone()),
                Some(why) => *skipped.entry(why).or_default() += 1,
            }
        }
        let banned: Vec<String> = refusals.iter().filter_map(|(e, r)| r.as_ref().map(|r| (e, r))).map(|(e, r)| format!("эпоха {e}: {r}")).collect();
        if !banned.is_empty() {
            note(job, format!("🔒 в облако не уходят: {}", banned.join("; ")));
        }
        if let Some(n) = skipped.get("person") {
            note(job, format!("🔒 клипов, где детектор подозревает человека: {n} — только локально"));
        }
        job.add_todo(cands.len() as u64);
        job.unit(1, |u| u.total = cands.len() as u64);
        // What one request costs the way it would be sent (a batch: at the discounted price).
        let est = ai::est_request_eur(&conn, cfg) * cfg.ai.gemini.price_factor();
        let mut gate = if cands.is_empty() { Gate::none() } else { Gate::open(cfg) };
        if let Some(why) = gate.closed_why().filter(|_| !cands.is_empty()) {
            job.unit(1, |u| {
                u.state = "error".into();
                u.message = why.clone();
            });
            note(job, format!("🔒 {why}"));
        } else if cands.is_empty() {
            job.unit(1, |u| {
                u.state = "done".into();
                u.message = "в облако отправлять нечего".into();
            });
        } else if mode == "dry" {
            job.unit(1, |u| u.state = "working".into());
            let mut n = 0;
            for b in batches(&cands) {
                if job.cancelled() {
                    break;
                }
                let prompt = ai::prompt_for(b[0].pver(), b.len(), &b[0].role);
                match picture(job, cfg, &b, "gemini", &cfg.ai.gemini.model, &prompt, Some((&conn, &mut gate))) {
                    Ok(pic) if !pic.items.is_empty() => {
                        begin_request(&conn, "gemini", &cfg.ai.gemini.model, "dry", &pic, est).map_err(e2s)?;
                        n += 1;
                        for it in &pic.items {
                            job.tick(1, true, Some(format!("{}: сетка готова, не отправлена", it.path)));
                        }
                        for (it, m) in &pic.failed {
                            job.tick(1, false, Some(format!("{}: {m}", it.path)));
                        }
                    }
                    Ok(pic) => {
                        for (it, m) in &pic.failed {
                            job.tick(1, false, Some(format!("{}: {m}", it.path)));
                        }
                    }
                    Err(AnErr::Cancelled) => break,
                    Err(AnErr::Failed(m)) => note(job, format!("сетка не собрана: {m}")),
                }
            }
            job.unit(1, |u| {
                u.state = if job.cancelled() { "stopped".into() } else { "done".into() };
                u.message = format!("🧪 сухой прогон: сеток {n}, отправлено бы ≈ {:.4} €{}; ничего не отправлено", n as f64 * est, if cfg.ai.gemini.batch { " (пакетом, по цене со скидкой)" } else { "" });
            });
            note(job, format!("Облако (сухой прогон): сеток {n} ≈ {:.4} €{}. Чтобы отправлять, включите облако в Настройках", n as f64 * est, if cfg.ai.gemini.batch { " по цене пакета" } else { "" }));
        } else {
            match providers::Gemini::connect(cfg) {
                Err(msg) => {
                    job.unit(1, |u| {
                        u.state = "error".into();
                        u.message = msg.clone();
                    });
                    note(job, msg);
                }
                Ok(g) if cfg.ai.gemini.batch => cloud_pass_batch(job, cfg, &conn, &g, &cands, est, &mut gate).map_err(e2s)?,
                Ok(g) => cloud_pass(job, cfg, &conn, &g, &cands, est, &mut gate).map_err(e2s)?,
            }
        }
    }

    let refreshed = ai::refresh_block_counts(&conn).map_err(e2s)?;
    if refreshed > 0 {
        note(job, "счётчики «спорных» в открытых блоках обновлены; находки из удаляемой части видны красным на экране блока".into());
    }
    let stopped = job.cancelled();
    conn.execute("UPDATE runs SET finished=?1, state=?2 WHERE id=?3", params![db::now(), if stopped { "stopped" } else { "done" }, run_id]).map_err(e2s)?;
    Ok(())
}

fn cloud_pass(job: &StageJob, cfg: &Config, conn: &Connection, g: &dyn Provider, cands: &[Item], est: f64, gate: &mut Gate) -> rusqlite::Result<()> {
    job.unit(1, |u| u.state = "working".into());
    let (mut asked, mut resolved, mut fails) = (0usize, 0usize, 0);
    let mut capped = false;
    for b in batches(cands) {
        if job.cancelled() {
            break;
        }
        // Hard cap: the money already spent and reserved, plus this request, must fit.
        let spent = ai::spent_cloud(conn)?;
        if spent + est > cfg.ai.budget_eur {
            capped = true;
            note(job, format!("💶 потолок бюджета: потрачено {spent:.4} € из {:.2} € — облако выключено до конца прохода, Ollama работает дальше", cfg.ai.budget_eur));
            break;
        }
        let prompt = ai::prompt_for(b[0].pver(), b.len(), &b[0].role);
        let pic = match picture(job, cfg, &b, g.id(), g.model(), &prompt, Some((conn, &mut *gate))) {
            Ok(p) => p,
            Err(AnErr::Cancelled) => break,
            Err(AnErr::Failed(m)) => {
                note(job, format!("сетка не собрана: {m}"));
                continue;
            }
        };
        for (it, m) in &pic.failed {
            job.tick(1, false, Some(format!("{}: {m}", it.path)));
        }
        if pic.items.is_empty() {
            continue;
        }
        let prompt = ai::prompt_for(pic.items[0].pver(), pic.items.len(), &pic.items[0].role);
        let t0 = Instant::now();
        let req = begin_request(conn, g.id(), g.model(), "sending", &pic, est)?;
        match ask_checked(conn, cfg, g, &pic.items, &pic.jpeg, &prompt) {
            Ok(reply) => {
                fails = 0;
                asked += 1;
                let cells = ai::parse_answer(&reply.text, pic.items.len());
                resolved += record(conn, cfg, req, g, &pic, &cells, &reply)?;
                job.timed(t0.elapsed().as_micros() as u64);
                for (it, c) in pic.items.iter().zip(&cells) {
                    job.tick(1, true, Some(format!("{}: {} {:.0} %", it.path, ai::class_label(c.cls), c.conf * 100.0)));
                }
            }
            Err(msg) => {
                fails += 1;
                conn.execute("UPDATE ai_requests SET state='error', err=?2, ms=?3 WHERE id=?1", params![req, msg, t0.elapsed().as_millis() as i64])?;
                for _ in &pic.items {
                    job.tick(1, false, Some(msg.clone()));
                }
                if fails >= 3 || msg.starts_with("отказ") || msg.contains("HTTP 4") {
                    note(job, format!("облако остановлено: {msg}"));
                    break;
                }
            }
        }
    }
    let spent = ai::spent_cloud(conn)?;
    job.unit(1, |u| {
        u.state = if job.cancelled() { "stopped".into() } else { "done".into() };
        u.message = format!("запросов {asked}, решено {resolved}, потрачено всего {spent:.4} €{}", if capped { " · потолок достигнут" } else { "" });
    });
    note(job, format!("Облако: запросов {asked}, решено клипов {resolved}; всего потрачено {spent:.4} € из {:.2} €", cfg.ai.budget_eur));
    Ok(())
}

// ---------------------------------------------------------------- the cloud pass through Google's Batch API
//
// Instead of one synchronous call per picture the pictures of a pass are queued as one or more
// batch jobs (about half the price, the answer within 24 h). Every step is written down so that
// a restart loses nothing:
//
//   picture built ──► [gate: cloud on, epoch allowed, no person]
//        │
//        ▼  one transaction: ai_batches 'preparing' + ai_requests 'batch' (est_eur reserved) + ai_batch_items
//   POST batchGenerateContent ──► ai_batches.name, state 'pending'
//        │                         (an answer that never arrived: the job is found again by its display name)
//        ▼  later, on a button / at start / every 20 min / before a monthly run: `collect`
//   GET batches/{id} ──► SUCCEEDED ──► verdicts exactly like a synchronous answer, real cost replaces the reserve
//                    └─► FAILED | CANCELLED | EXPIRED ──► requests 'error', reserve released, clips can be asked again

/// Google accepts at most 20 MB of inline requests per call; the pictures are base64.
pub const BATCH_MAX_BYTES: usize = 15 * 1024 * 1024;
/// Requests per job: a job that hangs then holds fewer clips.
pub const BATCH_MAX_REQUESTS: usize = 200;
/// A job written down but never confirmed by Google is given up after this long (seconds).
const PREPARING_GRACE_SECS: i64 = 30 * 60;

fn display_name(batch_id: i64, created: i64) -> String {
    format!("camclean-{batch_id}-{created}")
}

struct Queued {
    pic: Picture,
    prompt: String,
    est: f64,
}

/// Sends one job; `chunk` is spent. Returns (grids, clips, reserved euro) accepted by Google.
fn submit_chunk(job: &StageJob, cfg: &Config, conn: &Connection, g: &providers::Gemini, chunk: Vec<Queued>) -> Result<(usize, usize, f64), String> {
    let e2s = |x: rusqlite::Error| x.to_string();
    // The gate again, on the epoch rows as they are at this very moment (building took a while).
    let mut ok: Vec<Queued> = Vec::new();
    for q in chunk {
        match check_cloud(conn, cfg, &q.pic.items) {
            Ok(()) => ok.push(q),
            Err(m) => {
                note(job, format!("{m}; сетка не отправлена"));
                for it in &q.pic.items {
                    job.tick(1, false, Some(format!("{}: {m}", it.path)));
                }
            }
        }
    }
    if ok.is_empty() {
        return Ok((0, 0, 0.0));
    }
    let factor = cfg.ai.gemini.price_factor();
    let created = db::now();
    let reserved: f64 = ok.iter().map(|q| q.est).sum();

    // 1. Written down BEFORE anything is sent: from here the money is reserved and the clips count as "waiting".
    conn.execute_batch("BEGIN IMMEDIATE").map_err(e2s)?;
    let written = (|| -> rusqlite::Result<(i64, Vec<i64>)> {
        conn.execute(
            "INSERT INTO ai_batches(provider,model,state,requests,est_eur,discount,created) VALUES('gemini',?1,'preparing',?2,?3,?4,?5)",
            params![g.model(), ok.len() as i64, reserved, factor, created],
        )?;
        let batch_id = conn.last_insert_rowid();
        let mut ids = Vec::new();
        for q in &ok {
            conn.execute(
                "INSERT INTO ai_requests(provider,model,state,clips,grid,hash,est_eur,at,batch_id) VALUES('gemini',?1,'batch',?2,?3,?4,?5,?6,?7)",
                params![g.model(), q.pic.items.len() as i64, q.pic.file.file_name().map(|f| f.to_string_lossy().to_string()), q.pic.hash, q.est, created, batch_id],
            )?;
            let req = conn.last_insert_rowid();
            for (i, it) in q.pic.items.iter().enumerate() {
                let r = Rec::of(it);
                conn.execute(
                    "INSERT INTO ai_batch_items(request_id,cell,camera_id,path,ts,epoch_id,pver,dhash,min_conf) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9)",
                    params![req, i as i64 + 1, r.camera_id, r.path, r.ts, r.epoch_id, r.pver, r.dhash, r.min_conf],
                )?;
            }
            ids.push(req);
        }
        Ok((batch_id, ids))
    })();
    let (batch_id, req_ids) = match written {
        Ok(v) => {
            conn.execute_batch("COMMIT").map_err(e2s)?;
            v
        }
        Err(e) => {
            let _ = conn.execute_batch("ROLLBACK");
            return Err(e.to_string());
        }
    };

    // 2. Sent.
    let (mut grids, mut clips) = (0, 0);
    let mut reqs = Vec::new();
    for (q, id) in ok.iter().zip(&req_ids) {
        reqs.push(providers::BatchReq { key: format!("r{id}"), jpeg: q.pic.jpeg.clone(), prompt: q.prompt.clone() });
        grids += 1;
        clips += q.pic.items.len();
    }
    match g.batch_submit(&display_name(batch_id, created), &reqs) {
        Ok(name) => {
            conn.execute("UPDATE ai_batches SET name=?2, state='pending', remote_state='submitted', checked=?3 WHERE id=?1", params![batch_id, name, db::now()]).map_err(e2s)?;
            for q in &ok {
                for it in &q.pic.items {
                    job.tick(1, true, Some(format!("{}: ушло в пакет Google, ответ придёт позже", it.path)));
                }
            }
            Ok((grids, clips, reserved))
        }
        Err(e) => {
            // A refusal (HTTP 4xx) means Google made no job: release the reserve. Anything else
            // (no connection, a timeout, 5xx) may have made one: the job stays 'preparing' and
            // `collect` looks for it by its display name before giving it up.
            if e.starts_with("HTTP 4") {
                fail_batch(conn, batch_id, &e).map_err(e2s)?;
            } else {
                conn.execute("UPDATE ai_batches SET err=?2 WHERE id=?1", params![batch_id, e]).map_err(e2s)?;
            }
            Err(e)
        }
    }
}

#[derive(Default)]
struct PassTotals {
    grids: usize,
    clips: usize,
    jobs: usize,
    euro: f64,
    failed: bool,
}

impl PassTotals {
    /// Sends the queued pictures as one job and counts what Google took.
    fn flush(&mut self, job: &StageJob, cfg: &Config, conn: &Connection, g: &providers::Gemini, chunk: &mut Vec<Queued>) {
        match submit_chunk(job, cfg, conn, g, std::mem::take(chunk)) {
            Ok((gr, cl, eu)) => {
                self.jobs += (gr > 0) as usize;
                self.grids += gr;
                self.clips += cl;
                self.euro += eu;
            }
            Err(msg) => {
                note(job, format!("облако остановлено: {msg}"));
                self.failed = true;
            }
        }
    }
}

fn cloud_pass_batch(job: &StageJob, cfg: &Config, conn: &Connection, g: &providers::Gemini, cands: &[Item], est: f64, gate: &mut Gate) -> rusqlite::Result<()> {
    job.unit(1, |u| u.state = "working".into());
    let mut tot = PassTotals::default();
    let mut capped = false;
    let mut chunk: Vec<Queued> = Vec::new();
    let (mut bytes, mut reserved) = (0usize, 0.0f64);
    for b in batches(cands) {
        if job.cancelled() || tot.failed {
            break;
        }
        // Hard cap: the money already spent or reserved, plus what is queued here, plus this request.
        let spent = ai::spent_cloud(conn)?;
        if spent + reserved + est > cfg.ai.budget_eur {
            capped = true;
            note(job, format!("💶 потолок бюджета: потрачено и зарезервировано {:.4} € из {:.2} € — остальное в облако не уходит, Ollama работает дальше", spent + reserved, cfg.ai.budget_eur));
            break;
        }
        let prompt = ai::prompt_for(b[0].pver(), b.len(), &b[0].role);
        let pic = match picture(job, cfg, &b, g.id(), g.model(), &prompt, Some((conn, &mut *gate))) {
            Ok(p) => p,
            Err(AnErr::Cancelled) => break,
            Err(AnErr::Failed(m)) => {
                note(job, format!("сетка не собрана: {m}"));
                continue;
            }
        };
        for (it, m) in &pic.failed {
            job.tick(1, false, Some(format!("{}: {m}", it.path)));
        }
        if pic.items.is_empty() {
            continue;
        }
        let prompt = ai::prompt_for(pic.items[0].pver(), pic.items.len(), &pic.items[0].role);
        if let Err(m) = check_cloud(conn, cfg, &pic.items) {
            note(job, format!("{m}; сетка пропущена"));
            for it in &pic.items {
                job.tick(1, false, Some(format!("{}: {m}", it.path)));
            }
            continue;
        }
        bytes += pic.jpeg.len() / 3 * 4 + prompt.len() + 1024;
        reserved += est;
        chunk.push(Queued { pic, prompt, est });
        if bytes >= BATCH_MAX_BYTES || chunk.len() >= BATCH_MAX_REQUESTS {
            tot.flush(job, cfg, conn, g, &mut chunk);
            bytes = 0;
            reserved = 0.0;
        }
    }
    if !chunk.is_empty() {
        if job.cancelled() || tot.failed {
            note(job, format!("остановлено: {} собранных сеток не отправлено", chunk.len()));
        } else {
            tot.flush(job, cfg, conn, g, &mut chunk);
        }
    }
    let spent = ai::spent_cloud(conn)?;
    job.unit(1, |u| {
        u.state = if job.cancelled() { "stopped".into() } else if tot.failed { "error".into() } else { "done".into() };
        u.message = format!(
            "в заданиях Google: сеток {} ({} клипов), резерв {:.4} € по цене пакета; ответ придёт позже (до 24 ч), потрачено и зарезервировано всего {spent:.4} €{}",
            tot.grids,
            tot.clips,
            tot.euro,
            if capped { " · потолок достигнут" } else { "" }
        );
    });
    note(
        job,
        format!(
            "Облако (пакеты): заданий {}, сеток {}, клипов {}, резерв {:.4} €; всего потрачено и зарезервировано {spent:.4} € из {:.2} €. Ответы подберутся сами (кнопка «Проверить пакеты» в карточке ИИ).",
            tot.jobs, tot.grids, tot.clips, tot.euro, cfg.ai.budget_eur
        ),
    );
    Ok(())
}

/// A job that will not give an answer: its requests become errors, the reserve is released.
fn fail_batch(conn: &Connection, batch_id: i64, why: &str) -> rusqlite::Result<()> {
    conn.execute_batch("BEGIN IMMEDIATE")?;
    let r = (|| {
        conn.execute("UPDATE ai_batches SET state='error', err=?2, finished=?3 WHERE id=?1", params![batch_id, why, db::now()])?;
        conn.execute("UPDATE ai_requests SET state='error', err=?2 WHERE batch_id=?1 AND state='batch'", params![batch_id, why])?;
        Ok(())
    })();
    match r {
        Ok(()) => conn.execute_batch("COMMIT"),
        Err(e) => {
            let _ = conn.execute_batch("ROLLBACK");
            Err(e)
        }
    }
}

#[derive(Default, Debug, Clone)]
pub struct Collected {
    /// Jobs still waiting at Google (or not reachable just now).
    pub waiting: usize,
    /// Jobs whose answers were written.
    pub finished: usize,
    /// Jobs that failed, expired or never arrived.
    pub failed: usize,
    pub requests: usize,
    pub clips: usize,
    pub resolved: usize,
    pub eur: f64,
    pub errors: Vec<String>,
}

impl Collected {
    pub fn summary(&self) -> Option<String> {
        if self.finished + self.failed + self.waiting == 0 {
            return None;
        }
        let mut s = String::from("Пакеты Gemini:");
        if self.finished > 0 {
            s += &format!(" получено заданий {} (запросов {}, клипов {}, решено {}, стоило {:.4} €);", self.finished, self.requests, self.clips, self.resolved, self.eur);
        }
        if self.failed > 0 {
            s += &format!(" не выполнено {} (деньги не списаны, клипы можно отправить снова);", self.failed);
        }
        if self.waiting > 0 {
            s += &format!(" ждут ответа Google: {};", self.waiting);
        }
        if !self.errors.is_empty() {
            s += &format!(" ⚠️ {}", self.errors.join("; "));
        }
        Some(s)
    }
}

static COLLECT_LOCK: Mutex<()> = Mutex::new(());

/// Looks at every batch still open, writes the answers of those that are ready. Sends no picture
/// out (only GETs), so it runs whatever the cloud mode is: what was paid for is taken. Safe to
/// call from several places at once (button, timer, a stage run): one at a time, and an answer is
/// only ever written for a request still in state `batch`.
pub fn collect(conn: &Connection, cfg: &Config) -> Result<Collected, String> {
    let _one = COLLECT_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let e2s = |x: rusqlite::Error| x.to_string();
    let active: Vec<(i64, Option<String>, i64, f64)> = {
        let mut st = conn.prepare("SELECT id, name, created, discount FROM ai_batches WHERE provider='gemini' AND state IN ('preparing','pending','running') ORDER BY id").map_err(e2s)?;
        let v = st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))).map_err(e2s)?.collect::<Result<_, _>>().map_err(e2s)?;
        v
    };
    let mut out = Collected::default();
    if active.is_empty() {
        return Ok(out);
    }
    let g = providers::Gemini::connect(cfg)?;
    for (id, name, created, discount) in active {
        let name = match name {
            Some(n) => n,
            None => match g.batch_find(&display_name(id, created)) {
                Ok(Some(n)) => {
                    conn.execute("UPDATE ai_batches SET name=?2, state='pending' WHERE id=?1", params![id, n]).map_err(e2s)?;
                    n
                }
                Ok(None) if db::now() - created > PREPARING_GRACE_SECS => {
                    fail_batch(conn, id, "задание не дошло до Google (его нет в списке заданий)").map_err(e2s)?;
                    out.failed += 1;
                    continue;
                }
                Ok(None) => {
                    out.waiting += 1;
                    continue;
                }
                Err(e) => {
                    out.errors.push(e);
                    out.waiting += 1;
                    continue;
                }
            },
        };
        let st = match g.batch_status(&name, discount) {
            Ok(s) => s,
            Err(e) if e.starts_with("HTTP 404") => {
                fail_batch(conn, id, "Google не знает такого задания (удалено?)").map_err(e2s)?;
                out.failed += 1;
                continue;
            }
            Err(e) => {
                out.errors.push(e);
                out.waiting += 1;
                continue;
            }
        };
        match st.phase {
            providers::BatchPhase::Pending | providers::BatchPhase::Running => {
                let state = if st.phase == providers::BatchPhase::Running { "running" } else { "pending" };
                conn.execute("UPDATE ai_batches SET state=?2, remote_state=?3, checked=?4 WHERE id=?1", params![id, state, st.raw, db::now()]).map_err(e2s)?;
                out.waiting += 1;
            }
            providers::BatchPhase::Failed(why) => {
                fail_batch(conn, id, &format!("Google: {why}")).map_err(e2s)?;
                out.failed += 1;
            }
            providers::BatchPhase::Succeeded => {
                finish_batch(conn, cfg, id, created, &st.raw, st.answers, &mut out).map_err(e2s)?;
                out.finished += 1;
            }
        }
    }
    if out.clips > 0 {
        let _ = ai::refresh_block_counts(conn);
    }
    Ok(out)
}

fn finish_batch(conn: &Connection, cfg: &Config, batch_id: i64, created: i64, raw: &str, answers: Vec<providers::BatchAnswer>, out: &mut Collected) -> rusqlite::Result<()> {
    type Res = Result<providers::Reply, String>;
    let reqs: Vec<(i64, String, String, String)> = {
        let mut st = conn.prepare("SELECT id, state, hash, model FROM ai_requests WHERE batch_id=?1 ORDER BY id")?;
        let v = st.query_map([batch_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?.collect::<Result<_, _>>()?;
        v
    };
    // Answers find their request by the key we sent; without keys (a file that dropped them) by position.
    let positional = answers.iter().all(|a| a.key.is_none()) && answers.len() == reqs.len();
    let mut by_key: HashMap<String, Res> = HashMap::new();
    let mut by_pos: Vec<Option<Res>> = Vec::new();
    for a in answers {
        match a.key {
            Some(k) => {
                by_key.insert(k, a.result);
            }
            None if positional => by_pos.push(Some(a.result)),
            None => {}
        }
    }
    for (i, (id, state, hash, model)) in reqs.iter().enumerate() {
        if state != "batch" {
            continue;
        }
        let ans: Option<Res> = if positional { by_pos.get_mut(i).and_then(Option::take) } else { by_key.remove(&format!("r{id}")) };
        match ans {
            Some(Ok(mut reply)) => {
                reply.ms = (db::now() - created).max(0) * 1000;
                let recs = batch_recs(conn, *id)?;
                let cells = ai::parse_answer(&reply.text, recs.len());
                let n = record_rows(conn, cfg, *id, "gemini", model, hash, &recs, &cells, &reply)?;
                out.requests += 1;
                out.clips += recs.len();
                out.resolved += n;
                out.eur += reply.cost_eur;
            }
            Some(Err(e)) => {
                conn.execute("UPDATE ai_requests SET state='error', err=?2 WHERE id=?1 AND state='batch'", params![id, e])?;
            }
            None => {
                conn.execute("UPDATE ai_requests SET state='error', err='в ответе задания нет этого запроса' WHERE id=?1 AND state='batch'", [id])?;
            }
        }
    }
    conn.execute(
        "UPDATE ai_batches SET state='ok', remote_state=?2, finished=?3, checked=?3, cost_eur=(SELECT coalesce(sum(cost_eur),0) FROM ai_requests WHERE batch_id=?1 AND state='ok') WHERE id=?1",
        params![batch_id, raw, db::now()],
    )?;
    Ok(())
}

fn batch_recs(conn: &Connection, req: i64) -> rusqlite::Result<Vec<Rec>> {
    let mut st = conn.prepare("SELECT camera_id, path, ts, epoch_id, pver, dhash, min_conf FROM ai_batch_items WHERE request_id=?1 ORDER BY cell")?;
    let v = st
        .query_map([req], |r| Ok(Rec { camera_id: r.get(0)?, path: r.get(1)?, ts: r.get(2)?, epoch_id: r.get(3)?, pver: r.get(4)?, dhash: r.get(5)?, min_conf: r.get(6)? }))?
        .collect::<Result<_, _>>()?;
    Ok(v)
}

/// Jobs waiting for Google, for the screens.
pub fn batch_waiting(conn: &Connection) -> rusqlite::Result<Value> {
    let (jobs, oldest): (i64, Option<i64>) = conn.query_row("SELECT count(*), min(created) FROM ai_batches WHERE provider='gemini' AND state IN ('preparing','pending','running')", [], |r| Ok((r.get(0)?, r.get(1)?)))?;
    let (reqs, clips, eur): (i64, i64, f64) =
        conn.query_row("SELECT count(*), coalesce(sum(clips),0), coalesce(sum(est_eur),0) FROM ai_requests WHERE provider='gemini' AND state='batch'", [], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
    Ok(json!({ "batches": jobs, "requests": reqs, "clips": clips, "reserved_eur": eur, "oldest": oldest }))
}

/// The latest jobs, for the AI card.
fn batch_list(conn: &Connection) -> rusqlite::Result<Vec<Value>> {
    let mut st = conn.prepare("SELECT id, state, remote_state, requests, est_eur, cost_eur, discount, err, created, checked, finished FROM ai_batches ORDER BY id DESC LIMIT 6")?;
    let v = st
        .query_map([], |r| {
            Ok(json!({ "id": r.get::<_, i64>(0)?, "state": r.get::<_, String>(1)?, "remote_state": r.get::<_, Option<String>>(2)?, "requests": r.get::<_, i64>(3)?, "est_eur": r.get::<_, f64>(4)?,
                "cost_eur": r.get::<_, f64>(5)?, "discount": r.get::<_, f64>(6)?, "err": r.get::<_, Option<String>>(7)?, "created": r.get::<_, i64>(8)?, "checked": r.get::<_, Option<i64>>(9)?, "finished": r.get::<_, Option<i64>>(10)? }))
        })?
        .collect::<Result<_, _>>()?;
    Ok(v)
}

/// For a background timer: is there anything at Google worth asking about?
pub fn has_open_batches(conn: &Connection) -> bool {
    conn.query_row("SELECT count(*) FROM ai_batches WHERE provider='gemini' AND state IN ('preparing','pending','running')", [], |r| r.get::<_, i64>(0)).map(|n| n > 0).unwrap_or(false)
}

// ---------------------------------------------------------------- numbers for the screens

/// "Этапы", stage 6: per epoch what is doubtful, decided, allowed; forecast and money.
pub fn overview(conn: &Connection, cfg: &Config) -> rusqlite::Result<Value> {
    let items = queue(conn, None)?;
    let mut refusals: HashMap<i64, Option<String>> = HashMap::new();
    for e in crate::analysis::role_epochs(conn, None)? {
        refusals.insert(e.id, ai::epoch_refusal(conn, cfg, e.id));
    }
    #[derive(Default)]
    struct Acc {
        unsure: i64,
        local_done: i64,
        local_resolved: i64,
        cloud_cands: i64,
        cloud_done: i64,
        cloud_batch: i64,
        person_like: i64,
    }
    let mut acc: HashMap<i64, Acc> = HashMap::new();
    for it in &items {
        let a = acc.entry(it.epoch_id).or_default();
        a.unsure += 1;
        if answered(conn, it, "ollama", &cfg.ai.ollama.model)? {
            a.local_done += 1;
        }
        if local_answer(conn, it)?.is_some_and(|l| l.1) {
            a.local_resolved += 1;
        }
        if answered(conn, it, "gemini", &cfg.ai.gemini.model)? {
            a.cloud_done += 1;
        }
        a.person_like += it.person_like() as i64;
        match cloud_skip(conn, cfg, it, &refusals)? {
            None => a.cloud_cands += 1,
            Some("batch") => a.cloud_batch += 1,
            Some(_) => {}
        }
    }
    let mut epochs = Vec::new();
    let (mut local_req, mut cloud_req, mut local_left) = (0i64, 0i64, 0i64);
    for e in crate::analysis::role_epochs(conn, None)? {
        if !crate::detect::wants_detect(&e.role) {
            continue;
        }
        let a = acc.remove(&e.id).unwrap_or_default();
        let left = a.unsure - a.local_done;
        local_left += left;
        local_req += (left + PER_GRID as i64 - 1) / PER_GRID as i64;
        cloud_req += (a.cloud_cands + PER_GRID as i64 - 1) / PER_GRID as i64;
        let (t0, t1) = e.ts_range();
        let src: HashMap<String, i64> = {
            let mut st = conn.prepare("SELECT src||':'||verdict, count(*) FROM detect WHERE camera_id=?1 AND ts>=?2 AND ts<?3 AND state=1 AND src<>'yolo' GROUP BY 1")?;
            let v = st.query_map(params![e.camera_id, t0, t1], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))?.collect::<Result<_, _>>()?;
            v
        };
        let broken: i64 = conn.query_row("SELECT count(*) FROM motion WHERE epoch_id=?1 AND state=2", [e.id], |r| r.get(0))?;
        epochs.push(json!({
            "id": e.id, "camera": e.camera, "name": e.name, "role": e.role, "start": e.start, "end": e.end,
            "unsure": a.unsure, "local_done": a.local_done, "local_resolved": a.local_resolved, "local_left": left,
            "cloud_cands": a.cloud_cands, "cloud_done": a.cloud_done, "cloud_batch": a.cloud_batch, "person_like": a.person_like,
            "cloud_refusal": refusals.get(&e.id).cloned().flatten(), "by_src": src, "broken": broken,
        }));
    }
    let secs = db::kv_get(conn, "ai_ollama_req_secs").and_then(|s| s.parse::<f64>().ok()).filter(|v| *v > 0.0).unwrap_or(DEFAULT_OLLAMA_SECS);
    let est_full = ai::est_request_eur(conn, cfg);
    // What a request will cost the way it is sent: a batch at the discounted price.
    let est = est_full * cfg.ai.gemini.price_factor();
    let spent: HashMap<String, f64> = {
        let mut st = conn.prepare("SELECT provider, coalesce(sum(CASE WHEN state IN ('sending','batch') THEN max(est_eur,cost_eur) ELSE cost_eur END),0) FROM ai_requests GROUP BY provider")?;
        let v = st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, f64>(1)?)))?.collect::<Result<_, _>>()?;
        v
    };
    let requests: Vec<Value> = {
        let mut st = conn.prepare("SELECT id, provider, model, state, clips, grid, tokens_in, tokens_out, est_eur, cost_eur, ms, err, at FROM ai_requests ORDER BY id DESC LIMIT 12")?;
        let v = st
            .query_map([], |r| {
                Ok(json!({ "id": r.get::<_, i64>(0)?, "provider": r.get::<_, String>(1)?, "model": r.get::<_, String>(2)?, "state": r.get::<_, String>(3)?, "clips": r.get::<_, i64>(4)?,
                    "grid": r.get::<_, Option<String>>(5)?.is_some(), "tokens_in": r.get::<_, Option<i64>>(6)?, "tokens_out": r.get::<_, Option<i64>>(7)?, "est_eur": r.get::<_, f64>(8)?, "cost_eur": r.get::<_, f64>(9)?,
                    "ms": r.get::<_, Option<i64>>(10)?, "err": r.get::<_, Option<String>>(11)?, "at": r.get::<_, i64>(12)? }))
            })?
            .collect::<Result<_, _>>()?;
        v
    };
    let counts: (i64, i64) = conn.query_row("SELECT coalesce(sum(provider='ollama' AND state='ok'),0), coalesce(sum(provider='gemini' AND state='ok'),0) FROM ai_requests", [], |r| Ok((r.get(0)?, r.get(1)?)))?;
    let (key_ok, key_src) = providers::gemini_key_source(&cfg.ai.gemini);
    let g_spent = ai::spent_cloud(conn)?;
    Ok(json!({
        "epochs": epochs, "pver": ai::PVER, "per_grid": PER_GRID,
        "local": { "enabled": cfg.ai.ollama.enabled, "model": cfg.ai.ollama.model, "url": cfg.ai.ollama.url, "left": local_left, "requests": local_req, "secs_per_request": secs, "eta_secs": local_req as f64 * secs, "done_requests": counts.0 },
        "cloud": { "mode": cfg.ai.cloud_mode(), "model": cfg.ai.gemini.model, "requests": cloud_req, "est_request_eur": est, "est_eur": cloud_req as f64 * est,
                   "spent_eur": g_spent, "budget_eur": cfg.ai.budget_eur, "left_eur": (cfg.ai.budget_eur - g_spent).max(0.0), "key_ok": key_ok, "key_source": key_src,
                   "person_conf": cfg.ai.person_conf, "done_requests": counts.1,
                   "batch": cfg.ai.gemini.batch, "batch_discount": cfg.ai.gemini.batch_discount, "est_request_full_eur": est_full,
                   "waiting": batch_waiting(conn)?, "batches": batch_list(conn)? },
        "spent": spent, "min_conf": cfg.ai.min_conf, "requests": requests,
    }))
}

/// One request: which clip sat in which cell and what was answered.
pub fn request_detail(conn: &Connection, id: i64) -> rusqlite::Result<Value> {
    let mut st = conn.prepare(
        "SELECT a.cell, a.camera_id, c.name, a.path, a.ts, a.cls, a.species, a.conf, a.text, a.resolved FROM ai_verdicts a JOIN cameras c ON c.id=a.camera_id WHERE a.request_id=?1 ORDER BY a.cell",
    )?;
    let cells: Vec<Value> = st
        .query_map([id], |r| {
            let cls: String = r.get(5)?;
            Ok(json!({ "cell": r.get::<_, Option<i64>>(0)?, "camera_id": r.get::<_, i64>(1)?, "camera": r.get::<_, String>(2)?, "p": r.get::<_, String>(3)?, "ts": r.get::<_, i64>(4)?,
                "cls": cls, "cls_ru": ai::class_label(&cls), "species": r.get::<_, Option<String>>(6)?, "conf": r.get::<_, Option<f64>>(7)?, "note": r.get::<_, Option<String>>(8)?, "resolved": r.get::<_, i64>(9)? == 1 }))
        })?
        .collect::<Result<_, _>>()?;
    Ok(json!({ "id": id, "cells": cells }))
}

pub fn run_blocking(cfg: &Config, db_path: &Path, limit: Option<usize>) -> Result<(), String> {
    let job = Arc::new(StageJob::default());
    start(job.clone(), cfg.clone(), db_path.to_path_buf(), None, EscOpts { limit, local: true, cloud: true, since: None })?;
    loop {
        std::thread::sleep(Duration::from_secs(5));
        let st = job.snapshot();
        eprintln!("  {}/{} (сбоев {}){}", st.done, st.todo, st.failed, if st.share_waiting > 0 { " — ждём шару…" } else { "" });
        if !st.running {
            for u in &st.units {
                eprintln!("{} {} — {}/{} (сбоев {}) {}", u.state, u.name, u.done, u.total, u.bad, u.message);
            }
            for n in &st.notes {
                eprintln!("  · {n}");
            }
            return if st.error.is_empty() { Ok(()) } else { Err(st.error) };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::providers::mock;

    fn db() -> Connection {
        let dir = std::env::temp_dir().join(format!("camclean-esc-{}-{}", std::process::id(), db::fnv_hex(&[format!("{:?}", std::thread::current().id()).as_bytes()])));
        let _ = std::fs::remove_dir_all(&dir);
        let conn = db::open(&dir.join("t.sqlite")).unwrap();
        conn.execute_batch(
            "INSERT INTO cameras(id,name) VALUES (1,'cam');
             INSERT INTO epochs(id,camera_id,start_day,role,created,updated) VALUES (10,1,0,'nursery',0,0),(11,1,100,'coop',0,0),(12,1,200,'room',0,0);",
        )
        .unwrap();
        conn
    }

    fn item(epoch: i64, cls: &str) -> Item {
        Item { camera_id: 1, camera: "cam".into(), path: "a.mp4".into(), ts: 0, epoch_id: epoch, role: String::new(), dhash: "h".into(), cls: Some(cls.into()), t: 1.0, bbox: None, map: None, method: Default::default(), clean: true }
    }

    fn cloud_cfg(url: &str) -> Config {
        let mut cfg = Config::default();
        cfg.ai.cloud = "on".into();
        cfg.ai.gemini.url = url.into();
        cfg
    }

    const OK: &str = r#"{"candidates":[{"content":{"parts":[{"text":"{\"cells\":[]}"}]}}],"usageMetadata":{"promptTokenCount":10,"candidatesTokenCount":5}}"#;

    #[test]
    fn any_room_may_go_but_only_frames_the_gate_has_passed() {
        let m = mock::serve(200, OK);
        let cfg = cloud_cfg(&m.url);
        let conn = db();
        let g = providers::Gemini::with_key(&cfg, "k");
        let unseen = |epoch| Item { clean: false, ..item(epoch, "cat") };
        for e in [10, 11, 12] {
            assert!(ask_checked(&conn, &cfg, &g, &[unseen(e)], b"j", "q").is_err(), "a frame nobody has checked for people stays, epoch {e}");
        }
        // one unchecked frame holds the whole picture back
        assert!(ask_checked(&conn, &cfg, &g, &[item(11, "sheep"), unseen(10)], b"j", "q").is_err());
        assert!(ask_checked(&conn, &cfg, &g, &[item(12, "person")], b"j", "q").is_err(), "a person-like box stays local");
        assert_eq!(m.hits.load(Ordering::SeqCst), 0, "nothing was sent");
        assert!(ask_checked(&conn, &cfg, &g, &[item(10, "cat")], b"j", "q").is_ok(), "an empty nursery frame may go");
        assert!(ask_checked(&conn, &cfg, &g, &[item(12, "cat")], b"j", "q").is_ok());
        assert_eq!(m.hits.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn the_users_ban_and_a_switched_off_cloud_are_obeyed() {
        let m = mock::serve(200, OK);
        let cfg = cloud_cfg(&m.url);
        let conn = db();
        let g = providers::Gemini::with_key(&cfg, "k");
        conn.execute("UPDATE epochs SET no_cloud=1 WHERE id=11", []).unwrap();
        assert!(ask_checked(&conn, &cfg, &g, &[item(11, "cat")], b"j", "q").is_err(), "the epoch's own ban, read at send time");
        let mut never = cfg.clone();
        never.ai.never_cloud_roles = vec!["nursery".into()];
        let e = ask_checked(&conn, &never, &g, &[item(12, "cat"), item(10, "cat")], b"j", "q").unwrap_err();
        assert!(e.contains("роль запрещена"), "{e}");
        let mut dry = cfg.clone();
        dry.ai.cloud = "dry".into();
        assert!(ask_checked(&conn, &dry, &g, &[item(12, "cat")], b"j", "q").is_err(), "dry run sends nothing");
        assert_eq!(m.hits.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn spending_counts_reserved_requests_and_real_costs() {
        let conn = db();
        conn.execute_batch(
            "INSERT INTO ai_requests(provider,model,state,clips,hash,est_eur,cost_eur,at) VALUES
               ('gemini','m','ok',9,'a',0.001,0.002,0),('gemini','m','sending',9,'b',0.003,0,0),('gemini','m','dry',9,'c',0.5,0,0),('ollama','q','ok',9,'d',0,0,0);",
        )
        .unwrap();
        assert!((ai::spent(&conn, "gemini").unwrap() - 0.005).abs() < 1e-12, "dry runs cost nothing; a request in flight counts its reserve");
    }

    #[test]
    fn the_queue_holds_doubtful_clips_and_the_coops_confident_animals() {
        let conn = db();
        conn.execute_batch(
            "INSERT INTO files(camera_id,path,top,size,ts,ts_src,seen_run) VALUES (1,'u.mp4','',1,0,0,1),(1,'d.mp4','',1,0,0,1),(1,'r.mp4','',1,0,0,1),(1,'p.mp4','',1,0,0,1);
             INSERT INTO detect(camera_id,path,ts,epoch_id,hash,model,mode,state,verdict,cls,conf,prio,at) VALUES
               (1,'u.mp4',0,12,'h','m',0,1,'unsure','cat',0.3,3,0),
               (1,'d.mp4',0,11,'h','m',0,1,'animal','dog',0.89,1,0),
               (1,'r.mp4',0,12,'h','m',0,1,'animal','dog',0.89,3,0),
               (1,'p.mp4',0,11,'h','m',0,1,'person','person',0.9,2,0);",
        )
        .unwrap();
        let mut got: Vec<String> = queue(&conn, None).unwrap().into_iter().map(|i| i.path).collect();
        got.sort();
        assert_eq!(got, ["d.mp4", "u.mp4"], "a coop 'dog' is a hen to check; a room's dog and a coop's person are not asked");
    }

    #[test]
    fn batches_keep_epochs_apart_and_hold_nine() {
        let mut v: Vec<Item> = (0..11).map(|_| item(11, "sheep")).collect();
        v.push(item(12, "cat"));
        let b = batches(&v);
        assert_eq!(b.iter().map(|x| x.len()).collect::<Vec<_>>(), vec![9, 2, 1]);
    }

    // ---------------------------------------------------------------- batch mode

    use std::sync::Mutex as StdMutex;

    fn keyed_cfg(url: &str, tag: &str) -> Config {
        let mut cfg = cloud_cfg(url);
        let p = std::env::temp_dir().join(format!("camclean-key-{}-{tag}", std::process::id()));
        std::fs::write(&p, "test-key\n").unwrap();
        cfg.ai.gemini.key_env = String::new();
        cfg.ai.gemini.key_file = p.to_string_lossy().into();
        cfg
    }

    fn item_at(epoch: i64, cls: &str, path: &str) -> Item {
        Item { path: path.into(), ..item(epoch, cls) }
    }

    fn queued(items: Vec<Item>, tag: &str, est: f64) -> Queued {
        Queued { pic: Picture { items, jpeg: b"\xff\xd8jpeg".to_vec(), hash: format!("hash{tag}"), file: PathBuf::from(format!("hash{tag}.jpg")), failed: vec![] }, prompt: "q".into(), est }
    }

    fn ans(key: &str, cls: &str) -> Value {
        json!({ "metadata": { "key": key }, "response": { "candidates": [{ "content": { "parts": [{ "text": json!({ "cells": [{ "n": 1, "class": cls, "species": "fox", "confidence": 0.9 }] }).to_string() }] } }],
                                                          "usageMetadata": { "promptTokenCount": 1000, "candidatesTokenCount": 100 } } })
    }

    fn op(state: &str, answers: Vec<Value>) -> String {
        json!({ "name": "batches/job1", "metadata": { "state": state }, "done": state.contains("SUCCEEDED"), "response": { "inlinedResponses": { "inlinedResponses": answers } } }).to_string()
    }

    fn first_request_id(conn: &Connection) -> i64 {
        conn.query_row("SELECT min(id) FROM ai_requests", [], |r| r.get(0)).unwrap()
    }

    #[test]
    fn a_batch_is_written_before_it_is_sent_and_collected_after_a_restart() {
        let state = Arc::new(StdMutex::new("BATCH_STATE_PENDING".to_string()));
        let st2 = state.clone();
        let m = mock::serve_with(move |req| {
            let first = req.lines().next().unwrap_or("").to_string();
            if first.starts_with("POST") && first.contains(":batchGenerateContent") {
                (200, r#"{"name":"batches/job1"}"#.into())
            } else if first.starts_with("GET /v1beta/batches/job1") {
                let s = st2.lock().unwrap().clone();
                (200, op(&s, if s.contains("SUCCEEDED") { vec![ans("r1", "predator")] } else { vec![] }))
            } else {
                (404, r#"{"error":{"message":"no such thing"}}"#.into())
            }
        });
        let cfg = keyed_cfg(&m.url, "a");
        let conn = db();
        let g = providers::Gemini::with_key(&cfg, "test-key");
        let job = StageJob::default();
        let est = 0.001;
        let (grids, clips, reserved) = submit_chunk(&job, &cfg, &conn, &g, vec![queued(vec![item(11, "sheep")], "a", est)]).unwrap();
        assert_eq!((grids, clips), (1, 1));
        assert!((reserved - est).abs() < 1e-12);

        // what went over the wire: the batch call with the picture inline and our key for the answer
        let sent = m.log.lock().unwrap()[0].clone();
        assert!(sent.contains(":batchGenerateContent") && sent.contains("x-goog-api-key: test-key"), "{sent}");
        assert!(sent.contains("display_name") && sent.contains("inline_data") && sent.contains("\"key\":\"r1\""), "{sent}");

        // written down: the job, its name, the request waiting with its reserve, the clip's cell
        let (name, st): (String, String) = conn.query_row("SELECT name, state FROM ai_batches", [], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        assert_eq!((name.as_str(), st.as_str()), ("batches/job1", "pending"));
        let rs: String = conn.query_row("SELECT state FROM ai_requests", [], |r| r.get(0)).unwrap();
        assert_eq!(rs, "batch");
        assert!((ai::spent(&conn, "gemini").unwrap() - est).abs() < 1e-12, "the reserve counts against the budget while waiting");
        let refusals: HashMap<i64, Option<String>> = HashMap::from([(11, None)]);
        assert_eq!(cloud_skip(&conn, &cfg, &item(11, "sheep"), &refusals).unwrap(), Some("batch"), "a clip in a waiting batch is not sent a second time");

        // "restart": a fresh connection, the job is still pending at Google
        let path = conn.path().map(PathBuf::from).unwrap();
        drop(conn);
        let conn = db::open(&path).unwrap();
        let c = collect(&conn, &cfg).unwrap();
        assert_eq!((c.waiting, c.finished), (1, 0));
        assert!(has_open_batches(&conn));
        assert_eq!(batch_waiting(&conn).unwrap()["clips"], 1);

        // Google is done
        *state.lock().unwrap() = "BATCH_STATE_SUCCEEDED".into();
        let c = collect(&conn, &cfg).unwrap();
        assert_eq!((c.finished, c.requests, c.clips, c.resolved), (1, 1, 1, 1));
        let (cls, prov, conf, cost, req): (String, String, f64, f64, i64) =
            conn.query_row("SELECT cls, provider, conf, cost_eur, request_id FROM ai_verdicts", [], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))).unwrap();
        assert_eq!((cls.as_str(), prov.as_str(), req), ("predator", "gemini", first_request_id(&conn)));
        assert!((conf - 0.9).abs() < 1e-9);
        let want = (1000.0 * 0.25 + 100.0 * 1.50) / 1e6 * 0.95 * 0.5;
        assert!((cost - want).abs() < 1e-12, "the batch price: half of the normal one ({cost} vs {want})");
        let (rs, rc): (String, f64) = conn.query_row("SELECT state, cost_eur FROM ai_requests", [], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        assert_eq!(rs, "ok");
        assert!((rc - want).abs() < 1e-12);
        assert!((ai::spent(&conn, "gemini").unwrap() - want).abs() < 1e-12, "the real cost replaced the reserve");
        let bs: String = conn.query_row("SELECT state FROM ai_batches", [], |r| r.get(0)).unwrap();
        assert_eq!(bs, "ok");
        assert_eq!(cloud_skip(&conn, &cfg, &item(11, "sheep"), &refusals).unwrap(), Some("done"));
        // asked again: nothing is written twice
        let again = collect(&conn, &cfg).unwrap();
        assert_eq!((again.finished, again.waiting), (0, 0));
        assert_eq!(conn.query_row("SELECT count(*) FROM ai_verdicts", [], |r| r.get::<_, i64>(0)).unwrap(), 1);
    }

    #[test]
    fn batch_mode_obeys_the_same_gate_as_the_synchronous_one() {
        let m = mock::serve(200, r#"{"name":"batches/job1"}"#);
        let cfg = keyed_cfg(&m.url, "b");
        let conn = db();
        let g = providers::Gemini::with_key(&cfg, "test-key");
        let job = StageJob::default();
        // a picture with one unchecked frame, a person-like clip, an epoch the user banned
        conn.execute("UPDATE epochs SET no_cloud=1 WHERE id=12", []).unwrap();
        let (a, b, c) = (
            queued(vec![item_at(11, "sheep", "1.mp4"), Item { clean: false, ..item_at(10, "cat", "2.mp4") }], "1", 0.001),
            queued(vec![item_at(11, "person", "3.mp4")], "2", 0.001),
            queued(vec![item_at(12, "cat", "4.mp4")], "3", 0.001),
        );
        assert_eq!(submit_chunk(&job, &cfg, &conn, &g, vec![a, b, c]).unwrap(), (0, 0, 0.0));
        assert_eq!(m.hits.load(Ordering::SeqCst), 0, "nothing was sent");
        assert_eq!(conn.query_row("SELECT count(*) FROM ai_batches", [], |r| r.get::<_, i64>(0)).unwrap(), 0, "and nothing was written as waiting");
        // dry run and "off" send nothing either
        for mode in ["dry", "off"] {
            let mut c2 = cfg.clone();
            c2.ai.cloud = mode.into();
            assert_eq!(submit_chunk(&job, &c2, &conn, &g, vec![queued(vec![item_at(11, "sheep", "5.mp4")], "4", 0.001)]).unwrap(), (0, 0, 0.0));
        }
        assert_eq!(m.hits.load(Ordering::SeqCst), 0);
        // a coop clip goes
        assert_eq!(submit_chunk(&job, &cfg, &conn, &g, vec![queued(vec![item_at(11, "sheep", "6.mp4")], "5", 0.001)]).unwrap().0, 1);
        assert_eq!(m.hits.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn a_refused_batch_releases_the_reserve_and_the_key_stays_out_of_messages() {
        let m = mock::serve(400, r#"{"error":{"message":"request with test-key is invalid"}}"#);
        let cfg = keyed_cfg(&m.url, "c");
        let conn = db();
        let g = providers::Gemini::with_key(&cfg, "test-key");
        let e = submit_chunk(&StageJob::default(), &cfg, &conn, &g, vec![queued(vec![item(11, "sheep")], "c", 0.002)]).unwrap_err();
        assert!(e.contains("HTTP 400") && !e.contains("test-key"), "{e}");
        assert_eq!(ai::spent(&conn, "gemini").unwrap(), 0.0, "Google made no job: nothing stays reserved");
        let (bs, rs): (String, String) = conn.query_row("SELECT (SELECT state FROM ai_batches), (SELECT state FROM ai_requests)", [], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        assert_eq!((bs.as_str(), rs.as_str()), ("error", "error"));
        let refusals: HashMap<i64, Option<String>> = HashMap::from([(11, None)]);
        assert_eq!(cloud_skip(&conn, &cfg, &item(11, "sheep"), &refusals).unwrap(), None, "the clip can be asked again");
    }

    #[test]
    fn a_submit_whose_answer_was_lost_is_found_again_by_its_name_or_given_up() {
        let disp = Arc::new(StdMutex::new(String::new()));
        let d2 = disp.clone();
        let m = mock::serve_with(move |req| {
            let first = req.lines().next().unwrap_or("").to_string();
            if first.starts_with("POST") {
                (503, r#"{"error":{"message":"try later"}}"#.into())
            } else if first.starts_with("GET /v1beta/batches?") {
                let n = d2.lock().unwrap().clone();
                let ops = if n.is_empty() { vec![] } else { vec![json!({ "name": "batches/job1", "metadata": { "displayName": n, "state": "BATCH_STATE_RUNNING" } })] };
                (200, json!({ "operations": ops }).to_string())
            } else if first.starts_with("GET /v1beta/batches/job1") {
                (200, op("BATCH_STATE_RUNNING", vec![]))
            } else {
                (404, "{}".into())
            }
        });
        let cfg = keyed_cfg(&m.url, "d");
        let conn = db();
        let g = providers::Gemini::with_key(&cfg, "test-key");
        let e = submit_chunk(&StageJob::default(), &cfg, &conn, &g, vec![queued(vec![item(11, "sheep")], "d", 0.002)]).unwrap_err();
        assert!(e.contains("503"), "{e}");
        let (id, created, name, st): (i64, i64, Option<String>, String) = conn.query_row("SELECT id, created, name, state FROM ai_batches", [], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))).unwrap();
        assert_eq!((name, st.as_str()), (None, "preparing"), "may or may not exist at Google: kept, reserve kept");
        assert!(ai::spent(&conn, "gemini").unwrap() > 0.0);
        // not listed (yet): still waiting
        assert_eq!(collect(&conn, &cfg).unwrap().waiting, 1);
        // listed under its display name: adopted
        *disp.lock().unwrap() = display_name(id, created);
        let c = collect(&conn, &cfg).unwrap();
        assert_eq!(c.waiting, 1);
        let (name, st): (String, String) = conn.query_row("SELECT name, state FROM ai_batches", [], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        assert_eq!((name.as_str(), st.as_str()), ("batches/job1", "running"));
        // another job that never reached Google and is old enough: given up, the reserve is released
        conn.execute("INSERT INTO ai_batches(provider,model,state,requests,est_eur,discount,created) VALUES('gemini','m','preparing',1,0.5,0.5,1)", []).unwrap();
        let old = conn.last_insert_rowid();
        conn.execute("INSERT INTO ai_requests(provider,model,state,clips,hash,est_eur,at,batch_id) VALUES('gemini','m','batch',1,'x',0.5,1,?1)", [old]).unwrap();
        let before = ai::spent(&conn, "gemini").unwrap();
        let c = collect(&conn, &cfg).unwrap();
        assert_eq!(c.failed, 1);
        assert!((before - ai::spent(&conn, "gemini").unwrap() - 0.5).abs() < 1e-9);
    }

    #[test]
    fn a_failed_or_expired_job_gives_the_money_back_and_one_bad_request_does_not_spoil_the_rest() {
        let state = Arc::new(StdMutex::new(op("BATCH_STATE_EXPIRED", vec![])));
        let s2 = state.clone();
        let m = mock::serve_with(move |req| {
            let first = req.lines().next().unwrap_or("").to_string();
            if first.starts_with("POST") {
                (200, r#"{"name":"batches/job1"}"#.into())
            } else {
                (200, s2.lock().unwrap().clone())
            }
        });
        let cfg = keyed_cfg(&m.url, "e");
        let conn = db();
        let g = providers::Gemini::with_key(&cfg, "test-key");
        let job = StageJob::default();
        submit_chunk(&job, &cfg, &conn, &g, vec![queued(vec![item_at(11, "sheep", "1.mp4")], "e1", 0.002), queued(vec![item_at(11, "sheep", "2.mp4")], "e2", 0.002)]).unwrap();
        let c = collect(&conn, &cfg).unwrap();
        assert_eq!((c.failed, c.finished), (1, 0));
        assert_eq!(ai::spent(&conn, "gemini").unwrap(), 0.0);
        assert!(c.summary().unwrap().contains("не выполнено"));

        // a job where the first request succeeded and the second failed inside the job
        submit_chunk(&job, &cfg, &conn, &g, vec![queued(vec![item_at(11, "sheep", "1.mp4")], "e1", 0.002), queued(vec![item_at(11, "sheep", "2.mp4")], "e2", 0.002)]).unwrap();
        let ids: Vec<i64> = conn.prepare("SELECT id FROM ai_requests WHERE state='batch' ORDER BY id").unwrap().query_map([], |r| r.get(0)).unwrap().map(|x| x.unwrap()).collect();
        assert_eq!(ids.len(), 2);
        let bad = json!({ "metadata": { "key": format!("r{}", ids[1]) }, "error": { "code": 13, "message": "internal" } });
        *state.lock().unwrap() = op("BATCH_STATE_SUCCEEDED", vec![bad, ans(&format!("r{}", ids[0]), "wild")]);
        let c = collect(&conn, &cfg).unwrap();
        assert_eq!((c.finished, c.requests), (1, 1));
        let st: Vec<(i64, String)> = conn.prepare("SELECT id, state FROM ai_requests WHERE id>=?1 ORDER BY id").unwrap().query_map([ids[0]], |r| Ok((r.get(0)?, r.get(1)?))).unwrap().map(|x| x.unwrap()).collect();
        assert_eq!(st, vec![(ids[0], "ok".to_string()), (ids[1], "error".to_string())], "answers are matched by key, not by order");
        assert_eq!(conn.query_row("SELECT count(*) FROM ai_verdicts WHERE provider='gemini'", [], |r| r.get::<_, i64>(0)).unwrap(), 1);
    }

    #[test]
    fn the_price_estimate_undoes_the_batch_discount() {
        let conn = db();
        let cfg = Config::default();
        conn.execute_batch(
            "INSERT INTO ai_batches(id,provider,model,state,requests,discount,created) VALUES (1,'gemini','gemini-3.1-flash-lite','ok',1,0.5,0);
             INSERT INTO ai_requests(provider,model,state,clips,hash,est_eur,cost_eur,at,batch_id) VALUES ('gemini','gemini-3.1-flash-lite','ok',9,'h',0.001,0.002,0,1);",
        )
        .unwrap();
        let full = ai::est_request_eur(&conn, &cfg);
        assert!((full - 0.004).abs() < 1e-12, "{full}: 0.002 paid at half price = 0.004 normal");
        assert!(cfg.ai.gemini.batch && (cfg.ai.gemini.price_factor() - 0.5).abs() < 1e-12);
        let mut sync = cfg.clone();
        sync.ai.gemini.batch = false;
        assert_eq!(sync.ai.gemini.price_factor(), 1.0);
    }
}
