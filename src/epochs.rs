//! Stage 2 `epochs`: one frame per day and camera, taken from the clip nearest to 13:00,
//! reduced to a scene structure (see scene.rs). READ ONLY on the share.
//!
//! Resumable: every frame is stored in SQLite right after it is taken, so a stop, a crash
//! or a lost share only costs the frames in flight. A day is "done" when it has a frame
//! (and its picture in the cache) or was recorded as unreadable.

use crate::config::Config;
use crate::{db, profiles, scene, shift, sys};
use rusqlite::{params, Connection};
use serde::Serialize;
use std::collections::{HashSet, VecDeque};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Width of the picture kept for the screen (height follows the aspect ratio).
const JPG_W: u32 = 480;
/// Target time of day (seconds): the middle of the day is the most likely to be daylight.
const TARGET_SEC: i64 = 13 * 3600;
const FFMPEG_TIMEOUT: Duration = Duration::from_secs(90);
/// Time per frame when nothing has been measured yet.
pub const DEFAULT_FRAME_SECS: f64 = 0.6;

#[derive(Serialize, Clone, Default)]
pub struct ECam {
    pub name: String,
    pub id: i64,
    /// queued | working | done | stopped | error
    pub state: String,
    /// Days with video in the index.
    pub total: i64,
    /// Days with a result (frame or failure), including earlier runs.
    pub done: i64,
    pub ok_new: i64,
    pub failed_new: i64,
    pub message: String,
}

#[derive(Serialize, Clone, Default)]
pub struct EState {
    pub running: bool,
    pub stopping: bool,
    pub started: i64,
    pub finished: i64,
    pub error: String,
    pub workers: usize,
    pub todo: u64,
    pub done: u64,
    pub failed: u64,
    /// Workers currently waiting for the share to come back.
    pub share_waiting: usize,
    pub cameras: Vec<ECam>,
    pub notes: Vec<String>,
}

#[derive(Default)]
pub struct EJob {
    pub cancel: AtomicBool,
    pub state: Mutex<EState>,
    waiting: AtomicUsize,
    frame_micros: AtomicU64,
    frames: AtomicU64,
}

impl EJob {
    pub fn snapshot(&self) -> EState {
        let mut s = self.state.lock().unwrap().clone();
        s.share_waiting = self.waiting.load(Ordering::Relaxed);
        s
    }
}

/// `Ok(version line)` when ffmpeg starts.
pub fn check_ffmpeg(cfg: &Config) -> Result<String, String> {
    let mut cmd = Command::new(&cfg.tools.ffmpeg);
    cmd.arg("-version").stdin(Stdio::null()).stderr(Stdio::null());
    hide_window(&mut cmd);
    let out = cmd.output().map_err(|e| format!("ffmpeg не запускается ({}): {e}", cfg.tools.ffmpeg))?;
    let text = String::from_utf8_lossy(&out.stdout);
    Ok(text.lines().next().unwrap_or("ffmpeg").to_string())
}

#[cfg(windows)]
fn hide_window(cmd: &mut Command) {
    use std::os::windows::process::CommandExt;
    cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
}
#[cfg(not(windows))]
fn hide_window(_cmd: &mut Command) {}

pub fn cache_dir(cfg: &Config, camera_id: i64) -> PathBuf {
    Path::new(&cfg.storage.cache).join("epochs").join(camera_id.to_string())
}

pub fn frame_path(cfg: &Config, camera_id: i64, day: i64) -> PathBuf {
    cache_dir(cfg, camera_id).join(format!("{day}.jpg"))
}

/// Full-size picture of a day (the screen cache keeps only 480 px), made on demand.
pub fn big_frame_path(cfg: &Config, camera_id: i64, day: i64) -> PathBuf {
    cache_dir(cfg, camera_id).join("big").join(format!("{day}.jpg"))
}

/// Makes (or finds in the cache) the full-size picture of a day from the same clip as the
/// small one. READ ONLY on the share: the clip is only opened by ffmpeg.
pub fn make_big_frame(cfg: &Config, db_path: &Path, camera_id: i64, day: i64) -> Result<PathBuf, String> {
    let out = big_frame_path(cfg, camera_id, day);
    if out.exists() {
        return Ok(out);
    }
    let conn = db::open(db_path).map_err(|e| e.to_string())?;
    let (cam, rel): (String, Option<String>) = conn
        .query_row("SELECT c.name, d.clip FROM epoch_days d JOIN cameras c ON c.id=d.camera_id WHERE d.camera_id=?1 AND d.day=?2 AND d.state=1", params![camera_id, day], |r| Ok((r.get(0)?, r.get(1)?)))
        .map_err(|_| "для этого дня нет кадра".to_string())?;
    let rel = rel.ok_or("в индексе нет клипа этого дня")?;
    let clip = Path::new(&cfg.archive.root).join(&cam).join(&rel);
    if let Some(dir) = out.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let tmp = out.with_extension("tmp.jpg");
    let mut last = String::from("ffmpeg не вернул кадр");
    for seek in [Some("1"), None] {
        let mut cmd = Command::new(&cfg.tools.ffmpeg);
        cmd.args(["-nostdin", "-nostats", "-v", "error"]);
        if let Some(s) = seek {
            cmd.args(["-ss", s]);
        }
        cmd.arg("-i").arg(&clip).args(["-frames:v", "1", "-q:v", "3", "-update", "1", "-y"]).arg(&tmp);
        cmd.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
        hide_window(&mut cmd);
        let mut child = cmd.spawn().map_err(|e| format!("ffmpeg не запускается: {e}"))?;
        let t0 = Instant::now();
        let ok = loop {
            match child.try_wait() {
                Ok(Some(s)) => break s.success(),
                Ok(None) if t0.elapsed() > Duration::from_secs(60) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    last = "ffmpeg завис (шара не отвечает?)".into();
                    break false;
                }
                Ok(None) => std::thread::sleep(Duration::from_millis(20)),
                Err(e) => {
                    last = e.to_string();
                    break false;
                }
            }
        };
        if ok && tmp.exists() {
            std::fs::rename(&tmp, &out).map_err(|e| format!("кэш кадров: {e}"))?;
            return Ok(out);
        }
        let _ = std::fs::remove_file(&tmp);
    }
    Err(last)
}

/// Seconds per frame for one worker, measured on earlier runs.
pub fn frame_secs(conn: &Connection) -> f64 {
    db::kv_get(conn, "epochs_frame_secs").and_then(|s| s.parse().ok()).filter(|v: &f64| *v > 0.0).unwrap_or(DEFAULT_FRAME_SECS)
}

/// Days of a camera that still need a frame. `retry_failed` also takes the unreadable ones.
pub fn pending_days(conn: &Connection, cfg: &Config, camera_id: i64, retry_failed: bool) -> rusqlite::Result<(i64, Vec<i64>)> {
    let all: Vec<i64> = conn.prepare("SELECT DISTINCT day FROM rollup WHERE camera_id=?1 ORDER BY day")?.query_map([camera_id], |r| r.get(0))?.collect::<Result<_, _>>()?;
    let mut have_ok: HashSet<i64> = HashSet::new();
    let mut have_bad: HashSet<i64> = HashSet::new();
    let mut st = conn.prepare("SELECT day,state FROM epoch_days WHERE camera_id=?1")?;
    for row in st.query_map([camera_id], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)))? {
        let (day, state) = row?;
        if state == 1 && frame_path(cfg, camera_id, day).exists() {
            have_ok.insert(day);
        } else if state == 2 {
            have_bad.insert(day);
        }
    }
    let todo = all.iter().copied().filter(|d| !have_ok.contains(d) && (retry_failed || !have_bad.contains(d))).collect();
    Ok((all.len() as i64, todo))
}

/// Cameras that have video clips in the index: (id, name).
pub fn video_cameras(conn: &Connection) -> rusqlite::Result<Vec<(i64, String)>> {
    conn.prepare("SELECT id,name FROM cameras WHERE files>0 ORDER BY name")?.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?.collect()
}

pub fn start(job: Arc<EJob>, cfg: Config, db_path: PathBuf, only: Option<Vec<String>>, retry_failed: bool) -> Result<(), String> {
    if cfg.archive.root.trim().is_empty() {
        return Err("Не задан путь к архиву (Настройки)".into());
    }
    check_ffmpeg(&cfg)?;
    {
        let mut st = job.state.lock().unwrap();
        if st.running {
            return Err("Этап «Эпохи» уже идёт".into());
        }
        *st = EState { running: true, started: db::now(), workers: cfg.resources.workers.clamp(1, 8), ..Default::default() };
    }
    job.cancel.store(false, Ordering::SeqCst);
    job.frames.store(0, Ordering::SeqCst);
    job.frame_micros.store(0, Ordering::SeqCst);
    job.waiting.store(0, Ordering::SeqCst);
    std::thread::spawn(move || {
        if cfg.resources.prevent_sleep {
            sys::keep_awake(true);
        }
        let result = run(&job, &cfg, &db_path, only, retry_failed);
        sys::keep_awake(false);
        let mut st = job.state.lock().unwrap();
        st.running = false;
        st.stopping = false;
        st.finished = db::now();
        if let Err(e) = result {
            st.error = e;
        }
    });
    Ok(())
}

struct Ctx<'a> {
    job: &'a EJob,
    cfg: &'a Config,
    db_path: &'a Path,
    root: PathBuf,
}

fn run(job: &Arc<EJob>, cfg: &Config, db_path: &Path, only: Option<Vec<String>>, retry_failed: bool) -> Result<(), String> {
    let conn = db::open(db_path).map_err(|e| e.to_string())?;
    let e = |x: rusqlite::Error| x.to_string();
    let mut cams = video_cameras(&conn).map_err(e)?;
    if let Some(only) = only {
        cams.retain(|(_, n)| only.iter().any(|o| o == n));
    }
    conn.execute("INSERT INTO runs(kind,started,state) VALUES('epochs',?1,'running')", [db::now()]).map_err(e)?;
    let run_id = conn.last_insert_rowid();

    if retry_failed {
        for (id, _) in &cams {
            conn.execute("DELETE FROM epoch_days WHERE camera_id=?1 AND state=2", [id]).map_err(e)?;
        }
    }
    let mut queue: VecDeque<(usize, i64)> = VecDeque::new();
    let mut progress = Vec::new();
    for (idx, (id, name)) in cams.iter().enumerate() {
        let (total, todo) = pending_days(&conn, cfg, *id, false).map_err(e)?;
        progress.push(ECam { name: name.clone(), id: *id, state: if todo.is_empty() { "done".into() } else { "queued".into() }, total, done: total - todo.len() as i64, ..Default::default() });
        queue.extend(todo.into_iter().map(|d| (idx, d)));
    }
    {
        let mut st = job.state.lock().unwrap();
        st.todo = queue.len() as u64;
        st.cameras = progress;
    }
    let ctx = Ctx { job, cfg, db_path, root: PathBuf::from(&cfg.archive.root) };
    let queue = Mutex::new(queue);
    let workers = cfg.resources.workers.clamp(1, 8);
    std::thread::scope(|s| {
        for _ in 0..workers {
            s.spawn(|| worker(&ctx, &queue, &cams));
        }
    });

    // Update the per-frame time measured on this run (for the forecast), then suggest boundaries.
    let (n, micros) = (job.frames.load(Ordering::SeqCst), job.frame_micros.load(Ordering::SeqCst));
    if n >= 20 {
        let _ = db::kv_set(&conn, "epochs_frame_secs", &format!("{:.3}", micros as f64 / 1e6 / n as f64));
    }
    let stopped = job.cancel.load(Ordering::SeqCst);
    let mut notes = Vec::new();
    for (idx, (id, name)) in cams.iter().enumerate() {
        let new_frames = job.state.lock().unwrap().cameras[idx].ok_new;
        if new_frames == 0 {
            continue;
        }
        match profiles::regenerate(&conn, *id, profiles::sens_get(&conn, *id)) {
            Ok((added, _)) => {
                notes.push(format!("{name}: предложено границ — {added}"));
                if let Err(x) = profiles::export_camera(&conn, cfg, *id) {
                    notes.push(format!("{name}: профиль не записан ({x})"));
                }
            }
            Err(x) => notes.push(format!("{name}: границы не предложены ({x})")),
        }
        // how far the camera moved across each boundary (resumable: every pair is stored at once)
        match shift::compute_camera(&conn, cfg, *id, &|| job.cancel.load(Ordering::SeqCst)) {
            Ok(n) if n > 0 => notes.push(format!("{name}: сдвиг через границы — пар кадров {n}")),
            Ok(_) => {}
            Err(x) => notes.push(format!("{name}: сдвиг не посчитан ({x})")),
        }
    }
    {
        let mut st = job.state.lock().unwrap();
        st.notes = notes;
        for c in st.cameras.iter_mut() {
            if c.state == "working" || c.state == "queued" {
                c.state = if stopped { "stopped".into() } else { "done".into() };
            }
        }
    }
    conn.execute("UPDATE runs SET finished=?1, state=?2 WHERE id=?3", params![db::now(), if stopped { "stopped" } else { "done" }, run_id]).map_err(e)?;
    Ok(())
}

fn worker(ctx: &Ctx, queue: &Mutex<VecDeque<(usize, i64)>>, cams: &[(i64, String)]) {
    let conn = match db::open(ctx.db_path) {
        Ok(c) => c,
        Err(e) => {
            ctx.job.state.lock().unwrap().error = format!("база данных: {e}");
            ctx.job.cancel.store(true, Ordering::SeqCst);
            return;
        }
    };
    loop {
        if ctx.job.cancel.load(Ordering::SeqCst) {
            return;
        }
        let Some((idx, day)) = queue.lock().unwrap().pop_front() else { return };
        let (cam_id, cam) = (&cams[idx].0, &cams[idx].1);
        {
            let mut st = ctx.job.state.lock().unwrap();
            if st.cameras[idx].state == "queued" {
                st.cameras[idx].state = "working".into();
            }
        }
        let t0 = Instant::now();
        let outcome = process_day(ctx, &conn, *cam_id, cam, day);
        let mut st = ctx.job.state.lock().unwrap();
        match outcome {
            Outcome::Ok => {
                ctx.job.frames.fetch_add(1, Ordering::Relaxed);
                ctx.job.frame_micros.fetch_add(t0.elapsed().as_micros() as u64, Ordering::Relaxed);
                st.cameras[idx].ok_new += 1;
                st.cameras[idx].done += 1;
                st.done += 1;
            }
            Outcome::Failed(msg) => {
                st.cameras[idx].failed_new += 1;
                st.cameras[idx].done += 1;
                st.cameras[idx].message = msg;
                st.done += 1;
                st.failed += 1;
            }
            Outcome::Cancelled => {
                // The day goes back to "not done": nothing was written.
                return;
            }
        }
    }
}

enum Outcome {
    Ok,
    Failed(String),
    Cancelled,
}

/// Is the share reachable at all?
fn share_alive(root: &Path) -> bool {
    std::fs::read_dir(root).is_ok()
}

/// Waits (cancellable) until the share answers again. Returns false when cancelled.
fn wait_for_share(ctx: &Ctx) -> bool {
    ctx.job.waiting.fetch_add(1, Ordering::SeqCst);
    let mut delay = 5u64;
    let alive = loop {
        let mut cancelled = false;
        for _ in 0..delay {
            if ctx.job.cancel.load(Ordering::SeqCst) {
                cancelled = true;
                break;
            }
            std::thread::sleep(Duration::from_secs(1));
        }
        if cancelled {
            break false;
        }
        if share_alive(&ctx.root) {
            break true;
        }
        delay = (delay * 2).min(60);
    };
    ctx.job.waiting.fetch_sub(1, Ordering::SeqCst);
    alive
}

fn process_day(ctx: &Ctx, conn: &Connection, cam_id: i64, cam: &str, day: i64) -> Outcome {
    // Clips nearest to 13:00 first; tiny files (< 20 KiB) are probably broken, so they go last.
    let cands: Vec<(String, i64, i64)> = match conn
        .prepare_cached(
            "SELECT path,ts,size FROM files WHERE camera_id=?1 AND missing=0 AND ts>=?2 AND ts<?3
             ORDER BY (size<20480), abs((ts-?2)-?4) LIMIT 3",
        )
        .and_then(|mut st| st.query_map(params![cam_id, day * 86400, day * 86400 + 86400, TARGET_SEC], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?.collect::<Result<_, _>>())
    {
        Ok(v) => v,
        Err(e) => return Outcome::Failed(format!("база данных: {e}")),
    };
    let mut last_err = String::from("в этот день нет клипов в индексе");
    let jpg = frame_path(ctx.cfg, cam_id, day);
    if let Some(dir) = jpg.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    for (rel, ts, size) in &cands {
        let clip = ctx.root.join(cam).join(rel);
        let mut attempt = 0;
        loop {
            if ctx.job.cancel.load(Ordering::SeqCst) {
                return Outcome::Cancelled;
            }
            match extract(&ctx.cfg.tools.ffmpeg, &clip, &jpg) {
                Ok(f) => {
                    let saved = conn.execute(
                        "INSERT OR REPLACE INTO epoch_days(camera_id,day,state,clip,clip_ts,clip_size,edges,bright,sat,err,at) VALUES(?1,?2,1,?3,?4,?5,?6,?7,?8,NULL,?9)",
                        params![cam_id, day, rel, ts, size, f.edges, f.bright as f64, f.sat as f64, db::now()],
                    );
                    return match saved {
                        Ok(_) => Outcome::Ok,
                        Err(e) => Outcome::Failed(format!("база данных: {e}")),
                    };
                }
                Err(e) => {
                    last_err = format!("{rel}: {e}");
                    if !share_alive(&ctx.root) {
                        // Not the clip's fault: wait for the share and try the same clip again.
                        if !wait_for_share(ctx) {
                            return Outcome::Cancelled;
                        }
                        continue;
                    }
                    attempt += 1;
                    if attempt < 2 && clip.exists() {
                        std::thread::sleep(Duration::from_secs(2)); // a hiccup of the share: once more
                        continue;
                    }
                    break;
                }
            }
        }
    }
    let saved = conn.execute(
        "INSERT OR REPLACE INTO epoch_days(camera_id,day,state,clip,clip_ts,clip_size,edges,bright,sat,err,at) VALUES(?1,?2,2,NULL,NULL,NULL,NULL,NULL,NULL,?3,?4)",
        params![cam_id, day, last_err, db::now()],
    );
    match saved {
        Ok(_) => Outcome::Failed(last_err),
        Err(e) => Outcome::Failed(format!("база данных: {e}")),
    }
}

/// One ffmpeg run: writes the screen picture to `jpg` and returns the scene features.
fn extract(ffmpeg: &str, clip: &Path, jpg: &Path) -> Result<scene::Features, String> {
    // Skip the first second (some cameras start with a broken frame); very short clips: from the start.
    for seek in [Some("1"), None] {
        match extract_once(ffmpeg, clip, jpg, seek) {
            Ok(f) => return Ok(f),
            Err(e) if seek.is_none() => return Err(e),
            Err(_) => continue,
        }
    }
    unreachable!()
}

fn extract_once(ffmpeg: &str, clip: &Path, jpg: &Path, seek: Option<&str>) -> Result<scene::Features, String> {
    let tmp = jpg.with_extension("tmp.jpg");
    let graph = format!("split=2[a][b];[a]scale={JPG_W}:-2[j];[b]scale={}:{}:flags=area,format=rgb24[r]", scene::RAW_W, scene::RAW_H);
    let mut cmd = Command::new(ffmpeg);
    cmd.args(["-nostdin", "-nostats", "-v", "error"]);
    if let Some(s) = seek {
        cmd.args(["-ss", s]);
    }
    cmd.arg("-i").arg(clip).args(["-filter_complex", &graph, "-map", "[j]", "-frames:v", "1", "-q:v", "6", "-update", "1", "-y"]).arg(&tmp);
    cmd.args(["-map", "[r]", "-frames:v", "1", "-f", "rawvideo", "-pix_fmt", "rgb24", "pipe:1"]);
    cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    hide_window(&mut cmd);
    let mut child = cmd.spawn().map_err(|e| format!("ffmpeg не запускается: {e}"))?;
    let mut out = child.stdout.take().unwrap();
    let mut err = child.stderr.take().unwrap();
    let reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = out.read_to_end(&mut buf);
        buf
    });
    let err_reader = std::thread::spawn(move || {
        let mut buf = String::new();
        let _ = err.read_to_string(&mut buf);
        buf
    });
    let t0 = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(s)) => break Ok(s),
            Ok(None) if t0.elapsed() > FFMPEG_TIMEOUT => {
                let _ = child.kill();
                let _ = child.wait();
                break Err("ffmpeg завис (шара не отвечает?), остановлен через 90 с".to_string());
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(20)),
            Err(e) => break Err(e.to_string()),
        }
    };
    let raw = reader.join().unwrap_or_default();
    let stderr = err_reader.join().unwrap_or_default();
    let status = status?;
    if !status.success() || raw.len() != scene::RAW_W * scene::RAW_H * 3 {
        let _ = std::fs::remove_file(&tmp);
        let tail: String = stderr.trim().lines().last().unwrap_or("").chars().take(200).collect();
        return Err(if tail.is_empty() { "ffmpeg не вернул кадр".into() } else { tail });
    }
    std::fs::rename(&tmp, jpg).map_err(|e| format!("кэш кадров: {e}"))?;
    scene::features(&raw).ok_or_else(|| "кадр неверного размера".to_string())
}

/// Used by the CLI: run synchronously and print progress.
pub fn run_blocking(cfg: &Config, db_path: &Path) -> Result<(), String> {
    let job = Arc::new(EJob::default());
    start(job.clone(), cfg.clone(), db_path.to_path_buf(), None, false)?;
    loop {
        std::thread::sleep(Duration::from_secs(5));
        let st = job.snapshot();
        eprintln!("  кадров {}/{} (ошибок {}){}", st.done, st.todo, st.failed, if st.share_waiting > 0 { " — ждём шару…" } else { "" });
        if !st.running {
            for c in &st.cameras {
                eprintln!("{} {} — дней {}/{} (+{} кадров, {} без кадра) {}", c.state, c.name, c.done, c.total, c.ok_new, c.failed_new, c.message);
            }
            for n in &st.notes {
                eprintln!("  {n}");
            }
            return if st.error.is_empty() { Ok(()) } else { Err(st.error) };
        }
    }
}
