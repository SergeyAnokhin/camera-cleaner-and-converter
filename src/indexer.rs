//! Stage 1 `index`: walk the share (read only), store every clip with its start time.
//!
//! Safe by construction: nothing is written to the share; a camera is only marked
//! "missing files" after a COMPLETE walk without a single unreadable folder.

use crate::config::Config;
use crate::{db, sys, timeparse};
use rusqlite::{params, Connection};
use serde::Serialize;
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, UNIX_EPOCH};

const VIDEO_EXT: &[&str] = &["mp4", "mkv", "avi", "mov", "264", "ts", "mpg", "mpeg", "m4v", "wmv", "flv"];
const BATCH: usize = 5000;
/// A camera-hour with at least this many clips = "continuous recording" (Yi writes 60/hour).
pub const DENSE_CLIPS: i64 = 30;

#[derive(Serialize, Clone, Default)]
pub struct CamProgress {
    pub name: String,
    /// queued | scanning | done | incomplete | interrupted | error
    pub state: String,
    pub files: u64,
    pub bytes: u64,
    pub dirs: u64,
    pub errors: u64,
    pub secs: f64,
    pub last_dir: String,
    pub message: String,
}

#[derive(Serialize, Clone, Default)]
pub struct JobState {
    pub running: bool,
    pub stopping: bool,
    pub run_id: i64,
    pub started: i64,
    pub finished: i64,
    pub error: String,
    pub cameras: Vec<CamProgress>,
}

#[derive(Default)]
pub struct Job {
    pub cancel: AtomicBool,
    pub state: Mutex<JobState>,
}

impl Job {
    pub fn snapshot(&self) -> JobState {
        self.state.lock().unwrap().clone()
    }
}

/// Names of camera folders: top-level directories of the share that are not ignored.
pub fn list_cameras(cfg: &Config) -> Result<Vec<String>, String> {
    let root = Path::new(&cfg.archive.root);
    let rd = std::fs::read_dir(root).map_err(|e| format!("{}: {e}", root.display()))?;
    let mut names: Vec<String> = rd
        .filter_map(|e| e.ok())
        .filter(|e| e.file_type().map(|t| t.is_dir()).unwrap_or(false))
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| !is_ignored(&cfg.archive.ignore_dirs, n))
        .collect();
    names.sort();
    Ok(names)
}

fn is_ignored(list: &[String], name: &str) -> bool {
    name.starts_with('.') || list.iter().any(|i| i.eq_ignore_ascii_case(name))
}

/// Starts the index in a background thread. `only` limits it to some cameras.
pub fn start(job: Arc<Job>, cfg: Config, db_path: PathBuf, only: Option<Vec<String>>) -> Result<(), String> {
    {
        let mut st = job.state.lock().unwrap();
        if st.running {
            return Err("Индекс уже идёт".into());
        }
        if cfg.archive.root.trim().is_empty() {
            return Err("Не задан путь к архиву (Настройки)".into());
        }
        *st = JobState { running: true, started: db::now(), ..Default::default() };
    }
    job.cancel.store(false, Ordering::SeqCst);
    std::thread::spawn(move || {
        let result = run(&job, &cfg, &db_path, only);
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

fn run(job: &Arc<Job>, cfg: &Config, db_path: &Path, only: Option<Vec<String>>) -> Result<(), String> {
    if cfg.resources.prevent_sleep {
        sys::keep_awake(true);
    }
    let result = run_inner(job, cfg, db_path, only);
    sys::keep_awake(false);
    result
}

fn run_inner(job: &Arc<Job>, cfg: &Config, db_path: &Path, only: Option<Vec<String>>) -> Result<(), String> {
    let conn = db::open(db_path).map_err(|e| e.to_string())?;
    let mut names = list_cameras(cfg)?;
    if let Some(only) = only {
        names.retain(|n| only.iter().any(|o| o == n));
    }
    conn.execute("INSERT INTO runs(kind,started,state) VALUES('index',?1,'running')", [db::now()]).map_err(|e| e.to_string())?;
    let run_id = conn.last_insert_rowid();
    {
        let mut st = job.state.lock().unwrap();
        st.run_id = run_id;
        st.cameras = names.iter().map(|n| CamProgress { name: n.clone(), state: "queued".into(), ..Default::default() }).collect();
    }
    let queue: Mutex<VecDeque<(usize, String)>> = Mutex::new(names.iter().cloned().enumerate().collect());
    let workers = cfg.resources.workers.clamp(1, 8);
    std::thread::scope(|s| {
        for _ in 0..workers {
            s.spawn(|| loop {
                if job.cancel.load(Ordering::SeqCst) {
                    return;
                }
                let next = queue.lock().unwrap().pop_front();
                let Some((idx, name)) = next else { return };
                scan_camera(job, cfg, db_path, run_id, idx, &name);
            });
        }
    });
    let state = if job.cancel.load(Ordering::SeqCst) { "stopped" } else { "done" };
    conn.execute("UPDATE runs SET finished=?1, state=?2 WHERE id=?3", params![db::now(), state, run_id]).map_err(|e| e.to_string())?;
    Ok(())
}

struct Row {
    path: String,
    top: String,
    size: i64,
    ts: i64,
    ts_src: i64,
}

fn set_progress(job: &Job, idx: usize, f: impl FnOnce(&mut CamProgress)) {
    let mut st = job.state.lock().unwrap();
    if let Some(c) = st.cameras.get_mut(idx) {
        f(c);
    }
}

fn read_dir_retry(job: &Job, dir: &Path) -> Result<std::fs::ReadDir, String> {
    let mut last = String::new();
    for delay in [0u64, 2, 5, 15] {
        for _ in 0..delay {
            if job.cancel.load(Ordering::SeqCst) {
                return Err("остановлено".into());
            }
            std::thread::sleep(Duration::from_secs(1));
        }
        match std::fs::read_dir(dir) {
            Ok(rd) => return Ok(rd),
            Err(e) => last = e.to_string(),
        }
    }
    Err(last)
}

fn flush(conn: &mut Connection, camera_id: i64, run_id: i64, rows: &mut Vec<Row>) -> rusqlite::Result<()> {
    if rows.is_empty() {
        return Ok(());
    }
    let tx = conn.transaction()?;
    {
        let mut st = tx.prepare_cached(
            "INSERT INTO files(camera_id,path,top,size,ts,ts_src,seen_run,missing) VALUES(?1,?2,?3,?4,?5,?6,?7,0)
             ON CONFLICT(camera_id,path) DO UPDATE SET size=excluded.size, ts=excluded.ts, ts_src=excluded.ts_src,
               seen_run=excluded.seen_run, missing=0",
        )?;
        for r in rows.iter() {
            st.execute(params![camera_id, r.path, r.top, r.size, r.ts, r.ts_src, run_id])?;
        }
    }
    tx.commit()?;
    rows.clear();
    Ok(())
}

fn scan_camera(job: &Job, cfg: &Config, db_path: &Path, run_id: i64, idx: usize, name: &str) {
    let t0 = Instant::now();
    set_progress(job, idx, |c| c.state = "scanning".into());
    let outcome = scan_camera_inner(job, cfg, db_path, run_id, idx, name, t0);
    let secs = t0.elapsed().as_secs_f64();
    set_progress(job, idx, |c| {
        c.secs = secs;
        if let Err(e) = &outcome {
            c.state = "error".into();
            c.message = e.clone();
        }
    });
    if let Err(e) = outcome {
        if let Ok(conn) = db::open(db_path) {
            let _ = conn.execute("UPDATE cameras SET state='error', last_error=?2 WHERE name=?1", params![name, e]);
        }
    }
}

fn scan_camera_inner(job: &Job, cfg: &Config, db_path: &Path, run_id: i64, idx: usize, name: &str, t0: Instant) -> Result<(), String> {
    let mut conn = db::open(db_path).map_err(|e| e.to_string())?;
    conn.execute("INSERT OR IGNORE INTO cameras(name) VALUES(?1)", [name]).map_err(|e| e.to_string())?;
    let camera_id: i64 = conn.query_row("SELECT id FROM cameras WHERE name=?1", [name], |r| r.get(0)).map_err(|e| e.to_string())?;
    conn.execute("UPDATE cameras SET state='scanning', last_error=NULL WHERE id=?1", [camera_id]).map_err(|e| e.to_string())?;

    let root = PathBuf::from(&cfg.archive.root).join(name);
    let mut stack: Vec<(PathBuf, String)> = vec![(root, String::new())];
    let mut rows: Vec<Row> = Vec::with_capacity(BATCH + 100);
    let (mut files, mut bytes, mut dirs, mut errors) = (0u64, 0u64, 0u64, 0u64);
    let (mut other_files, mut other_bytes) = (0i64, 0i64);
    let mut last_error = String::new();
    let mut stopped = false;

    while let Some((dir, rel)) = stack.pop() {
        if job.cancel.load(Ordering::SeqCst) {
            stopped = true;
            break;
        }
        let rd = match read_dir_retry(job, &dir) {
            Ok(rd) => rd,
            Err(e) => {
                if job.cancel.load(Ordering::SeqCst) {
                    stopped = true;
                    break;
                }
                errors += 1;
                last_error = format!("{}: {e}", dir.display());
                continue;
            }
        };
        dirs += 1;
        let comps: Vec<&str> = rel.split('/').filter(|s| !s.is_empty()).collect();
        let top = comps.first().copied().unwrap_or("").to_string();
        for entry in rd {
            let Ok(entry) = entry else {
                errors += 1;
                continue;
            };
            let Ok(ft) = entry.file_type() else {
                errors += 1;
                continue;
            };
            let fname = entry.file_name().to_string_lossy().into_owned();
            if ft.is_dir() {
                if !is_ignored(&cfg.archive.ignore_dirs, &fname) {
                    let sub = if rel.is_empty() { fname.clone() } else { format!("{rel}/{fname}") };
                    stack.push((entry.path(), sub));
                }
                continue;
            }
            if !ft.is_file() {
                continue;
            }
            let Ok(meta) = entry.metadata() else {
                errors += 1;
                continue;
            };
            let size = meta.len() as i64;
            let ext = fname.rsplit('.').next().unwrap_or("").to_ascii_lowercase();
            if !VIDEO_EXT.contains(&ext.as_str()) {
                other_files += 1;
                other_bytes += size;
                continue;
            }
            let (ts, ts_src) = match timeparse::from_name(&comps, &fname) {
                Some(t) => (t, 0),
                None => {
                    let m = meta.modified().ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map(|d| d.as_secs() as i64);
                    (m.unwrap_or(0), 1)
                }
            };
            let path = if rel.is_empty() { fname } else { format!("{rel}/{fname}") };
            rows.push(Row { path, top: top.clone(), size, ts, ts_src });
            files += 1;
            bytes += size as u64;
        }
        if rows.len() >= BATCH {
            flush(&mut conn, camera_id, run_id, &mut rows).map_err(|e| e.to_string())?;
        }
        let (f, b, d, er) = (files, bytes, dirs, errors);
        let dir_name = rel.clone();
        set_progress(job, idx, |c| {
            c.files = f;
            c.bytes = b;
            c.dirs = d;
            c.errors = er;
            c.secs = t0.elapsed().as_secs_f64();
            c.last_dir = dir_name;
        });
    }
    flush(&mut conn, camera_id, run_id, &mut rows).map_err(|e| e.to_string())?;

    let complete = !stopped && errors == 0;
    if complete {
        // Only after a full, error-free walk: files not seen this run are gone from the share.
        conn.execute("UPDATE files SET missing=1 WHERE camera_id=?1 AND seen_run<>?2 AND missing=0", params![camera_id, run_id])
            .map_err(|e| e.to_string())?;
    }
    rebuild_summary(&conn, camera_id).map_err(|e| e.to_string())?;
    let state = if stopped {
        "interrupted"
    } else if errors > 0 {
        "incomplete"
    } else {
        "done"
    };
    conn.execute(
        "UPDATE cameras SET state=?2, other_files=?3, other_bytes=?4, scanned_at=?5, scan_secs=?6, last_error=?7 WHERE id=?1",
        params![camera_id, state, other_files, other_bytes, db::now(), t0.elapsed().as_secs_f64(), if last_error.is_empty() { None } else { Some(last_error.clone()) }],
    )
    .map_err(|e| e.to_string())?;
    let st = state.to_string();
    set_progress(job, idx, |c| {
        c.state = st;
        c.message = last_error;
        c.errors = errors;
    });
    Ok(())
}

/// Recomputes the per-hour rollup and the camera's summary numbers from `files`.
pub fn rebuild_summary(conn: &Connection, camera_id: i64) -> rusqlite::Result<()> {
    conn.execute("DELETE FROM rollup WHERE camera_id=?1", [camera_id])?;
    conn.execute(
        "INSERT INTO rollup(camera_id,day,hour,clips,bytes)
         SELECT camera_id, ts/86400, (ts%86400)/3600, count(*), sum(size) FROM files
         WHERE camera_id=?1 AND missing=0 GROUP BY ts/86400, (ts%86400)/3600",
        [camera_id],
    )?;
    conn.execute(
        "UPDATE cameras SET
           files = (SELECT count(*) FROM files WHERE camera_id=?1 AND missing=0),
           bytes = (SELECT coalesce(sum(size),0) FROM files WHERE camera_id=?1 AND missing=0),
           first_ts = (SELECT min(ts) FROM files WHERE camera_id=?1 AND missing=0 AND ts_src=0),
           last_ts = (SELECT max(ts) FROM files WHERE camera_id=?1 AND missing=0 AND ts_src=0),
           mtime_files = (SELECT count(*) FROM files WHERE camera_id=?1 AND missing=0 AND ts_src=1),
           missing_files = (SELECT count(*) FROM files WHERE camera_id=?1 AND missing=1),
           active_days = (SELECT count(DISTINCT day) FROM rollup WHERE camera_id=?1),
           dense_hours = (SELECT count(*) FROM rollup WHERE camera_id=?1 AND clips>=?2),
           dense_clips = (SELECT coalesce(sum(clips),0) FROM rollup WHERE camera_id=?1 AND clips>=?2),
           dense_bytes = (SELECT coalesce(sum(bytes),0) FROM rollup WHERE camera_id=?1 AND clips>=?2),
           night_bytes = (SELECT coalesce(sum(bytes),0) FROM rollup WHERE camera_id=?1 AND (hour<7 OR hour>=20))
         WHERE id=?1",
        params![camera_id, DENSE_CLIPS],
    )?;
    Ok(())
}

/// Used by the CLI: run synchronously and print progress.
pub fn run_blocking(cfg: &Config, db_path: &Path) -> Result<(), String> {
    let job = Arc::new(Job::default());
    start(job.clone(), cfg.clone(), db_path.to_path_buf(), None)?;
    loop {
        std::thread::sleep(Duration::from_secs(2));
        let st = job.snapshot();
        for c in st.cameras.iter().filter(|c| c.state == "scanning") {
            eprintln!("  {} — {} клипов, {:.1} ГиБ, {} папок", c.name, c.files, c.bytes as f64 / 1073741824.0, c.dirs);
        }
        if !st.running {
            for c in &st.cameras {
                eprintln!("{} {} — {} клипов, {:.1} ГиБ ({:.0} с) {}", c.state, c.name, c.files, c.bytes as f64 / 1073741824.0, c.secs, c.message);
            }
            return if st.error.is_empty() { Ok(()) } else { Err(st.error) };
        }
    }
}
