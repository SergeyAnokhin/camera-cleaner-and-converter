//! Incremental "once a month" mode (docs/design.md §10, stage M6): one button / `camclean monthly`.
//!
//! Chain: index → frames of the new days (epochs) → drift check → motion → detector → local AI →
//! AI verdicts into blocks → blocks → the month card. Everything works on the NEW clips only:
//! the stages get a per-camera `since` day, old results are found by their hashes and not recomputed,
//! and what is outdated by the method version is only counted, never touched.
//!
//! The run never decides anything for the user and changes nothing on the share (it reads): the blocks it
//! builds wait for the user's approval, and the re-encode of the new clips is a separate button after it.
//! A camera whose new days look like a different scene is left out ("возможно, новая эпоха"): the results
//! of a wrong profile would propose wrong junk.

use crate::analysis::{self, EpochInfo, MotionOpts, Scope};
use crate::config::Config;
use crate::stage::{StageJob, Unit};
use crate::{blocks, convert, db, detect, epochs, escalate, indexer, learn, scene, sys};
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

const E2S: fn(rusqlite::Error) -> String = |e| e.to_string();

/// (id, ru label)
const STEPS: &[(&str, &str)] = &[
    ("index", "Индекс новых клипов"),
    ("frames", "Кадры новых дней"),
    ("drift", "Проверка: та же ли это сцена"),
    ("motion", "Движение в новых клипах"),
    ("detect", "Люди и звери (YOLO)"),
    ("escalate", "Спорные клипы (Ollama)"),
    ("ai_apply", "Вердикты ИИ → блоки"),
    ("blocks", "Блоки на удаление"),
    ("card", "Карточка «что накопилось»"),
];

/// Default wall-clock seconds per clip of each step, replaced by what the previous runs measured.
fn default_rate(step: &str) -> f64 {
    match step {
        "index" => 0.003,
        "motion" => 0.45,
        "detect" => 0.4,
        "escalate" => 9.0,
        _ => 0.0,
    }
}

fn rate(conn: &Connection, step: &str) -> f64 {
    db::kv_get(conn, &format!("monthly_rate:{step}")).and_then(|s| s.parse().ok()).filter(|v: &f64| *v > 0.0).unwrap_or_else(|| default_rate(step))
}

/// Cameras the monthly mode works on: those with epochs (the epochs stage has seen them).
fn cameras(conn: &Connection) -> Result<Vec<(i64, String)>, String> {
    conn.prepare("SELECT DISTINCT c.id, c.name FROM cameras c JOIN epochs e ON e.camera_id=c.id ORDER BY c.name")
        .and_then(|mut s| s.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<Result<_, _>>())
        .map_err(E2S)
}

/// First day of the clips that are new for the camera: the mark of the previous monthly run, else the day
/// of the newest analysed clip. `None` = the camera was never analysed (the whole pipeline is not run yet).
pub fn since_of(conn: &Connection, camera_id: i64) -> Option<i64> {
    if let Some(d) = db::kv_get(conn, &format!("monthly_mark:{camera_id}")).and_then(|s| s.parse::<i64>().ok()) {
        return Some(d);
    }
    conn.query_row("SELECT max(ts) FROM motion WHERE camera_id=?1", [camera_id], |r| r.get::<_, Option<i64>>(0)).ok().flatten().map(|t| t.div_euclid(86400))
}

pub fn since_map(conn: &Connection, cams: &[(i64, String)]) -> HashMap<i64, i64> {
    cams.iter().filter_map(|(id, _)| since_of(conn, *id).map(|d| (*id, d))).collect()
}

fn fmt_day(d: i64) -> String {
    crate::timeparse::day_iso(d)
}

// ---------------------------------------------------------------- the plan ("План на месяц")

/// What a monthly run would do and cost: clips, time, junk and savings, money for the cloud.
pub fn plan(conn: &Connection, cfg: &Config) -> Result<Value, String> {
    let cams = cameras(conn)?;
    let since = since_map(conn, &cams);
    let mut rows = Vec::new();
    let (mut t_clips, mut t_bytes, mut t_secs) = (0i64, 0i64, 0.0f64);
    let (mut t_junk, mut t_save, mut t_conv_bytes) = (0f64, 0f64, 0i64);
    // share of the archive that turned out to be junk on this installation (decided blocks + proposed)
    let (junk_b, all_b): (i64, i64) = conn
        .query_row("SELECT coalesce((SELECT sum(bytes) FROM blocks WHERE status IN ('approved','quarantined','purged','new','later')),0), coalesce((SELECT sum(bytes) FROM cameras),0)", [], |r| Ok((r.get(0)?, r.get(1)?)))
        .map_err(E2S)?;
    let junk_share = if all_b > 0 { junk_b as f64 / all_b as f64 } else { 0.0 };
    let eps = convert::epoch_ranges(conn, cfg, None).map_err(E2S)?;
    for (cid, name) in &cams {
        let Some(&d) = since.get(cid) else {
            rows.push(json!({ "id": cid, "name": name, "first_run": true, "note": "Камера ещё не анализировалась: сначала обычный путь (движение → блоки)" }));
            continue;
        };
        let t0 = d * 86400;
        let (clips, bytes, todo): (i64, i64, i64) = conn
            .query_row(
                "SELECT count(*), coalesce(sum(f.size),0), coalesce(sum(NOT EXISTS (SELECT 1 FROM motion m WHERE m.camera_id=f.camera_id AND m.path=f.path)),0) FROM files f WHERE f.camera_id=?1 AND f.missing=0 AND f.ts>=?2",
                params![cid, t0],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .map_err(E2S)?;
        // the index may find more than it knows now: the walk costs the same per clip as before
        let secs = clips as f64 * rate(conn, "index") + todo as f64 * rate(conn, "motion") + todo as f64 * 0.3 * rate(conn, "detect") + todo as f64 * 0.03 * rate(conn, "escalate");
        let junk = bytes as f64 * junk_share;
        // the re-encode of the new clips of the epochs that are switched on
        let (mut conv_clips, mut conv_bytes, mut conv_save, mut conv_secs, mut known) = (0i64, 0i64, 0f64, 0f64, 0);
        for e in eps.iter().filter(|e| e.camera_id == *cid && e.q.enabled) {
            let (c, b) = convert::queue_stats(conn, cfg, e, Some(d)).map_err(E2S)?;
            conv_clips += c;
            conv_bytes += b;
            if let Some(fc) = convert::forecast(conn, cfg, e, c, b).map_err(E2S)?.as_object() {
                if let Some(ratio) = fc.get("ratio").and_then(Value::as_f64) {
                    conv_save += (b as f64 * (1.0 - ratio)).max(0.0);
                    known += 1;
                }
                conv_secs += fc.get("secs").and_then(Value::as_f64).unwrap_or(0.0);
            }
        }
        t_clips += clips;
        t_bytes += bytes;
        t_secs += secs + conv_secs;
        t_junk += junk;
        t_save += conv_save;
        t_conv_bytes += conv_bytes;
        rows.push(json!({
            "id": cid, "name": name, "since": d, "since_iso": fmt_day(d), "clips": clips, "bytes": bytes, "to_analyse": todo, "secs": secs, "junk_bytes": junk,
            "convert": { "clips": conv_clips, "bytes": conv_bytes, "saved_bytes": conv_save, "secs": conv_secs, "forecast_known": known > 0 },
        }));
    }
    let ai = ai_spend(conn, cfg);
    let mut warnings: Vec<String> = Vec::new();
    if let Err(e) = epochs::check_ffmpeg(cfg) {
        warnings.push(format!("ffmpeg: {e}"));
    }
    if cfg.archive.root.trim().is_empty() {
        warnings.push("Не задан путь к архиву".into());
    }
    if cfg.convert.is_live() {
        warnings.push("Боевой режим конвертера включён: пережатие после чистки заменит файлы (оригиналы уйдут в карантин)".into());
    }
    Ok(json!({
        "cameras": rows,
        "total": { "clips": t_clips, "bytes": t_bytes, "secs": t_secs, "junk_bytes": t_junk, "convert_saved_bytes": t_save, "convert_bytes": t_conv_bytes, "freed_bytes": t_junk + t_save },
        "ai": ai, "warnings": warnings, "steps": STEPS.iter().map(|s| json!({ "id": s.0, "label": s.1 })).collect::<Vec<_>>(),
        "junk_share": junk_share, "last": last_run(conn).map_err(E2S)?,
        "cloud_mode": cfg.ai.cloud_mode(), "ollama": cfg.ai.ollama.enabled,
    }))
}

/// What the AI cost lately, and what a month at this pace would cost.
fn ai_spend(conn: &Connection, cfg: &Config) -> Value {
    let since = db::now() - 30 * 86400;
    let (n, eur): (i64, f64) = conn
        .query_row("SELECT count(*), coalesce(sum(cost_eur),0) FROM ai_requests WHERE provider<>'ollama' AND state='ok' AND at>=?1", [since], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap_or((0, 0.0));
    let spent_total: f64 = conn.query_row("SELECT coalesce(sum(cost_eur),0) FROM ai_requests WHERE provider<>'ollama' AND state='ok'", [], |r| r.get(0)).unwrap_or(0.0);
    json!({ "last30_requests": n, "last30_eur": eur, "budget_eur": cfg.ai.budget_eur, "spent_total_eur": spent_total, "left_eur": (cfg.ai.budget_eur - spent_total).max(0.0), "cloud": cfg.ai.cloud_mode() })
}

fn last_run(conn: &Connection) -> rusqlite::Result<Value> {
    conn.query_row("SELECT id,started,finished,state FROM monthly_runs ORDER BY id DESC LIMIT 1", [], |r| Ok(json!({ "id": r.get::<_, i64>(0)?, "started": r.get::<_, i64>(1)?, "finished": r.get::<_, Option<i64>>(2)?, "state": r.get::<_, String>(3)? })))
        .optional()
        .map(|o| o.unwrap_or(Value::Null))
}

pub fn last_card(conn: &Connection) -> rusqlite::Result<Value> {
    let r: Option<(i64, String, String, String, String, i64, Option<i64>, String)> = conn
        .query_row("SELECT id,card,steps,plan,since,started,finished,state FROM monthly_runs ORDER BY id DESC LIMIT 1", [], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?, r.get(7)?))
        })
        .optional()?;
    Ok(match r {
        Some((id, card, steps, plan, since, started, finished, state)) => json!({
            "id": id, "card": serde_json::from_str::<Value>(&card).unwrap_or(Value::Null), "steps": serde_json::from_str::<Value>(&steps).unwrap_or(Value::Null),
            "plan": serde_json::from_str::<Value>(&plan).unwrap_or(Value::Null), "since": serde_json::from_str::<Value>(&since).unwrap_or(Value::Null), "started": started, "finished": finished, "state": state,
        }),
        None => Value::Null,
    })
}

// ---------------------------------------------------------------- drift check

/// Does a new day of the camera look like a different scene than the epoch it would join?
/// Compares each new day with the last days before `since` using the camera's own noise level
/// (the same thresholds as the epoch suggestions).
pub fn drift(conn: &Connection, camera_id: i64, since: i64) -> Result<Option<Value>, String> {
    let days = crate::profiles::load_days(conn, camera_id).map_err(E2S)?;
    let (all, _) = crate::profiles::comparable(days);
    let (hist, new): (Vec<_>, Vec<_>) = all.into_iter().partition(|d| d.day < since);
    if hist.len() < 5 || new.is_empty() {
        return Ok(None);
    }
    let level = crate::profiles::sens_get(conn, camera_id);
    let gaps = scene::gaps(&hist);
    let (max_across, min_drop) = scene::thresholds(&gaps, level);
    let tail = &hist[hist.len().saturating_sub(5)..];
    let mut within: Vec<f32> = Vec::new();
    for i in 0..tail.len() {
        for j in i + 1..tail.len() {
            within.push(scene::sim(&tail[i].v, &tail[j].v));
        }
    }
    within.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let within = within.get(within.len() / 2).copied().unwrap_or(0.85);
    let accepted = db::kv_get(conn, &format!("monthly_drift_ok:{camera_id}")).and_then(|s| s.parse::<i64>().ok()).unwrap_or(i64::MIN);
    let mut flagged = Vec::new();
    for d in new.iter().filter(|d| d.day > accepted) {
        let mut s: Vec<f32> = tail.iter().map(|h| scene::sim(&h.v, &d.v)).collect();
        s.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        let across = s[s.len() / 2];
        if across < max_across && within - across > min_drop {
            flagged.push((d.day, across));
        }
    }
    // one odd day (a person in the frame, fog) is not a new scene: it takes two flagged days
    if flagged.len() < 2 {
        return Ok(None);
    }
    let (first, score) = flagged[0];
    Ok(Some(json!({ "day": first, "day_iso": fmt_day(first), "days": flagged.len(), "score": (score * 1000.0).round() / 1000.0, "threshold": (max_across * 1000.0).round() / 1000.0 })))
}

/// The epochs stage may have suggested a new boundary among the new days: that is the same finding.
fn suggested_epoch(conn: &Connection, camera_id: i64, since: i64) -> Result<Option<Value>, String> {
    let r: Option<(i64, f64)> = conn
        .query_row("SELECT start_day, coalesce(score,0) FROM epochs WHERE camera_id=?1 AND origin='auto' AND confirmed=0 AND role='' AND start_day>=?2 ORDER BY start_day LIMIT 1", params![camera_id, since - 3], |r| Ok((r.get(0)?, r.get(1)?)))
        .optional()
        .map_err(E2S)?;
    Ok(r.map(|(d, score)| json!({ "day": d, "day_iso": fmt_day(d), "score": score, "suggested": true })))
}

// ---------------------------------------------------------------- the run

#[derive(Clone, Default)]
pub struct MOpts {
    /// Ask the cloud about doubtful clips too (the settings and the epochs still decide: dry run, budget, nursery).
    pub cloud: bool,
    /// Only these cameras (names); everything with epochs otherwise.
    pub cameras: Option<Vec<String>>,
}

pub struct Handles {
    pub index: Arc<indexer::Job>,
    pub epochs: Arc<epochs::EJob>,
    pub m: Arc<StageJob>,
}

fn unit(name: &str) -> Vec<Unit> {
    vec![Unit { name: name.into(), state: "queued".into(), ..Default::default() }]
}

fn set_steps(conn: &Connection, run_id: i64, steps: &Value) {
    let _ = conn.execute("UPDATE monthly_runs SET steps=?2 WHERE id=?1", params![run_id, steps.to_string()]);
}

pub fn start(h: Handles, cfg: Config, db_path: PathBuf, opts: MOpts) -> Result<i64, String> {
    if cfg.archive.root.trim().is_empty() {
        return Err("Не задан путь к архиву (Настройки)".into());
    }
    epochs::check_ffmpeg(&cfg)?;
    let conn = db::open(&db_path).map_err(E2S)?;
    let mut cams = cameras(&conn)?;
    if let Some(only) = &opts.cameras {
        cams.retain(|(_, n)| only.contains(n));
    }
    if cams.is_empty() {
        return Err("Нет камер с эпохами: сначала этапы «Индекс» и «Эпохи»".into());
    }
    let since = since_map(&conn, &cams);
    if since.is_empty() {
        return Err("Ни одна камера ещё не анализировалась: сначала обычный путь (профиль → движение → блоки)".into());
    }
    // a camera that was never analysed is not walked, framed or analysed here
    cams.retain(|(id, _)| since.contains_key(id));
    let plan_v = plan(&conn, &cfg)?;
    conn.execute(
        "INSERT INTO monthly_runs(started,state,since,steps,plan) VALUES(?1,'running',?2,'[]',?3)",
        params![db::now(), serde_json::to_string(&since.iter().map(|(k, v)| (k.to_string(), *v)).collect::<HashMap<_, _>>()).unwrap_or_default(), plan_v.to_string()],
    )
    .map_err(E2S)?;
    let run_id = conn.last_insert_rowid();
    h.m.begin("monthly", cfg.resources.workers.clamp(1, 8), 0, unit("старт"))?;
    std::thread::spawn(move || {
        if cfg.resources.prevent_sleep {
            sys::keep_awake(true);
        }
        let r = run(&h, &cfg, &db_path, run_id, &opts, cams, since);
        sys::keep_awake(false);
        let stopped = h.m.cancelled();
        if let Ok(c) = db::open(&db_path) {
            let state = if r.is_err() { "error" } else if stopped { "stopped" } else { "done" };
            let _ = c.execute("UPDATE monthly_runs SET finished=?2, state=?3, note=?4 WHERE id=?1", params![run_id, db::now(), state, r.as_ref().err().cloned().unwrap_or_default()]);
        }
        h.m.end(r);
    });
    Ok(run_id)
}

/// Waits for the index / epochs job of the app, passing the stop request on.
pub(crate) fn wait_other(m: &StageJob, running: &dyn Fn() -> bool, stop: &dyn Fn(), msg: &dyn Fn() -> String) {
    let mut stopped = false;
    while running() {
        if m.cancelled() && !stopped {
            stop();
            stopped = true;
        }
        let t = msg();
        m.unit(0, |u| u.message = t);
        std::thread::sleep(Duration::from_millis(700));
    }
}

fn step_done(steps: &mut Vec<Value>, id: &str, state: &str, note: &str) {
    if let Some(s) = steps.iter_mut().find(|s| s["id"] == id) {
        s["state"] = json!(state);
        s["note"] = json!(note);
    }
}

fn run(h: &Handles, cfg: &Config, db_path: &Path, run_id: i64, opts: &MOpts, cams: Vec<(i64, String)>, since: HashMap<i64, i64>) -> Result<(), String> {
    let m = &h.m;
    let conn = db::open(db_path).map_err(E2S)?;
    let n = STEPS.len();
    let mut steps: Vec<Value> = STEPS.iter().map(|s| json!({ "id": s.0, "label": s.1, "state": "pending", "note": "" })).collect();
    set_steps(&conn, run_id, &json!(steps));
    let mut warnings: Vec<String> = Vec::new();
    let names: Vec<String> = cams.iter().map(|c| c.1.clone()).collect();
    // cameras left out because their new days look like a different scene
    let mut held: HashMap<i64, Value> = HashMap::new();
    let label = |i: usize| format!("{}/{} · {}", i + 1, n, STEPS[i].1);
    let mut walls: HashMap<&str, (f64, u64)> = HashMap::new();

    macro_rules! begin_step {
        ($i:expr, $u:expr) => {{
            if m.cancelled() {
                return Ok(());
            }
            steps[$i]["state"] = json!("running");
            set_steps(&conn, run_id, &json!(steps));
            m.restep(&label($i), $u);
        }};
    }
    macro_rules! end_step {
        ($i:expr, $state:expr, $note:expr) => {{
            step_done(&mut steps, STEPS[$i].0, $state, &$note);
            set_steps(&conn, run_id, &json!(steps));
        }};
    }

    // ---- 0: index
    begin_step!(0, unit("Обход шары"));
    let t = Instant::now();
    indexer::start(h.index.clone(), cfg.clone(), db_path.to_path_buf(), Some(names.clone()))?;
    wait_other(m, &|| h.index.snapshot().running, &|| h.index.cancel.store(true, std::sync::atomic::Ordering::SeqCst), &|| "идёт обход камер…".into());
    let st = h.index.snapshot();
    if !st.error.is_empty() {
        end_step!(0, "error", st.error);
        return Err(format!("Индекс: {}", st.error));
    }
    m.unit(0, |u| u.state = "done".into());
    let new_clips: i64 = since.iter().map(|(c, d)| conn.query_row("SELECT count(*) FROM files WHERE camera_id=?1 AND missing=0 AND ts>=?2", params![c, d * 86400], |r| r.get::<_, i64>(0)).unwrap_or(0)).sum();
    walls.insert("index", (t.elapsed().as_secs_f64(), new_clips.max(0) as u64));
    end_step!(0, "done", format!("новых клипов: {new_clips}"));

    // ---- 1: frames of the new days
    begin_step!(1, unit("Кадры новых дней"));
    epochs::start(h.epochs.clone(), cfg.clone(), db_path.to_path_buf(), Some(names.clone()), false)?;
    wait_other(m, &|| h.epochs.snapshot().running, &|| h.epochs.cancel.store(true, std::sync::atomic::Ordering::SeqCst), &|| {
        let s = h.epochs.snapshot();
        format!("кадров: {}/{}", s.done, s.todo)
    });
    let es = h.epochs.snapshot();
    if !es.error.is_empty() {
        end_step!(1, "error", es.error);
        return Err(format!("Кадры дней: {}", es.error));
    }
    m.unit(0, |u| u.state = "done".into());
    end_step!(1, "done", format!("кадров взято: {}", es.done));

    // ---- 2: the same scene?
    begin_step!(2, unit("Сравнение новых дней с эпохой"));
    for (cid, name) in &cams {
        let Some(&d) = since.get(cid) else { continue };
        let found = match suggested_epoch(&conn, *cid, d)? {
            Some(v) => Some(v),
            None => drift(&conn, *cid, d)?,
        };
        if let Some(v) = found {
            warnings.push(format!("{name}: возможно, новая эпоха с {} — камеру пропускаю, решите на экране «Эпохи»", v["day_iso"].as_str().unwrap_or("?")));
            held.insert(*cid, v);
        }
    }
    m.unit(0, |u| u.state = "done".into());
    end_step!(2, "done", if held.is_empty() { "все камеры продолжают свои эпохи".to_string() } else { format!("камер с возможной новой эпохой: {}", held.len()) });
    let active: HashMap<i64, i64> = since.iter().filter(|(c, _)| !held.contains_key(c)).map(|(c, d)| (*c, *d)).collect();

    // ---- 3: motion
    begin_step!(3, unit("Подбор эпох"));
    let eps: Vec<EpochInfo> = {
        let all = analysis::role_epochs(&conn, None).map_err(E2S)?;
        let mut v = Vec::new();
        for e in analysis::narrow_since(all, &active).into_iter().filter(|e| analysis::needs_analysis(&e.role)) {
            let ctx = analysis::EpochCtx::load(&conn, &e.method.mp(), &e).map_err(E2S)?;
            if ctx.has_profile {
                v.push(e);
            } else {
                warnings.push(format!("{}: нет профиля эпохи — движение не считалось (сначала «Профиль»)", e.label()));
            }
        }
        v
    };
    for (cid, name) in &cams {
        if active.contains_key(cid) && !eps.iter().any(|e| e.camera_id == *cid) && !warnings.iter().any(|w| w.starts_with(&format!("{name}:"))) {
            warnings.push(format!("{name}: новые клипы лежат в эпохе без роли (или в «Тесте») — анализ пропущен; выберите роль на экране «Эпохи»"));
        }
    }
    if eps.is_empty() {
        m.unit(0, |u| u.state = "done".into());
        end_step!(3, "skipped", "нет эпох для анализа");
    } else {
        let units: Vec<Unit> = eps.iter().map(|e| Unit { name: e.label(), id: e.id, state: "queued".into(), ..Default::default() }).collect();
        m.restep(&label(3), units);
        let t = Instant::now();
        let before = m.snapshot().done;
        let r = analysis::run_motion(m, cfg, db_path, &crate::motion::Params::default(), eps.clone(), &MotionOpts { scope: Scope::All, limit: None, only_stale: false, since: None });
        let done = m.snapshot().done.saturating_sub(before);
        walls.insert("motion", (t.elapsed().as_secs_f64(), done));
        match r {
            Ok(()) => end_step!(3, "done", format!("клипов посчитано: {done}")),
            Err(e) => {
                end_step!(3, "error", e);
                return Err(format!("Движение: {e}"));
            }
        }
    }

    // ---- 4: detector
    begin_step!(4, unit("Модель YOLO"));
    if eps.is_empty() {
        m.unit(0, |u| u.state = "done".into());
        end_step!(4, "skipped", "нечего проверять");
    } else {
        match detect::model_status(cfg) {
            Err(e) => {
                warnings.push(format!("Детектор недоступен: {e}. Блоки построены без проверки на людей и зверей и помечены."));
                m.unit(0, |u| u.state = "done".into());
                end_step!(4, "skipped", e);
            }
            Ok(model) => {
                db::kv_set(&conn, "detect_model_id", &model).map_err(E2S)?;
                let units: Vec<Unit> = eps.iter().map(|e| Unit { name: e.label(), id: e.id, state: "queued".into(), ..Default::default() }).collect();
                m.restep(&label(4), units);
                let t = Instant::now();
                let before = m.snapshot().done;
                let r = detect::run_detect(m, cfg, db_path, &model, eps.clone(), &detect::DetOpts { limit: None, samples: true, only_stale: false, since: None });
                let done = m.snapshot().done.saturating_sub(before);
                walls.insert("detect", (t.elapsed().as_secs_f64(), done));
                match r {
                    Ok(()) => end_step!(4, "done", format!("клипов проверено: {done}")),
                    Err(e) => {
                        warnings.push(format!("Детектор остановился: {e}"));
                        end_step!(4, "error", e);
                    }
                }
            }
        }
    }

    // ---- 5: doubtful clips (local model; the cloud only when asked, and only as the settings allow)
    // Answers of Gemini batches sent earlier (and by earlier runs): taken before anything new is asked.
    if let Ok(c) = escalate::collect(&conn, cfg) {
        if c.finished + c.failed > 0 || !c.errors.is_empty() {
            if let Some(s) = c.summary() {
                warnings.push(s);
            }
        }
    }
    begin_step!(5, unit("Ollama"));
    if !cfg.ai.ollama.enabled || eps.is_empty() {
        m.unit(0, |u| u.state = "done".into());
        end_step!(5, "skipped", if cfg.ai.ollama.enabled { "нет эпох" } else { "локальный ИИ выключен в настройках" });
    } else {
        let mut items = escalate::queue(&conn, None).map_err(E2S)?;
        items.retain(|it| active.get(&it.camera_id).is_some_and(|d| it.ts >= d * 86400));
        let eopts = escalate::EscOpts { limit: None, local: true, cloud: opts.cloud, since: None };
        m.restep(&label(5), escalate::units(cfg, &eopts));
        if items.is_empty() {
            end_step!(5, "done", "спорных клипов нет");
        } else {
            let cnt = items.len();
            let t = Instant::now();
            match escalate::run(m, cfg, db_path, items, &eopts) {
                Ok(()) => {
                    walls.insert("escalate", (t.elapsed().as_secs_f64(), cnt as u64));
                    end_step!(5, "done", format!("спорных клипов: {cnt}"));
                }
                Err(e) => {
                    warnings.push(format!("Спорные клипы не доразобраны: {e}"));
                    end_step!(5, "error", e);
                }
            }
        }
    }

    // ---- 6: verdicts into blocks, 7: blocks
    begin_step!(6, unit("Вердикты"));
    let mut applied = 0;
    for e in &eps {
        applied += learn::ai_apply_epoch(&conn, e).map_err(E2S)?;
    }
    m.unit(0, |u| {
        u.state = "done".into();
        u.message = format!("{applied}");
    });
    end_step!(6, "done", format!("клипов пересчитано: {applied}"));

    begin_step!(7, unit("Блоки"));
    let mut conn2 = db::open(db_path).map_err(E2S)?;
    let ids: Vec<i64> = active.keys().copied().collect();
    let built = if ids.is_empty() { Value::Null } else { blocks::build(&mut conn2, Some(&ids))? };
    m.unit(0, |u| {
        u.state = "done".into();
        u.message = format!("блоков: {}", built["blocks"]);
    });
    end_step!(7, "done", format!("блоков: {}", built["blocks"]));

    // ---- 8: the card, the marks, the measured speeds
    begin_step!(8, unit("Карточка"));
    for (step, (secs, clips)) in &walls {
        if *clips >= 20 && *secs > 1.0 {
            let _ = db::kv_set(&conn, &format!("monthly_rate:{step}"), &format!("{:.4}", secs / *clips as f64));
        }
    }
    if !m.cancelled() {
        for (cid, _) in &active {
            // the next run starts from the newest day this one has seen
            let top: Option<i64> = conn.query_row("SELECT max(ts) FROM files WHERE camera_id=?1 AND missing=0", [cid], |r| r.get(0)).ok().flatten();
            if let Some(t) = top {
                let _ = db::kv_set(&conn, &format!("monthly_mark:{cid}"), &t.div_euclid(86400).to_string());
            }
        }
    }
    let card = card(&conn, cfg, run_id, &cams, &since, &held, &warnings, &eps).map_err(|e| format!("карточка: {e}"))?;
    conn.execute("UPDATE monthly_runs SET card=?2 WHERE id=?1", params![run_id, card.to_string()]).map_err(E2S)?;
    m.unit(0, |u| u.state = "done".into());
    end_step!(8, "done", "готова");
    Ok(())
}

// ---------------------------------------------------------------- the card

/// "Что накопилось за месяц": junk per camera, findings, doubtful clips, what waits for a decision, what is outdated.
#[allow(clippy::too_many_arguments)]
fn card(conn: &Connection, cfg: &Config, run_id: i64, cams: &[(i64, String)], since: &HashMap<i64, i64>, held: &HashMap<i64, Value>, warnings: &[String], eps: &[EpochInfo]) -> Result<Value, String> {
    let mut rows = Vec::new();
    let (mut t_clips, mut t_bytes, mut t_junk_clips, mut t_junk_bytes) = (0i64, 0i64, 0i64, 0i64);
    for (cid, name) in cams {
        let Some(&d) = since.get(cid) else { continue };
        let t0 = d * 86400;
        let (clips, bytes): (i64, i64) = conn.query_row("SELECT count(*), coalesce(sum(size),0) FROM files WHERE camera_id=?1 AND missing=0 AND ts>=?2", params![cid, t0], |r| Ok((r.get(0)?, r.get(1)?))).map_err(E2S)?;
        let (bl, jc, jb): (i64, i64, i64) = conn
            .query_row(
                "SELECT count(DISTINCT b.id), count(*), coalesce(sum(bc.size),0) FROM block_clips bc JOIN blocks b ON b.id=bc.block_id WHERE bc.camera_id=?1 AND bc.ts>=?2 AND bc.keep=0 AND b.status IN ('new','later')",
                params![cid, t0],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .map_err(E2S)?;
        let (people, animals, unsure): (i64, i64, i64) = conn
            .query_row(
                "SELECT coalesce(sum(d.verdict='person' AND coalesce(e.role,'') NOT IN ('nursery','room')),0), coalesce(sum(d.verdict='animal'),0), coalesce(sum(d.verdict='unsure'),0)
                 FROM detect d LEFT JOIN epochs e ON e.id=d.epoch_id WHERE d.camera_id=?1 AND d.ts>=?2 AND d.state=1",
                params![cid, t0],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .map_err(E2S)?;
        let analysed: i64 = conn.query_row("SELECT count(*) FROM motion WHERE camera_id=?1 AND ts>=?2", params![cid, t0], |r| r.get(0)).map_err(E2S)?;
        t_clips += clips;
        t_bytes += bytes;
        t_junk_clips += jc;
        t_junk_bytes += jb;
        rows.push(json!({
            "id": cid, "name": name, "since": d, "since_iso": fmt_day(d), "clips": clips, "bytes": bytes, "analysed": analysed,
            "junk": { "blocks": bl, "clips": jc, "bytes": jb }, "findings": { "people": people, "animals": animals }, "doubtful": unsure,
            "held": held.get(cid).cloned().unwrap_or(Value::Null),
        }));
    }
    // everything that waits for the user (not just the new part)
    let waiting = blocks::summary(conn).map_err(E2S)?;
    // outdated by the method version: counted, never touched without the button
    let mut outdated = 0usize;
    let mut outdated_epochs = 0;
    for e in analysis::role_epochs(conn, None).map_err(E2S)?.iter().filter(|e| analysis::needs_analysis(&e.role)) {
        if let Ok(ctx) = analysis::EpochCtx::load(conn, &e.method.mp(), e) {
            if ctx.has_profile {
                let k = analysis::stale_rows(conn, e, &ctx.hash).map(|v| v.len()).unwrap_or(0);
                if k > 0 {
                    outdated += k;
                    outdated_epochs += 1;
                }
            }
        }
    }
    let _ = eps;
    let ai = ai_spend(conn, cfg);
    Ok(json!({
        "run_id": run_id, "at": db::now(), "cameras": rows,
        "total": { "clips": t_clips, "bytes": t_bytes, "junk_clips": t_junk_clips, "junk_bytes": t_junk_bytes },
        "waiting": { "blocks": waiting["proposed"]["blocks"], "clips": waiting["proposed"]["clips"], "bytes": waiting["proposed"]["bytes"], "findings": waiting["findings"] },
        "outdated": { "clips": outdated, "epochs": outdated_epochs },
        "ai": ai, "warnings": warnings,
        "convert_mode": cfg.convert.mode,
    }))
}

/// The user says the new days are the same scene: the camera takes part in the next run.
pub fn accept_drift(conn: &Connection, camera_id: i64, day: i64) -> Result<(), String> {
    db::kv_set(conn, &format!("monthly_drift_ok:{camera_id}"), &day.to_string()).map_err(E2S)
}

/// Start days of the last run for the re-encode of the new clips (a camera without an entry is left out).
pub fn last_since(conn: &Connection) -> HashMap<i64, i64> {
    let s: Option<String> = conn.query_row("SELECT since FROM monthly_runs WHERE state IN ('done','stopped') ORDER BY id DESC LIMIT 1", [], |r| r.get(0)).ok();
    s.and_then(|s| serde_json::from_str::<HashMap<String, i64>>(&s).ok()).map(|m| m.into_iter().filter_map(|(k, v)| k.parse::<i64>().ok().map(|k| (k, v))).collect()).unwrap_or_default()
}

/// CLI `camclean monthly [--plan]`: prints the plan, or runs and prints the card.
pub fn run_blocking(cfg: &Config, db_path: &Path, plan_only: bool, cloud: bool) -> Result<(), String> {
    let conn = db::open(db_path).map_err(E2S)?;
    if plan_only {
        println!("{}", serde_json::to_string_pretty(&plan(&conn, cfg)?).map_err(|e| e.to_string())?);
        return Ok(());
    }
    let h = Handles { index: Arc::new(indexer::Job::default()), epochs: Arc::new(epochs::EJob::default()), m: Arc::new(StageJob::default()) };
    let m = h.m.clone();
    start(h, cfg.clone(), db_path.to_path_buf(), MOpts { cloud, cameras: None })?;
    let mut last = String::new();
    loop {
        std::thread::sleep(Duration::from_secs(2));
        let st = m.snapshot();
        let line = format!("{} {}/{}", st.step, st.done, st.todo);
        if line != last {
            eprintln!("  {line}");
            last = line;
        }
        if !st.running {
            for n in &st.notes {
                eprintln!("  {n}");
            }
            if !st.error.is_empty() {
                return Err(st.error);
            }
            break;
        }
    }
    let c = last_card(&conn).map_err(E2S)?;
    println!("{}", serde_json::to_string_pretty(&c["card"]).map_err(|e| e.to_string())?);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::analysis::EpochInfo;
    use crate::config::Config;

    fn mem() -> Connection {
        let dir = std::env::temp_dir().join(format!("camclean-monthly-{}-{:?}", std::process::id(), std::thread::current().id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let conn = db::open(&dir.join("t.sqlite")).unwrap();
        conn.execute("INSERT INTO cameras(name) VALUES('camA')", []).unwrap();
        conn.execute("INSERT INTO cameras(name) VALUES('camB')", []).unwrap();
        for c in [1, 2] {
            conn.execute("INSERT INTO epochs(camera_id,start_day,role,created,updated) VALUES(?1,100,'garden',0,0)", [c]).unwrap();
        }
        conn
    }

    fn clip(conn: &Connection, cam: i64, path: &str, day: i64, size: i64) {
        conn.execute("INSERT INTO files(camera_id,path,top,size,ts,ts_src,seen_run,missing) VALUES(?1,?2,'',?3,?4,0,1,0)", params![cam, path, size, day * 86400 + 100]).unwrap();
    }

    fn analysed(conn: &Connection, cam: i64, path: &str, day: i64) {
        conn.execute("INSERT INTO motion(camera_id,path,ts,size,epoch_id,hash,state,at) VALUES(?1,?2,?3,1,?1,'h',1,0)", params![cam, path, day * 86400 + 100]).unwrap();
    }

    #[test]
    fn since_prefers_the_mark_then_the_newest_analysed_clip() {
        let conn = mem();
        assert_eq!(since_of(&conn, 1), None, "a camera that was never analysed is not part of the monthly run");
        analysed(&conn, 1, "a", 120);
        analysed(&conn, 1, "b", 130);
        assert_eq!(since_of(&conn, 1), Some(130));
        db::kv_set(&conn, "monthly_mark:1", "140").unwrap();
        assert_eq!(since_of(&conn, 1), Some(140));
        let cams = vec![(1, "camA".to_string()), (2, "camB".to_string())];
        let m = since_map(&conn, &cams);
        assert_eq!(m.len(), 1);
        assert_eq!(m[&1], 140);
    }

    #[test]
    fn the_plan_counts_only_the_new_clips() {
        let conn = mem();
        let cfg = Config::default();
        analysed(&conn, 1, "old1", 110);
        analysed(&conn, 1, "old2", 120);
        clip(&conn, 1, "old1", 110, 1000);
        clip(&conn, 1, "old2", 120, 1000);
        clip(&conn, 1, "new1", 121, 5000);
        clip(&conn, 1, "new2", 125, 5000);
        clip(&conn, 2, "other", 125, 9999);
        let p = plan(&conn, &cfg).unwrap();
        let rows = p["cameras"].as_array().unwrap();
        let a = rows.iter().find(|r| r["name"] == "camA").unwrap();
        // from the day of the newest analysed clip: that day's clip is included (hashes skip what is done)
        assert_eq!(a["since"], 120);
        assert_eq!(a["clips"], 3);
        assert_eq!(a["to_analyse"], 2, "the clip that already has a result is not counted");
        assert_eq!(a["bytes"], 11000);
        let b = rows.iter().find(|r| r["name"] == "camB").unwrap();
        assert_eq!(b["first_run"], true);
        assert_eq!(p["total"]["clips"], 3);
        assert!(p["steps"].as_array().unwrap().len() >= 8);
    }

    #[test]
    fn narrowing_keeps_old_results_out_of_the_work_and_out_of_the_hash() {
        let mk = |start, end| EpochInfo { id: 1, camera_id: 1, camera: "camA".into(), name: String::new(), role: "garden".into(), zones: "[]".into(), start, end, method: Default::default(), mver: 0, pend: end, from_day: start };
        let since: HashMap<i64, i64> = [(1, 150)].into();
        let kept = analysis::narrow_since(vec![mk(100, 200), mk(10, 90), mk(160, 300)], &since);
        assert_eq!(kept.len(), 2, "an epoch that ended before the new days is not touched");
        assert_eq!(kept[0].ts_range().0, 150 * 86400);
        assert_eq!(kept[1].ts_range().0, 160 * 86400);
        // the method hash does not depend on where the work starts
        let p = crate::motion::Params::default();
        assert_eq!(analysis::profile_hash(&p, &mk(100, 200)), analysis::profile_hash(&p, &kept[0]));
        // other cameras are not in the map: dropped
        let other = EpochInfo { camera_id: 9, ..mk(100, 200) };
        assert!(analysis::narrow_since(vec![other], &since).is_empty());
    }

    fn edges(seed: u32, shift: usize) -> Vec<u8> {
        // a "scene": blocks of edges; `seed` changes the scene, `shift` is the small day-to-day noise
        let (w, h) = (64usize, 36usize);
        let mut v = vec![0u8; w * h];
        let mut s = seed.wrapping_mul(2654435761).wrapping_add(7);
        let mut rects = Vec::new();
        for _ in 0..8 {
            s = s.wrapping_mul(1664525).wrapping_add(1013904223);
            let (x, y) = ((s >> 8) as usize % 50, (s >> 16) as usize % 28);
            rects.push((x, y));
        }
        for (x, y) in rects {
            for dy in 0..8 {
                for dx in 0..10 {
                    let (xx, yy) = ((x + dx + shift % 2) % w, (y + dy) % h);
                    v[yy * w + xx] = 200;
                }
            }
        }
        v
    }

    fn day_frame(conn: &Connection, day: i64, scene: u32) {
        conn.execute("INSERT INTO epoch_days(camera_id,day,state,edges,bright,sat,at) VALUES(1,?1,1,?2,120,40,0)", params![day, edges(scene, day as usize)]).unwrap();
    }

    #[test]
    fn a_new_scene_needs_two_odd_days_and_can_be_accepted() {
        let conn = mem();
        for d in 100..130 {
            day_frame(&conn, d, 1);
        }
        // the same scene continues: nothing to report
        for d in 130..134 {
            day_frame(&conn, d, 1);
        }
        assert!(drift(&conn, 1, 130).unwrap().is_none());
        // one odd day (a person in the frame, fog): not a new scene yet
        day_frame(&conn, 134, 99);
        assert!(drift(&conn, 1, 130).unwrap().is_none());
        // a second one in a row: a possible new epoch, named by its first day
        day_frame(&conn, 135, 99);
        let d = drift(&conn, 1, 130).unwrap().expect("drift");
        assert_eq!(d["day"], 134);
        assert_eq!(d["days"], 2);
        // "this is the same epoch": accepted up to a day, the camera is not held any more
        accept_drift(&conn, 1, 135).unwrap();
        assert!(drift(&conn, 1, 130).unwrap().is_none());
        // too little history: no verdict
        assert!(drift(&conn, 1, 103).unwrap().is_none());
    }

    #[test]
    fn the_last_run_gives_the_days_for_the_re_encode_of_new_clips_only() {
        let conn = mem();
        assert!(last_since(&conn).is_empty());
        conn.execute("INSERT INTO monthly_runs(started,state,since) VALUES(1,'done','{\"1\":120,\"2\":130}')", []).unwrap();
        let m = last_since(&conn);
        assert_eq!((m[&1], m[&2]), (120, 130));
        // a run that failed is not a base for the re-encode
        conn.execute("INSERT INTO monthly_runs(started,state,since) VALUES(2,'error','{\"1\":999}')", []).unwrap();
        assert_eq!(last_since(&conn)[&1], 120);
    }
}
