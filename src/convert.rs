//! Stage `convert` (docs/design.md §4 step 12, stage M6): H.265 for what is left after the cleanup.
//! A port of the old Python converter (`camera_h265_convert.py`) with the same journal format.
//!
//! The rules (docs/design.md §8 and the M6 section) enforced here, not only in the UI:
//! * `convert.mode = "dry"` (default): the clip is copied to a LOCAL folder, re-encoded and verified
//!   there; the share is only read. `live`: the verified file replaces the original.
//! * safe replace (live): the result is verified (ffprobe, frame count, duration, codec, saving,
//!   a full decode, SSIM at several points), uploaded next to the original as `*.h265tmp`, given the
//!   original's modification time; then the ORIGINAL IS MOVED TO THE QUARANTINE (the same manifest
//!   and batches as the cleanup, restorable) and the new file takes its name. Nothing is deleted.
//! * a failed check leaves the original untouched and writes the reason to the journal;
//! * every step of the swap is journaled (`swapping`), so a crash at any moment is repaired by
//!   `recover` at the next start: either the swap is completed or the original is put back;
//! * what has been converted before (this program's journal, the old converter's journal on the
//!   share) is not converted again.

use crate::config::Config;
use crate::stage::{share_alive, wait_for_share, StageJob, Unit};
use crate::{db, indexer, profiles, quarantine, sys};
use rusqlite::{params, Connection, OpenFlags};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub const PRESETS: &[&str] = &["ultrafast", "superfast", "veryfast", "faster", "fast", "medium", "slow", "slower", "veryslow"];
const TMP_SUFFIX: &str = ".h265tmp";
const GIB: f64 = 1073741824.0;
/// Journal states that mean "do not touch this clip again" (the old converter used the same words).
const SKIP_STATES: &str = "'done','kept','hevc','gone','conflict','bad','restored','swapping'";
const BAD_MARKERS: &[&str] = &["contradictionary STSC", "moov atom not found", "error reading header", "Invalid data found when processing input"];
const AUDIO_KEEP_MP4: &[&str] = &["aac", "mp3", "ac3", "eac3"];
const AUDIO_KEEP_MKV: &[&str] = &["aac", "mp3", "ac3", "eac3", "opus", "vorbis", "flac"];

// ---------------------------------------------------------------- quality of an epoch

/// How an epoch is re-encoded (stored in `epochs.convert`, written to `profiles/<camera>.toml`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Quality {
    /// The epoch is in the queue. Off by default: the user decides when the cleanup of it is done.
    pub enabled: bool,
    pub crf: u32,
    pub preset: String,
    /// 0 = keep the resolution.
    pub scale_height: u32,
    /// copy | aac | none
    pub audio: String,
    pub min_saving_pct: f64,
    pub min_age_hours: u64,
    pub min_ssim: f64,
}

impl Quality {
    pub fn defaults(cfg: &Config) -> Quality {
        let c = &cfg.convert;
        Quality { enabled: false, crf: c.crf, preset: c.preset.clone(), scale_height: c.scale_height, audio: c.audio.clone(), min_saving_pct: c.min_saving_pct, min_age_hours: c.min_age_hours, min_ssim: c.min_ssim }
    }

    /// Defaults with whatever the epoch's JSON overrides.
    pub fn resolve(cfg: &Config, json: &str) -> Quality {
        let mut q = Quality::defaults(cfg);
        let v: Value = serde_json::from_str(json).unwrap_or(Value::Null);
        if let Some(b) = v.get("enabled").and_then(Value::as_bool) {
            q.enabled = b;
        }
        if let Some(n) = v.get("crf").and_then(Value::as_u64) {
            q.crf = n as u32;
        }
        if let Some(s) = v.get("preset").and_then(Value::as_str) {
            q.preset = s.to_string();
        }
        if let Some(n) = v.get("scale_height").and_then(Value::as_u64) {
            q.scale_height = n as u32;
        }
        if let Some(s) = v.get("audio").and_then(Value::as_str) {
            q.audio = s.to_string();
        }
        if let Some(n) = v.get("min_saving_pct").and_then(Value::as_f64) {
            q.min_saving_pct = n;
        }
        if let Some(n) = v.get("min_age_hours").and_then(Value::as_u64) {
            q.min_age_hours = n;
        }
        if let Some(n) = v.get("min_ssim").and_then(Value::as_f64) {
            q.min_ssim = n;
        }
        q
    }

    pub fn validate(&self) -> Result<(), String> {
        if !(16..=45).contains(&self.crf) {
            return Err("CRF должен быть от 16 до 45 (больше — сильнее сжатие)".into());
        }
        if !PRESETS.contains(&self.preset.as_str()) {
            return Err(format!("Пресет «{}» неизвестен: {}", self.preset, PRESETS.join(", ")));
        }
        if self.scale_height != 0 && !(144..=2160).contains(&self.scale_height) {
            return Err("Высота кадра: 0 (как есть) или от 144 до 2160".into());
        }
        if !matches!(self.audio.as_str(), "copy" | "aac" | "none") {
            return Err("Звук: copy, aac или none".into());
        }
        if !(0.0..=90.0).contains(&self.min_saving_pct) {
            return Err("Минимальная экономия: от 0 до 90 %".into());
        }
        if self.min_age_hours > 24 * 365 {
            return Err("Минимальный возраст клипа слишком велик".into());
        }
        if !(0.0..=0.99).contains(&self.min_ssim) {
            return Err("Порог SSIM: от 0 до 0,99".into());
        }
        Ok(())
    }

    /// What decides the OUTPUT (not the checks around it): a trial is valid while this is the same.
    pub fn hash(&self) -> String {
        db::fnv_hex(&[format!("{}|{}|{}|{}", self.crf, self.preset, self.scale_height, self.audio).as_bytes()])
    }

    pub fn label(&self) -> String {
        format!("x265 CRF {} {}{}{}", self.crf, self.preset, if self.scale_height > 0 { format!(" · {}p", self.scale_height) } else { String::new() }, if self.audio == "copy" { String::new() } else { format!(" · звук {}", self.audio) })
    }

    pub fn to_json(&self) -> String {
        serde_json::to_string(self).unwrap_or_else(|_| "{}".into())
    }
}

// ---------------------------------------------------------------- epochs of the queue

#[derive(Clone, Debug)]
pub struct EpochRange {
    pub id: i64,
    pub camera_id: i64,
    pub camera: String,
    pub name: String,
    pub role: String,
    pub start: i64,
    pub end: i64,
    pub q: Quality,
    /// The epoch carries its own quality (not just the defaults).
    pub custom: bool,
}

impl EpochRange {
    pub fn label(&self) -> String {
        let n = if self.name.is_empty() { format!("эпоха {}", crate::timeparse::day_iso(self.start)) } else { self.name.clone() };
        format!("{} · {}", self.camera, n)
    }
    pub fn ts_range(&self) -> (i64, i64) {
        (self.start * 86400, (self.end + 1) * 86400)
    }
}

/// Every epoch of every camera that has epochs (the role is not needed: the converter works on what is left).
pub fn epoch_ranges(conn: &Connection, cfg: &Config, only: Option<&[i64]>) -> rusqlite::Result<Vec<EpochRange>> {
    let cams: Vec<(i64, String)> = conn.prepare("SELECT DISTINCT c.id, c.name FROM cameras c JOIN epochs e ON e.camera_id=c.id ORDER BY c.name")?.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<Result<_, _>>()?;
    let mut out = Vec::new();
    for (cid, cname) in cams {
        let Some((first, last)) = profiles::span(conn, cid)? else { continue };
        let rows = profiles::load_epochs(conn, cid)?;
        for (i, e) in rows.iter().enumerate() {
            if only.is_some_and(|ids| !ids.contains(&e.id)) {
                continue;
            }
            let start = if i == 0 { first.min(e.start_day) } else { e.start_day };
            let end = rows.get(i + 1).map(|n| n.start_day - 1).unwrap_or(last);
            out.push(EpochRange { id: e.id, camera_id: cid, camera: cname.clone(), name: e.name.clone(), role: e.role.clone(), start, end, q: Quality::resolve(cfg, &e.convert), custom: e.convert != "{}" });
        }
    }
    Ok(out)
}

// ---------------------------------------------------------------- the queue

#[derive(Clone, Debug)]
pub struct QClip {
    pub path: String,
    pub size: i64,
    pub ts: i64,
}

/// Clips of the epoch the converter may take: on the share (not in quarantine), big enough, not junk
/// proposed for deletion (an open block is not decided yet), not done before (this journal or the old one).
fn queue_where(skip_dry: bool) -> String {
    format!(
        "FROM files f WHERE f.camera_id=?1 AND f.missing=0 AND f.ts>=?2 AND f.ts<?3 AND f.size>=?4
         AND NOT EXISTS (SELECT 1 FROM block_clips bc JOIN blocks b ON b.id=bc.block_id WHERE bc.camera_id=f.camera_id AND bc.path=f.path AND bc.keep=0 AND b.status IN ('new','later'))
         AND NOT EXISTS (SELECT 1 FROM convert_files c WHERE c.camera_id=f.camera_id AND c.path=f.path AND (
               (c.state IN ({SKIP_STATES}) AND (c.size=f.size OR (c.state='done' AND c.new_size=f.size)))
            OR (c.state='error' AND c.attempts>=3 AND c.size=f.size)
            {}))",
        if skip_dry { "OR (c.state='dry' AND c.size=f.size)" } else { "" }
    )
}

pub fn queue(conn: &Connection, cfg: &Config, e: &EpochRange, skip_dry: bool, from_day: Option<i64>) -> rusqlite::Result<Vec<QClip>> {
    let (t0, t1) = e.ts_range();
    let t0 = from_day.map_or(t0, |d| t0.max(d * 86400));
    let mut st = conn.prepare(&format!("SELECT f.path, f.size, f.ts {} ORDER BY f.ts", queue_where(skip_dry)))?;
    let v = st.query_map(params![e.camera_id, t0, t1, cfg.convert.min_size_kib as i64 * 1024], |r| Ok(QClip { path: r.get(0)?, size: r.get(1)?, ts: r.get(2)? }))?.collect::<Result<_, _>>();
    v
}

/// (clips, bytes) waiting in the queue.
pub fn queue_stats(conn: &Connection, cfg: &Config, e: &EpochRange, from_day: Option<i64>) -> rusqlite::Result<(i64, i64)> {
    let (t0, t1) = e.ts_range();
    let t0 = from_day.map_or(t0, |d| t0.max(d * 86400));
    conn.query_row(&format!("SELECT count(*), coalesce(sum(f.size),0) {}", queue_where(false)), params![e.camera_id, t0, t1, cfg.convert.min_size_kib as i64 * 1024], |r| Ok((r.get(0)?, r.get(1)?)))
}

/// (clips, bytes) held back because the cleanup of them is not decided yet.
pub fn junk_pending(conn: &Connection, e: &EpochRange) -> rusqlite::Result<(i64, i64)> {
    let (t0, t1) = e.ts_range();
    conn.query_row(
        "SELECT count(*), coalesce(sum(f.size),0) FROM files f WHERE f.camera_id=?1 AND f.missing=0 AND f.ts>=?2 AND f.ts<?3
         AND EXISTS (SELECT 1 FROM block_clips bc JOIN blocks b ON b.id=bc.block_id WHERE bc.camera_id=f.camera_id AND bc.path=f.path AND bc.keep=0 AND b.status IN ('new','later'))",
        params![e.camera_id, t0, t1],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )
}

/// `n` clips spread evenly over the list (the list is ordered by time).
fn evenly<T: Clone>(v: &[T], n: usize) -> Vec<T> {
    if n == 0 || v.len() <= n {
        return v.to_vec();
    }
    (0..n).map(|i| v[i * v.len() / n].clone()).collect()
}

// ---------------------------------------------------------------- the journal

pub struct Put<'a> {
    pub size: i64,
    pub mtime: i64,
    pub state: &'a str,
    pub new_path: Option<&'a str>,
    pub new_size: Option<i64>,
    pub saving: Option<f64>,
    pub err: Option<&'a str>,
    pub batch: Option<i64>,
    pub ssim: Option<f64>,
    pub secs: Option<f64>,
}

impl<'a> Put<'a> {
    pub fn new(size: i64, mtime: i64, state: &'a str) -> Put<'a> {
        Put { size, mtime, state, new_path: None, new_size: None, saving: None, err: None, batch: None, ssim: None, secs: None }
    }
}

pub fn journal_put(conn: &Connection, camera_id: i64, path: &str, p: &Put) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT INTO convert_files(camera_id,path,size,mtime,state,new_path,new_size,saving,attempts,err,batch_id,ssim,secs,src,at)
         VALUES(?1,?2,?3,?4,?5,?6,?7,?8,CASE WHEN ?5='error' THEN 1 ELSE 0 END,?9,?10,?11,?12,'camclean',?13)
         ON CONFLICT(camera_id,path) DO UPDATE SET size=excluded.size, mtime=excluded.mtime, state=excluded.state, new_path=excluded.new_path, new_size=excluded.new_size,
           saving=excluded.saving, attempts=CASE WHEN excluded.state='error' THEN convert_files.attempts+1 ELSE convert_files.attempts END, err=excluded.err,
           batch_id=excluded.batch_id, ssim=excluded.ssim, secs=excluded.secs, src='camclean', at=excluded.at",
        params![camera_id, path, p.size, p.mtime, p.state, p.new_path, p.new_size, p.saving, p.err, p.batch, p.ssim, p.secs, db::now()],
    )?;
    Ok(())
}

/// Reads the old converter's journal(s) (`<share>/_h265-journal/convert.sqlite`, and the local file from
/// the settings) into `convert_files`, so that what was converted before counts as done. Never overwrites
/// a row of this program. Returns what was found.
pub fn import_legacy(conn: &Connection, cfg: &Config, force: bool) -> Result<Value, String> {
    let e2s = |x: rusqlite::Error| x.to_string();
    let mut sources: Vec<(String, PathBuf, bool)> = Vec::new(); // label, file, copy first
    if !cfg.archive.root.trim().is_empty() {
        let p = Path::new(&cfg.archive.root).join(&cfg.convert.journal_dir).join("convert.sqlite");
        if p.is_file() {
            sources.push(("share".into(), p, true));
        }
    }
    if !cfg.convert.legacy_journal.trim().is_empty() {
        let p = PathBuf::from(cfg.convert.legacy_journal.trim());
        if p.is_file() {
            sources.push(("local".into(), p, false));
        }
    }
    let cams: HashMap<String, i64> = conn.prepare("SELECT name,id FROM cameras").and_then(|mut s| s.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))?.collect::<Result<_, _>>()).map_err(e2s)?;
    let mut report = json!({ "sources": [], "imported": 0, "skipped_unknown_camera": 0 });
    let (mut imported, mut unknown) = (0i64, 0i64);
    for (label, file, copy) in sources {
        let meta = std::fs::metadata(&file).map_err(|e| format!("{}: {e}", file.display()))?;
        let sig = format!("{}:{}", meta.len(), meta.modified().ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map(|d| d.as_secs()).unwrap_or(0));
        let key = format!("convert_legacy:{label}");
        if !force && db::kv_get(conn, &key).as_deref() == Some(sig.as_str()) {
            report["sources"].as_array_mut().unwrap().push(json!({ "label": label, "file": file.display().to_string(), "state": "уже импортирован" }));
            continue;
        }
        let local = if copy {
            let dir = PathBuf::from(&cfg.convert.tmp);
            std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
            let dst = dir.join(format!("legacy-{label}.sqlite"));
            std::fs::copy(&file, &dst).map_err(|e| format!("копия журнала с шары: {e}"))?;
            dst
        } else {
            file.clone()
        };
        let old = Connection::open_with_flags(&local, OpenFlags::SQLITE_OPEN_READ_ONLY).map_err(|e| format!("{}: {e}", local.display()))?;
        let rows: Vec<(String, String, i64, i64, String, Option<String>, Option<i64>, Option<f64>, i64, Option<String>)> = old
            .prepare("SELECT cam,path,size,mtime,state,new_path,new_size,saving,coalesce(attempts,0),err FROM files")
            .and_then(|mut s| {
                s.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get::<_, Option<i64>>(3)?.unwrap_or(0), r.get(4)?, r.get(5)?, r.get(6)?, r.get(7)?, r.get(8)?, r.get(9)?)))?.collect::<Result<_, _>>()
            })
            .map_err(|e| format!("журнал старого конвертера не читается: {e}"))?;
        let mut by_state: HashMap<String, i64> = HashMap::new();
        let tx = conn.unchecked_transaction().map_err(e2s)?;
        for (cam, path, size, mtime, state, new_path, new_size, saving, attempts, err) in rows {
            let Some(&cid) = cams.get(&cam) else {
                unknown += 1;
                continue;
            };
            let n = tx
                .execute(
                    "INSERT OR IGNORE INTO convert_files(camera_id,path,size,mtime,state,new_path,new_size,saving,attempts,err,src,at) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,'legacy',?11)",
                    params![cid, path, size, mtime, state, new_path, new_size, saving, attempts, err, db::now()],
                )
                .map_err(e2s)?;
            if n > 0 {
                imported += 1;
                *by_state.entry(state).or_default() += 1;
            }
        }
        tx.commit().map_err(e2s)?;
        db::kv_set(conn, &key, &sig).map_err(e2s)?;
        report["sources"].as_array_mut().unwrap().push(json!({ "label": label, "file": file.display().to_string(), "state": "импортирован", "by_state": by_state }));
    }
    report["imported"] = json!(imported);
    report["skipped_unknown_camera"] = json!(unknown);
    Ok(report)
}

/// Writes the journal copy to the share in the OLD format (so the old converter would continue from it).
/// Live mode only. The old file is kept once as `convert.legacy.sqlite`.
pub fn export_journal(conn: &Connection, cfg: &Config) -> Result<i64, String> {
    let e2s = |x: rusqlite::Error| x.to_string();
    let dir = Path::new(&cfg.archive.root).join(&cfg.convert.journal_dir);
    let tmp_dir = PathBuf::from(&cfg.convert.tmp);
    std::fs::create_dir_all(&tmp_dir).map_err(|e| e.to_string())?;
    let local = tmp_dir.join("journal-export.sqlite");
    let _ = std::fs::remove_file(&local);
    let out = Connection::open(&local).map_err(e2s)?;
    out.execute_batch("create table files(cam text, path text, size int, mtime int, state text, new_path text, new_size int, saving real, attempts int default 0, err text, ts real, primary key(cam, path))").map_err(e2s)?;
    let mut n = 0i64;
    {
        let tx = out.unchecked_transaction().map_err(e2s)?;
        let mut st = conn
            .prepare("SELECT c.name,f.path,f.size,f.mtime,f.state,f.new_path,f.new_size,f.saving,f.attempts,f.err,f.at FROM convert_files f JOIN cameras c ON c.id=f.camera_id WHERE f.state IN ('done','kept','hevc','gone','conflict','bad','error')")
            .map_err(e2s)?;
        let rows = st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, i64>(2)?, r.get::<_, i64>(3)?, r.get::<_, String>(4)?, r.get::<_, Option<String>>(5)?, r.get::<_, Option<i64>>(6)?, r.get::<_, Option<f64>>(7)?, r.get::<_, i64>(8)?, r.get::<_, Option<String>>(9)?, r.get::<_, i64>(10)?))).map_err(e2s)?;
        for row in rows {
            let r = row.map_err(e2s)?;
            tx.execute("INSERT OR REPLACE INTO files VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11)", params![r.0, r.1, r.2, r.3, r.4, r.5, r.6, r.7, r.8, r.9, r.10 as f64]).map_err(e2s)?;
            n += 1;
        }
        tx.commit().map_err(e2s)?;
    }
    drop(out);
    std::fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let (target, backup) = (dir.join("convert.sqlite"), dir.join("convert.legacy.sqlite"));
    if target.exists() && !backup.exists() {
        std::fs::copy(&target, &backup).map_err(|e| format!("копия старого журнала: {e}"))?;
    }
    let tmp = dir.join(format!("convert.sqlite{TMP_SUFFIX}"));
    std::fs::copy(&local, &tmp).map_err(|e| format!("{}: {e}", tmp.display()))?;
    std::fs::rename(&tmp, &target).map_err(|e| format!("{}: {e}", target.display()))?;
    let _ = std::fs::remove_file(&local);
    Ok(n)
}

// ---------------------------------------------------------------- running ffmpeg / ffprobe

struct Exec {
    code: Option<i32>,
    stdout: String,
    stderr: String,
}

#[derive(Debug, Clone)]
pub enum Fail {
    /// The original cannot be read (broken container): left as it is, not retried.
    Bad(String),
    /// The result did not pass a check.
    Verify(String),
    /// Reading or writing failed (maybe the share).
    Io(String),
    Cancelled,
}

impl Fail {
    fn text(&self) -> String {
        match self {
            Fail::Bad(s) | Fail::Verify(s) | Fail::Io(s) => s.clone(),
            Fail::Cancelled => "остановлено".into(),
        }
    }
}

/// Runs a program with a time limit, killing it when `cancel` says so. Output is read on the side (no pipe stalls).
fn exec(program: &str, args: &[String], limit: Duration, cancel: &dyn Fn() -> bool) -> Result<Exec, Fail> {
    let mut cmd = Command::new(program);
    cmd.args(args).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);
    }
    let mut child = cmd.spawn().map_err(|e| Fail::Io(format!("{program} не запускается: {e}")))?;
    let mut out = child.stdout.take().unwrap();
    let mut err = child.stderr.take().unwrap();
    let t_out = std::thread::spawn(move || {
        let mut b = Vec::new();
        let _ = out.read_to_end(&mut b);
        b
    });
    let t_err = std::thread::spawn(move || {
        let mut b = Vec::new();
        let _ = err.read_to_end(&mut b);
        b
    });
    let t0 = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(s)) => break Some(s),
            Ok(None) => {
                if cancel() {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(Fail::Cancelled);
                }
                if t0.elapsed() > limit {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(Fail::Io(format!("{program}: не уложился во {} с", limit.as_secs())));
                }
                std::thread::sleep(Duration::from_millis(40));
            }
            Err(e) => return Err(Fail::Io(e.to_string())),
        }
    };
    let stdout = String::from_utf8_lossy(&t_out.join().unwrap_or_default()).into_owned();
    let stderr = String::from_utf8_lossy(&t_err.join().unwrap_or_default()).into_owned();
    Ok(Exec { code: status.and_then(|s| s.code()), stdout, stderr })
}

/// The last meaningful lines of an ffmpeg complaint, without the noise of file names.
fn short_err(e: &str) -> String {
    let mut lines: Vec<String> = Vec::new();
    for ln in e.lines() {
        let ln = ln.trim();
        let ln = match (ln.starts_with('['), ln.find("] ")) {
            (true, Some(i)) => ln[i + 2..].trim(),
            _ => ln,
        };
        if !ln.is_empty() && !ln.starts_with("\\\\") && !lines.iter().any(|l| l == ln) {
            lines.push(ln.to_string());
        }
    }
    let n = lines.len();
    lines.split_off(n.saturating_sub(3)).join("; ").chars().take(220).collect()
}

pub fn ffprobe_cmd(cfg: &Config) -> String {
    if !cfg.tools.ffprobe.trim().is_empty() {
        return cfg.tools.ffprobe.trim().to_string();
    }
    let ff = Path::new(&cfg.tools.ffmpeg);
    if let Some(dir) = ff.parent().filter(|d| !d.as_os_str().is_empty()) {
        for name in ["ffprobe.exe", "ffprobe"] {
            let p = dir.join(name);
            if p.is_file() {
                return p.display().to_string();
            }
        }
    }
    "ffprobe".into()
}

/// `Ok(version line)` when ffprobe starts.
pub fn check_ffprobe(cfg: &Config) -> Result<String, String> {
    let ex = exec(&ffprobe_cmd(cfg), &["-version".to_string()], Duration::from_secs(20), &|| false).map_err(|e| format!("ffprobe не запускается ({}): {}", ffprobe_cmd(cfg), e.text()))?;
    Ok(ex.stdout.lines().next().unwrap_or("ffprobe").to_string())
}

#[derive(Clone, Debug, Default)]
pub struct Probe {
    pub vcodec: String,
    pub w: i64,
    pub h: i64,
    pub vidx: i64,
    pub nvideo: usize,
    /// Container duration, and the duration of the chosen video track.
    pub dur: f64,
    pub vdur: Option<f64>,
    pub acodec: Option<String>,
    pub aidx: Option<i64>,
    pub bytes: i64,
}

/// The main video track is the one with the biggest picture (Yi files carry two 640x360 preview copies).
pub fn probe(cfg: &Config, path: &Path, cancel: &dyn Fn() -> bool) -> Result<Probe, Fail> {
    let args: Vec<String> = ["-v", "error", "-print_format", "json", "-show_streams", "-show_format", &path.display().to_string()].iter().map(|s| s.to_string()).collect();
    let ex = exec(&ffprobe_cmd(cfg), &args, Duration::from_secs(120), cancel)?;
    if ex.code != Some(0) {
        let m = short_err(&ex.stderr);
        return Err(if BAD_MARKERS.iter().any(|b| ex.stderr.contains(b)) { Fail::Bad(format!("повреждённый контейнер: {m}")) } else { Fail::Io(format!("ffprobe: {m}")) });
    }
    let j: Value = serde_json::from_str(&ex.stdout).map_err(|e| Fail::Io(format!("ffprobe: {e}")))?;
    let streams = j["streams"].as_array().cloned().unwrap_or_default();
    let vs: Vec<&Value> = streams.iter().filter(|s| s["codec_type"] == "video" && s["disposition"]["attached_pic"].as_i64().unwrap_or(0) == 0).collect();
    let a = streams.iter().find(|s| s["codec_type"] == "audio");
    let Some(v) = vs.iter().max_by_key(|s| s["width"].as_i64().unwrap_or(0) * s["height"].as_i64().unwrap_or(0)) else {
        return Err(Fail::Bad("нет видеопотока".into()));
    };
    let num = |x: &Value| x.as_str().and_then(|s| s.parse::<f64>().ok()).or_else(|| x.as_f64());
    let vdur = num(&v["duration"]).filter(|d| *d > 0.0);
    Ok(Probe {
        vcodec: v["codec_name"].as_str().unwrap_or("").to_string(),
        w: v["width"].as_i64().unwrap_or(0),
        h: v["height"].as_i64().unwrap_or(0),
        vidx: v["index"].as_i64().unwrap_or(0),
        nvideo: vs.len(),
        dur: num(&j["format"]["duration"]).or(vdur).unwrap_or(0.0),
        vdur,
        acodec: a.and_then(|a| a["codec_name"].as_str()).map(String::from),
        aidx: a.and_then(|a| a["index"].as_i64()),
        bytes: j["format"]["size"].as_str().and_then(|s| s.parse().ok()).unwrap_or(0),
    })
}

/// Number of packets of one stream (= frames for video), read from the container without decoding.
fn count_packets(cfg: &Config, path: &Path, vidx: i64, cancel: &dyn Fn() -> bool) -> Result<i64, Fail> {
    let args: Vec<String> = ["-v", "error", "-count_packets", "-select_streams", &vidx.to_string(), "-show_entries", "stream=nb_read_packets", "-of", "default=nw=1:nk=1", &path.display().to_string()].iter().map(|s| s.to_string()).collect();
    let ex = exec(&ffprobe_cmd(cfg), &args, Duration::from_secs(300), cancel)?;
    ex.stdout.trim().lines().next().and_then(|l| l.trim().parse::<i64>().ok()).ok_or_else(|| Fail::Verify(format!("не удалось сосчитать кадры: {}", short_err(&ex.stderr))))
}

pub fn dest_ext(ext: &str) -> &'static str {
    if ext == "mp4" {
        "mp4"
    } else {
        "mkv"
    }
}

fn encode_args(src: &Path, out: &Path, q: &Quality, p: &Probe, oext: &str, threads: usize) -> Vec<String> {
    let mut vf: Vec<String> = Vec::new();
    if q.scale_height > 0 && p.h > q.scale_height as i64 {
        vf.push(format!("scale=-2:{}:flags=lanczos", q.scale_height));
    }
    vf.push("format=yuv420p".into());
    let mut a: Vec<String> = ["-nostdin", "-y", "-hide_banner", "-loglevel", "error", "-i"].iter().map(|s| s.to_string()).collect();
    a.push(src.display().to_string());
    a.extend(["-map".to_string(), format!("0:{}", p.vidx)]);
    let keep: &[&str] = if oext == "mp4" { AUDIO_KEEP_MP4 } else { AUDIO_KEEP_MKV };
    let audio_mode = match (q.audio.as_str(), p.acodec.as_deref(), p.aidx) {
        (_, None, _) | (_, _, None) | ("none", _, _) => None,
        ("aac", _, Some(i)) => Some((i, false)),
        (_, Some(c), Some(i)) => Some((i, keep.contains(&c))),
    };
    if let Some((i, _)) = audio_mode {
        a.extend(["-map".to_string(), format!("0:{i}")]);
    }
    a.extend(["-fps_mode", "passthrough", "-vf"].iter().map(|s| s.to_string()));
    a.push(vf.join(","));
    a.extend(["-c:v", "libx265", "-crf"].iter().map(|s| s.to_string()));
    a.push(q.crf.to_string());
    a.extend(["-preset".to_string(), q.preset.clone(), "-x265-params".to_string(), format!("log-level=error:pools={threads}")]);
    if oext == "mp4" {
        a.extend(["-tag:v", "hvc1"].iter().map(|s| s.to_string()));
    }
    match audio_mode {
        None => {}
        Some((_, true)) => a.extend(["-c:a", "copy"].iter().map(|s| s.to_string())),
        Some((_, false)) => a.extend(["-c:a", "aac", "-b:a", "64k"].iter().map(|s| s.to_string())),
    }
    if oext == "mp4" {
        a.extend(["-movflags", "+faststart"].iter().map(|s| s.to_string()));
    }
    a.push(out.display().to_string());
    a
}

// ---------------------------------------------------------------- verification

pub struct Verified {
    pub out: Probe,
    pub new_size: i64,
    pub ssim: f64,
}

/// SSIM of one frame of the result against the same moment of the original (scaled to the result's size).
fn ssim_at(cfg: &Config, src: &Path, out: &Path, sp: &Probe, op: &Probe, t: f64, cancel: &dyn Fn() -> bool) -> Result<f64, Fail> {
    // setpts: after a seek the two inputs may start at slightly different times (cameras with a coarse clock); without it the frames never meet
    let f = format!("[0:{}]setpts=PTS-STARTPTS,scale={}:{}:flags=bicubic,format=yuv420p[a];[1:{}]setpts=PTS-STARTPTS,format=yuv420p[b];[a][b]ssim", sp.vidx, op.w, op.h, op.vidx);
    let args: Vec<String> = ["-nostdin", "-hide_banner", "-v", "info", "-ss", &format!("{t:.2}"), "-i", &src.display().to_string(), "-ss", &format!("{t:.2}"), "-i", &out.display().to_string(), "-frames:v", "1", "-filter_complex", &f, "-f", "null", "-"]
        .iter()
        .map(|s| s.to_string())
        .collect();
    let ex = exec(&cfg.tools.ffmpeg, &args, Duration::from_secs(180), cancel)?;
    let line = ex.stderr.lines().rev().find(|l| l.contains("SSIM") && l.contains("All:"));
    line.and_then(|l| l.split("All:").nth(1)).and_then(|s| s.split_whitespace().next()).and_then(|s| s.parse::<f64>().ok()).ok_or_else(|| Fail::Verify(format!("SSIM не получен: {}", short_err(&ex.stderr))))
}

/// All checks of a result. `src` is the local copy of the original.
pub fn verify(cfg: &Config, src: &Path, out: &Path, sp: &Probe, q: &Quality, cancel: &dyn Fn() -> bool) -> Result<Verified, Fail> {
    let op = match probe(cfg, out, cancel) {
        Ok(p) => p,
        Err(Fail::Bad(m)) | Err(Fail::Io(m)) => return Err(Fail::Verify(format!("результат не читается: {m}"))),
        Err(e) => return Err(e),
    };
    if op.vcodec != "hevc" {
        return Err(Fail::Verify(format!("кодек результата {}", op.vcodec)));
    }
    let new_size = std::fs::metadata(out).map(|m| m.len() as i64).unwrap_or(0);
    if new_size <= 0 {
        return Err(Fail::Verify("пустой результат".into()));
    }
    let (fin, fout) = (count_packets(cfg, src, sp.vidx, cancel)?, count_packets(cfg, out, op.vidx, cancel)?);
    if (fin - fout).abs() > ((fin as f64) * 0.01).max(2.0) as i64 {
        return Err(Fail::Verify(format!("кадров {fout} против {fin}")));
    }
    let (rd, gd) = (sp.vdur.unwrap_or(sp.dur), op.vdur.unwrap_or(op.dur));
    if rd > 0.0 && (gd - rd).abs() > (rd * 0.01).max(1.0) {
        return Err(Fail::Verify(format!("длительность {gd:.1} с против {rd:.1} с")));
    }
    // the whole result must decode without a single complaint
    let ex = exec(&cfg.tools.ffmpeg, &["-nostdin", "-v", "error", "-i", &out.display().to_string(), "-f", "null", "-"].iter().map(|s| s.to_string()).collect::<Vec<_>>(), Duration::from_secs(900), cancel)?;
    // The null muxer grumbles about equal timestamps of cameras with a coarse clock (the original does the same):
    // that is not a decoding error.
    let complaints: Vec<&str> = ex.stderr.lines().map(str::trim).filter(|l| !l.is_empty() && !(l.starts_with("[null @") && l.contains("non monotonically increasing dts"))).collect();
    if ex.code != Some(0) || !complaints.is_empty() {
        return Err(Fail::Verify(format!("декод результата с ошибками: {}", short_err(&complaints.join("\n")))));
    }
    // sample frames: the picture must still be the same picture (catches green frames, shifts, wrong tracks)
    let dur = rd.max(gd);
    let points: Vec<f64> = if dur < 2.0 { vec![0.0] } else { [0.15, 0.5, 0.85].iter().map(|f| (dur * f).min(dur - 0.5)).collect() };
    let mut worst = 1.0f64;
    for t in points {
        worst = worst.min(ssim_at(cfg, src, out, sp, &op, t, cancel)?);
    }
    if worst < q.min_ssim {
        return Err(Fail::Verify(format!("кадры не совпали: SSIM {worst:.3} < порога {:.2}", q.min_ssim)));
    }
    Ok(Verified { out: op, new_size, ssim: worst })
}

fn grab_frame(cfg: &Config, file: &Path, vidx: i64, t: f64, dst: &Path, width: u32) -> Result<(), Fail> {
    let args: Vec<String> = ["-nostdin", "-v", "error", "-ss", &format!("{t:.2}"), "-i", &file.display().to_string(), "-map", &format!("0:{vidx}"), "-frames:v", "1", "-vf", &format!("scale={width}:-2"), "-q:v", "4", "-y", &dst.display().to_string()]
        .iter()
        .map(|s| s.to_string())
        .collect();
    let ex = exec(&cfg.tools.ffmpeg, &args, Duration::from_secs(60), &|| false)?;
    if ex.code == Some(0) && dst.exists() {
        Ok(())
    } else {
        Err(Fail::Io(short_err(&ex.stderr)))
    }
}

// ---------------------------------------------------------------- one clip

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Mode {
    /// Local only, results go to `convert_trials` (before/after pictures); nothing is journaled.
    Trial,
    /// Local only; the share is read. Facts (`hevc`, `bad`, `kept`, `dry`) are journaled.
    Dry,
    Live,
}

pub struct Cx<'a> {
    pub cfg: &'a Config,
    pub conn: &'a Connection,
    pub job: &'a StageJob,
    pub root: &'a Path,
    pub e: &'a EpochRange,
    pub mode: Mode,
    /// Local scratch folder of this worker.
    pub slot: &'a Path,
    pub threads: usize,
    /// Live: the open quarantine batch of the camera.
    pub batch: Option<i64>,
}

#[derive(Clone, Debug, Default)]
pub struct ClipOut {
    /// done | dry | ok (trial) | kept | hevc | bad | gone | changed | conflict | error | young | aborted
    pub state: &'static str,
    pub size: i64,
    pub new_size: i64,
    pub saving: f64,
    pub secs: f64,
    pub ssim: Option<f64>,
    pub err: String,
    pub new_path: Option<String>,
    pub mtime: i64,
    pub probe: Option<Probe>,
    pub out_probe: Option<Probe>,
    pub dur: f64,
    /// The failure may be the share's, not the clip's (retry after the share is back).
    pub io: bool,
    /// An error in the middle of the swap: `recover` must look at it.
    pub recover: bool,
    pub img: Option<String>,
}

impl ClipOut {
    fn new(state: &'static str, size: i64) -> ClipOut {
        ClipOut { state, size, ..Default::default() }
    }
    fn err(state: &'static str, size: i64, msg: impl Into<String>) -> ClipOut {
        ClipOut { state, size, err: msg.into(), ..Default::default() }
    }
}

/// Test hook: the "crash" point to stop at (thread-local, so tests run in parallel).
#[cfg(test)]
thread_local! {
    pub static CRASH: std::cell::RefCell<Option<&'static str>> = const { std::cell::RefCell::new(None) };
}
#[cfg(test)]
fn crash_at(point: &str) -> bool {
    CRASH.with(|c| c.borrow().is_some_and(|p| p == point))
}
#[cfg(not(test))]
fn crash_at(_point: &str) -> bool {
    false
}

fn secs_of(t: std::io::Result<SystemTime>) -> i64 {
    t.ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map(|d| d.as_secs() as i64).unwrap_or(0)
}

/// `a/b/clip.avi` + `mkv` -> `a/b/clip.mkv`.
fn with_ext(rel: &str, ext: &str) -> String {
    match rel.rsplit_once('.') {
        Some((stem, e)) if !e.contains('/') => format!("{stem}.{ext}"),
        _ => format!("{rel}.{ext}"),
    }
}

fn set_mtime(path: &Path, secs: i64) -> std::io::Result<()> {
    let t = UNIX_EPOCH + Duration::from_secs(secs.max(0) as u64);
    let f = std::fs::OpenOptions::new().write(true).open(path)?;
    f.set_modified(t)
}

fn clean_dir(dir: &Path) {
    let _ = std::fs::remove_dir_all(dir);
    let _ = std::fs::create_dir_all(dir);
}

/// Processes one clip according to `cx.mode`. Never panics, never leaves a half-done swap without a journal row.
pub fn process_clip(cx: &Cx, clip: &QClip) -> ClipOut {
    let (cfg, q) = (cx.cfg, &cx.e.q);
    let cancel = || cx.job.cancelled();
    let rel = clip.path.as_str();
    let Some(rel_path) = quarantine::safe_rel(rel) else { return ClipOut::err("error", clip.size, "небезопасный путь") };
    let src = cx.root.join(&cx.e.camera).join(&rel_path);
    let t_all = Instant::now();

    let meta = match std::fs::metadata(&src) {
        Ok(m) if m.is_file() => m,
        Ok(_) => return ClipOut::err("error", clip.size, "это не файл"),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            let mut o = ClipOut::new("gone", clip.size);
            o.io = true; // the share may be gone, not the file
            return o;
        }
        Err(e) => {
            let mut o = ClipOut::err("error", clip.size, e.to_string());
            o.io = true;
            return o;
        }
    };
    if meta.len() as i64 != clip.size {
        return ClipOut::err("changed", clip.size, "размер изменился после индекса");
    }
    let mtime = secs_of(meta.modified());
    if cx.mode != Mode::Trial && q.min_age_hours > 0 && (db::now() - mtime) < q.min_age_hours as i64 * 3600 {
        return ClipOut::new("young", clip.size);
    }
    let mut out = ClipOut::new("error", clip.size);
    out.mtime = mtime;

    let sp = match probe(cfg, &src, &cancel) {
        Ok(p) => p,
        Err(Fail::Bad(m)) => return ClipOut { state: "bad", err: m, mtime, ..out },
        Err(Fail::Cancelled) => return ClipOut { state: "aborted", mtime, ..out },
        Err(e) => return ClipOut { err: e.text(), io: true, mtime, ..out },
    };
    out.dur = sp.vdur.unwrap_or(sp.dur);
    if sp.vcodec == "hevc" {
        return ClipOut { state: "hevc", probe: Some(sp), mtime, ..out };
    }

    // ---- local copy and encode
    let ext = rel.rsplit_once('.').map(|x| x.1.to_ascii_lowercase()).unwrap_or_default();
    let oext = dest_ext(&ext);
    clean_dir(cx.slot);
    let (lsrc, lout) = (cx.slot.join(format!("src.{ext}")), cx.slot.join(format!("out.{oext}")));
    let cleanup = || {
        let _ = std::fs::remove_dir_all(cx.slot);
    };
    if let Err(e) = std::fs::copy(&src, &lsrc) {
        cleanup();
        return ClipOut { err: format!("копирование с шары: {e}"), io: true, probe: Some(sp), mtime, ..out };
    }
    if std::fs::metadata(&lsrc).map(|m| m.len() as i64).unwrap_or(-1) != clip.size {
        cleanup();
        return ClipOut { err: "копия исходника не совпала по размеру".into(), io: true, probe: Some(sp), mtime, ..out };
    }
    let limit = Duration::from_secs((sp.dur * 40.0).max(900.0) as u64);
    let t_enc = Instant::now();
    match exec(&cfg.tools.ffmpeg, &encode_args(&lsrc, &lout, q, &sp, oext, cx.threads), limit, &cancel) {
        Ok(ex) if ex.code == Some(0) => {}
        Ok(ex) => {
            cleanup();
            let m = short_err(&ex.stderr);
            // an unreadable stream is the original's fault, not a transient error
            let state = if BAD_MARKERS.iter().any(|b| ex.stderr.contains(b)) { "bad" } else { "error" };
            return ClipOut { state, err: format!("ffmpeg: {m}"), probe: Some(sp), mtime, ..out };
        }
        Err(Fail::Cancelled) => {
            cleanup();
            return ClipOut { state: "aborted", probe: Some(sp), mtime, ..out };
        }
        Err(e) => {
            cleanup();
            return ClipOut { err: e.text(), probe: Some(sp), mtime, ..out };
        }
    }
    let v = match verify(cfg, &lsrc, &lout, &sp, q, &cancel) {
        Ok(v) => v,
        Err(Fail::Cancelled) => {
            cleanup();
            return ClipOut { state: "aborted", probe: Some(sp), mtime, ..out };
        }
        Err(e) => {
            cleanup();
            return ClipOut { err: format!("проверка не пройдена: {}", e.text()), probe: Some(sp), mtime, ..out };
        }
    };
    let saving = 1.0 - v.new_size as f64 / clip.size as f64;
    out = ClipOut { new_size: v.new_size, saving, secs: t_enc.elapsed().as_secs_f64(), ssim: Some(v.ssim), probe: Some(sp.clone()), out_probe: Some(v.out.clone()), mtime, ..out };

    if saving * 100.0 < q.min_saving_pct {
        cleanup();
        out.state = "kept";
        out.err = format!("экономия {:.0} % меньше порога {:.0} %: оригинал остаётся", saving * 100.0, q.min_saving_pct);
        // the trial still shows what it would have been
        if cx.mode == Mode::Trial {
            out.img = trial_pictures(cx, &lsrc, &lout, &sp, &v.out, rel);
            cleanup();
        }
        return out;
    }
    if cx.mode == Mode::Trial {
        out.img = trial_pictures(cx, &lsrc, &lout, &sp, &v.out, rel);
        cleanup();
        out.state = "ok";
        return out;
    }
    if cx.mode == Mode::Dry {
        cleanup();
        out.state = "dry";
        out.secs = t_all.elapsed().as_secs_f64();
        return out;
    }

    // ---- live: place the result, then swap
    let dst_rel = if ext == oext { rel.to_string() } else { with_ext(rel, oext) };
    let Some(dst_path) = quarantine::safe_rel(&dst_rel) else {
        cleanup();
        return ClipOut { err: "небезопасный путь результата".into(), ..out };
    };
    let dst = cx.root.join(&cx.e.camera).join(&dst_path);
    if dst_rel != rel && dst.exists() {
        cleanup();
        out.state = "conflict";
        out.err = format!("уже есть {dst_rel}");
        return out;
    }
    let Some(batch) = cx.batch else {
        cleanup();
        return ClipOut { err: "нет пакета карантина".into(), ..out };
    };
    let qdir = match quarantine::convert_batch_dir(cfg, &cx.e.camera, batch) {
        Ok(d) => d,
        Err(e) => {
            cleanup();
            return ClipOut { err: e, ..out };
        }
    };
    let qdst = qdir.join(&rel_path);
    let tmp = PathBuf::from(format!("{}{TMP_SUFFIX}", dst.display()));
    let _ = std::fs::remove_file(&tmp);
    let up = (|| -> Result<(), String> {
        std::fs::copy(&lout, &tmp).map_err(|e| format!("запись на шару: {e}"))?;
        if std::fs::metadata(&tmp).map(|m| m.len() as i64).unwrap_or(-1) != v.new_size {
            return Err("запись на шару не совпала по размеру".into());
        }
        set_mtime(&tmp, mtime).map_err(|e| format!("время файла: {e}"))
    })();
    cleanup();
    if let Err(e) = up {
        let _ = std::fs::remove_file(&tmp);
        return ClipOut { err: e, io: true, ..out };
    }
    if crash_at("after_upload") {
        return ClipOut { state: "aborted", err: "crash".into(), ..out };
    }
    // the original must be exactly what we encoded
    match std::fs::metadata(&src) {
        Ok(m) if m.len() as i64 == clip.size && secs_of(m.modified()) == mtime => {}
        _ => {
            let _ = std::fs::remove_file(&tmp);
            out.state = "changed";
            out.err = "оригинал изменился во время пережатия".into();
            return out;
        }
    }
    if dst_rel != rel && dst.exists() {
        let _ = std::fs::remove_file(&tmp);
        out.state = "conflict";
        out.err = format!("уже есть {dst_rel}");
        return out;
    }
    let db_err = |e: rusqlite::Error| format!("база данных: {e}");
    if let Err(e) = (|| -> Result<(), String> {
        let mut p = Put::new(clip.size, mtime, "swapping");
        p.new_path = Some(&dst_rel);
        p.new_size = Some(v.new_size);
        p.saving = Some(saving);
        p.batch = Some(batch);
        journal_put(cx.conn, cx.e.camera_id, rel, &p).map_err(db_err)?;
        quarantine::convert_batch_item(cx.conn, batch, cx.e.camera_id, rel, clip.size, clip.ts, 0)
    })() {
        let _ = std::fs::remove_file(&tmp);
        return ClipOut { err: e, ..out };
    }
    if crash_at("after_journal") {
        return ClipOut { state: "aborted", err: "crash".into(), ..out };
    }
    let fail_swap = |msg: String, out: ClipOut| -> ClipOut {
        let _ = std::fs::remove_file(&tmp);
        let mut p = Put::new(clip.size, mtime, "error");
        p.err = Some(&msg);
        let _ = journal_put(cx.conn, cx.e.camera_id, rel, &p);
        let _ = cx.conn.execute("DELETE FROM quarantine_items WHERE batch_id=?1 AND path=?2 AND state=0", params![batch, rel]);
        ClipOut { err: msg, io: true, ..out }
    };
    if let Some(dir) = qdst.parent() {
        if let Err(e) = std::fs::create_dir_all(dir) {
            return fail_swap(format!("папка карантина: {e}"), out);
        }
    }
    if qdst.exists() {
        return fail_swap("в карантине уже есть файл с таким именем".into(), out);
    }
    if let Err(e) = std::fs::rename(&src, &qdst) {
        return fail_swap(format!("перенос оригинала в карантин: {e}"), out);
    }
    if crash_at("after_quarantine") {
        return ClipOut { state: "aborted", err: "crash".into(), ..out };
    }
    if let Err(e) = std::fs::rename(&tmp, &dst) {
        // put the original back; if even that fails the journal row `swapping` lets `recover` finish it
        if std::fs::rename(&qdst, &src).is_ok() {
            return fail_swap(format!("замена файла: {e}"), out);
        }
        let _ = std::fs::remove_file(&tmp);
        return ClipOut { err: format!("замена файла: {e}"), io: true, recover: true, ..out };
    }
    if let Err(e) = finish_swap(cx.conn, cx.e.camera_id, batch, rel, &dst_rel, clip, mtime, v.new_size, saving, Some(v.ssim), out.secs) {
        return ClipOut { err: e, recover: true, ..out };
    }
    out.state = "done";
    out.new_path = Some(dst_rel);
    out.secs = t_all.elapsed().as_secs_f64();
    out
}

/// Bookkeeping after the files are in place: quarantine item, index rows, journal.
#[allow(clippy::too_many_arguments)]
fn finish_swap(conn: &Connection, camera_id: i64, batch: i64, rel: &str, dst_rel: &str, clip: &QClip, mtime: i64, new_size: i64, saving: f64, ssim: Option<f64>, secs: f64) -> Result<(), String> {
    let e2s = |x: rusqlite::Error| format!("база данных: {x}");
    quarantine::convert_batch_item(conn, batch, camera_id, rel, clip.size, clip.ts, 1)?;
    if dst_rel == rel {
        conn.execute("UPDATE files SET size=?3 WHERE camera_id=?1 AND path=?2", params![camera_id, rel, new_size]).map_err(e2s)?;
    } else {
        // the container changed (avi -> mkv): the old name is in quarantine, the new one is on the share
        conn.execute("UPDATE files SET missing=2 WHERE camera_id=?1 AND path=?2", params![camera_id, rel]).map_err(e2s)?;
        conn.execute(
            "INSERT INTO files(camera_id,path,top,size,ts,ts_src,seen_run,missing) SELECT camera_id,?3,top,?4,ts,ts_src,seen_run,0 FROM files WHERE camera_id=?1 AND path=?2
             ON CONFLICT(camera_id,path) DO UPDATE SET size=excluded.size, missing=0",
            params![camera_id, rel, dst_rel, new_size],
        )
        .map_err(e2s)?;
    }
    let mut p = Put::new(clip.size, mtime, "done");
    p.new_path = Some(dst_rel);
    p.new_size = Some(new_size);
    p.saving = Some(saving);
    p.batch = Some(batch);
    p.ssim = ssim;
    p.secs = Some(secs);
    journal_put(conn, camera_id, rel, &p).map_err(e2s)
}

/// Before/after pictures of a trial clip (the middle of the clip), into `cache/convert/trial/<epoch>/`.
fn trial_pictures(cx: &Cx, lsrc: &Path, lout: &Path, sp: &Probe, op: &Probe, rel: &str) -> Option<String> {
    let key = db::fnv_hex(&[rel.as_bytes(), cx.e.q.hash().as_bytes()]);
    let dir = Path::new(&cx.cfg.storage.cache).join("convert").join("trial").join(cx.e.id.to_string());
    std::fs::create_dir_all(&dir).ok()?;
    let t = (sp.vdur.unwrap_or(sp.dur) * 0.5).max(0.0);
    grab_frame(cx.cfg, lsrc, sp.vidx, t, &dir.join(format!("{key}_a.jpg")), 480).ok()?;
    grab_frame(cx.cfg, lout, op.vidx, t, &dir.join(format!("{key}_b.jpg")), 480).ok()?;
    Some(key)
}

// ---------------------------------------------------------------- recovery

/// Finishes or undoes swaps interrupted by a crash, a reboot or a lost share (live mode).
/// Returns (completed, undone).
pub fn recover(conn: &Connection, cfg: &Config) -> Result<(usize, usize), String> {
    let e2s = |x: rusqlite::Error| x.to_string();
    #[allow(clippy::type_complexity)]
    let rows: Vec<(i64, String, String, i64, i64, Option<String>, Option<i64>, Option<i64>, Option<f64>)> = conn
        .prepare("SELECT f.camera_id,c.name,f.path,f.size,f.mtime,f.new_path,f.new_size,f.batch_id,f.saving FROM convert_files f JOIN cameras c ON c.id=f.camera_id WHERE f.state='swapping'")
        .and_then(|mut s| s.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?, r.get(7)?, r.get(8)?)))?.collect::<Result<_, _>>())
        .map_err(e2s)?;
    let root = Path::new(&cfg.archive.root);
    let (mut completed, mut undone) = (0, 0);
    for (cam_id, cam, path, size, mtime, new_path, new_size, batch, saving) in rows {
        let (Some(rel), Some(batch)) = (quarantine::safe_rel(&path), batch) else { continue };
        let dst_rel = new_path.clone().unwrap_or_else(|| path.clone());
        let Some(dst_path) = quarantine::safe_rel(&dst_rel) else { continue };
        let (src, dst) = (root.join(&cam).join(&rel), root.join(&cam).join(&dst_path));
        let tmp = PathBuf::from(format!("{}{TMP_SUFFIX}", dst.display()));
        let qdst = match quarantine::convert_batch_dir(cfg, &cam, batch) {
            Ok(d) => d.join(&rel),
            Err(_) => continue,
        };
        let want = new_size.unwrap_or(-1);
        let len = |p: &Path| std::fs::metadata(p).ok().filter(|m| m.is_file()).map(|m| m.len() as i64);
        let clip = QClip { path: path.clone(), size, ts: conn.query_row("SELECT coalesce(ts,0) FROM files WHERE camera_id=?1 AND path=?2", params![cam_id, path], |r| r.get(0)).unwrap_or(0) };
        if qdst.is_file() {
            // the original is in the quarantine: finish the swap if the new file is there, else bring the original back
            if len(&dst) == Some(want) || (len(&tmp) == Some(want) && std::fs::rename(&tmp, &dst).is_ok()) {
                finish_swap(conn, cam_id, batch, &path, &dst_rel, &clip, mtime, want, saving.unwrap_or(0.0), None, 0.0)?;
                completed += 1;
            } else {
                if !src.exists() {
                    if let Some(d) = src.parent() {
                        let _ = std::fs::create_dir_all(d);
                    }
                    std::fs::rename(&qdst, &src).map_err(|e| format!("{}: не удалось вернуть оригинал: {e}", path))?;
                }
                let _ = std::fs::remove_file(&tmp);
                let _ = conn.execute("DELETE FROM quarantine_items WHERE batch_id=?1 AND path=?2", params![batch, path]);
                let mut p = Put::new(size, mtime, "error");
                p.err = Some("прервано: оригинал возвращён на место");
                journal_put(conn, cam_id, &path, &p).map_err(e2s)?;
                undone += 1;
            }
        } else {
            // the swap never reached the quarantine: the original is where it was
            let _ = std::fs::remove_file(&tmp);
            let _ = conn.execute("DELETE FROM quarantine_items WHERE batch_id=?1 AND path=?2", params![batch, path]);
            if src.is_file() {
                conn.execute("DELETE FROM convert_files WHERE camera_id=?1 AND path=?2 AND state='swapping'", params![cam_id, path]).map_err(e2s)?;
            } else {
                let mut p = Put::new(size, mtime, "gone");
                p.err = Some("после прерывания файла нет ни на месте, ни в карантине");
                journal_put(conn, cam_id, &path, &p).map_err(e2s)?;
            }
            undone += 1;
        }
    }
    Ok((completed, undone))
}

/// Restore of a batch of the converter: the new file must go before the original comes back.
pub fn before_restore(conn: &Connection, cfg: &Config, camera_id: i64, path: &str, dry: bool) -> Result<(), String> {
    let row: Option<(Option<String>, Option<i64>)> = conn.query_row("SELECT new_path,new_size FROM convert_files WHERE camera_id=?1 AND path=?2", params![camera_id, path], |r| Ok((r.get(0)?, r.get(1)?))).ok();
    let Some((new_path, new_size)) = row else { return Ok(()) };
    let camera: String = conn.query_row("SELECT name FROM cameras WHERE id=?1", [camera_id], |r| r.get(0)).map_err(|e| e.to_string())?;
    let rel = quarantine::safe_rel(new_path.as_deref().unwrap_or(path)).ok_or("небезопасный путь")?;
    let new_file = Path::new(&cfg.archive.root).join(&camera).join(rel);
    match std::fs::metadata(&new_file) {
        Ok(m) if m.is_file() => {
            if Some(m.len() as i64) != new_size {
                return Err("на месте лежит другой файл, не наш результат: возврат остановлен".into());
            }
            if !dry {
                std::fs::remove_file(&new_file).map_err(|e| format!("убрать пережатый файл: {e}"))?;
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

/// The original is back: the index row and the journal say so.
pub fn after_restore(conn: &Connection, camera_id: i64, path: &str, orig_size: i64) {
    let new_path: Option<String> = conn.query_row("SELECT new_path FROM convert_files WHERE camera_id=?1 AND path=?2", params![camera_id, path], |r| r.get(0)).ok().flatten();
    let _ = conn.execute("UPDATE files SET size=?3, missing=0 WHERE camera_id=?1 AND path=?2", params![camera_id, path, orig_size]);
    if let Some(np) = new_path.filter(|n| n != path) {
        let _ = conn.execute("UPDATE files SET missing=1 WHERE camera_id=?1 AND path=?2", params![camera_id, np]);
    }
    let _ = conn.execute("UPDATE convert_files SET state='restored', at=?3 WHERE camera_id=?1 AND path=?2", params![camera_id, path, db::now()]);
}

// ---------------------------------------------------------------- schedule and resources

/// Is `now` (minutes since midnight) inside the window "HH:MM-HH:MM" (it may wrap over midnight)?
fn window_has(now: u32, w: &str) -> bool {
    let Some((a, b)) = w.split_once('-') else { return false };
    let parse = |s: &str| s.trim().split_once(':').and_then(|(h, m)| Some(h.parse::<u32>().ok()? * 60 + m.parse::<u32>().ok()?));
    let (Some(a), Some(b)) = (parse(a), parse(b)) else { return false };
    if a <= b {
        now >= a && now < b
    } else {
        now >= a || now < b
    }
}

/// "22:00-07:00" style windows, local time; an empty list never matches.
fn in_windows(windows: &[String]) -> bool {
    let (now, _) = sys::local_clock();
    windows.iter().any(|w| window_has(now, w))
}

/// The job may work now (`run_hours` empty = always).
pub fn allowed_now(cfg: &Config) -> bool {
    cfg.convert.run_hours.is_empty() || in_windows(&cfg.convert.run_hours)
}

/// The PC is in use: one encode, two threads.
pub fn quiet_now(cfg: &Config) -> bool {
    !cfg.convert.quiet_hours.is_empty() && in_windows(&cfg.convert.quiet_hours)
}

fn cores() -> usize {
    std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4)
}

pub fn effective_threads(cfg: &Config, workers: usize) -> usize {
    if quiet_now(cfg) {
        return 2;
    }
    if cfg.convert.threads > 0 {
        return cfg.convert.threads;
    }
    (cores() / workers.max(1)).max(2)
}

// ---------------------------------------------------------------- the job

#[derive(Clone, Debug, Default)]
pub struct ConvOpts {
    pub epochs: Option<Vec<i64>>,
    /// Dry run / trial: at most this many clips per epoch (spread over its time).
    pub limit: Option<usize>,
    pub trial: bool,
    /// Monthly mode: only clips from these days on (camera id -> first day); a camera without an entry is left out.
    pub since: Option<HashMap<i64, i64>>,
}

#[derive(Default, Clone)]
struct Stats {
    done: u64,
    dry: u64,
    kept: u64,
    hevc: u64,
    bad: u64,
    errors: u64,
    young: u64,
    skipped_other: u64,
    in_bytes: i64,
    out_bytes: i64,
    freed: i64,
    todo_bytes: i64,
    done_bytes: i64,
    active_secs: f64,
}

fn publish(job: &StageJob, mode: Mode, s: &Stats, root: &Path, started: Instant) {
    let free = sys::free_space(root).map(|b| b as f64 / GIB);
    job.set_extra(json!({
        "mode": match mode { Mode::Trial => "trial", Mode::Dry => "dry", Mode::Live => "live" },
        "done": s.done, "dry": s.dry, "kept": s.kept, "hevc": s.hevc, "bad": s.bad, "errors": s.errors, "young": s.young, "skipped": s.skipped_other,
        "in_bytes": s.in_bytes, "out_bytes": s.out_bytes, "freed_bytes": s.freed, "todo_bytes": s.todo_bytes, "done_bytes": s.done_bytes,
        "elapsed": started.elapsed().as_secs_f64(), "active_secs": s.active_secs, "free_gib": free,
    }));
}

pub fn start(job: Arc<StageJob>, cfg: Config, db_path: PathBuf, opts: ConvOpts) -> Result<(), String> {
    if cfg.archive.root.trim().is_empty() {
        return Err("Не задан путь к архиву (Настройки)".into());
    }
    crate::epochs::check_ffmpeg(&cfg)?;
    check_ffprobe(&cfg)?;
    let conn = db::open(&db_path).map_err(|e| e.to_string())?;
    let mut epochs = epoch_ranges(&conn, &cfg, opts.epochs.as_deref()).map_err(|e| e.to_string())?;
    if !opts.trial || opts.epochs.is_none() {
        epochs.retain(|e| e.q.enabled || (opts.trial && opts.epochs.as_ref().is_some_and(|ids| ids.contains(&e.id))));
    }
    if epochs.is_empty() {
        return Err("Нет эпох в очереди пережатия: включите нужные эпохи на экране «🎞️ Конвертер» (после чистки)".into());
    }
    let mode = if opts.trial {
        Mode::Trial
    } else if cfg.convert.is_live() {
        Mode::Live
    } else {
        Mode::Dry
    };
    let workers = if mode == Mode::Trial { 1 } else { cfg.convert.workers.clamp(1, 4) };
    let units: Vec<Unit> = epochs.iter().map(|e| Unit { name: e.label(), id: e.id, state: "queued".into(), message: e.q.label(), ..Default::default() }).collect();
    job.begin(if mode == Mode::Trial { "convert_trial" } else { "convert" }, workers, 0, units)?;
    std::thread::spawn(move || {
        if cfg.resources.prevent_sleep {
            sys::keep_awake(true);
        }
        let r = run(&job, &cfg, &db_path, epochs, &opts, mode);
        sys::keep_awake(false);
        job.end(r);
    });
    Ok(())
}

pub fn run(job: &Arc<StageJob>, cfg: &Config, db_path: &Path, epochs: Vec<EpochRange>, opts: &ConvOpts, mode: Mode) -> Result<(), String> {
    let conn = db::open(db_path).map_err(|e| e.to_string())?;
    let e2s = |x: rusqlite::Error| x.to_string();
    let root = PathBuf::from(&cfg.archive.root);
    let tmp_root = PathBuf::from(&cfg.convert.tmp);
    // leftovers of a run that died (copies of originals, half-encoded files) are of no use
    let _ = std::fs::remove_dir_all(&tmp_root.join("w"));
    for w in 0..4 {
        let _ = std::fs::remove_dir_all(tmp_root.join(format!("w{w}")));
    }
    conn.execute("INSERT INTO runs(kind,started,state) VALUES(?1,?2,'running')", params![if mode == Mode::Trial { "convert_trial" } else { "convert" }, db::now()]).map_err(e2s)?;
    let run_id = conn.last_insert_rowid();
    if mode != Mode::Trial && !share_alive(&root) && !wait_for_share(job, &root) {
        conn.execute("UPDATE runs SET finished=?1, state='stopped' WHERE id=?2", params![db::now(), run_id]).map_err(e2s)?;
        return Ok(());
    }
    if mode == Mode::Live {
        match recover(&conn, cfg) {
            Ok((c, u)) if c + u > 0 => job.note(format!("Восстановлено после прерывания: доделано {c}, возвращено оригиналов {u}")),
            Ok(_) => {}
            Err(e) => return Err(format!("восстановление после прерывания не удалось: {e}")),
        }
    }
    if mode != Mode::Trial {
        match import_legacy(&conn, cfg, false) {
            Ok(r) if r["imported"].as_i64().unwrap_or(0) > 0 => job.note(format!("Из журнала старого конвертера учтено клипов: {}", r["imported"])),
            Ok(_) => {}
            Err(e) => job.note(format!("Журнал старого конвертера не прочитан: {e}")),
        }
    }

    // ---- plan: the lists are known before the first clip (forecast, progress and ETA need them)
    let mut lists: Vec<Vec<QClip>> = Vec::new();
    let mut stats = Stats::default();
    for (ui, e) in epochs.iter().enumerate() {
        let mut list = queue(&conn, cfg, e, mode != Mode::Live, opts.since.as_ref().map(|m| m.get(&e.camera_id).copied().unwrap_or(i64::MAX / 86400 - 1))).map_err(e2s)?;
        if mode == Mode::Trial {
            let have: HashSet<String> = conn
                .prepare("SELECT path FROM convert_trials WHERE epoch_id=?1 AND qhash=?2")
                .and_then(|mut s| s.query_map(params![e.id, e.q.hash()], |r| r.get::<_, String>(0))?.collect::<Result<_, _>>())
                .map_err(e2s)?;
            list.retain(|c| !have.contains(&c.path));
            list = evenly(&list, opts.limit.unwrap_or(cfg.convert.trial_clips));
        } else if mode == Mode::Dry {
            list = evenly(&list, opts.limit.unwrap_or(20));
        } else if let Some(k) = opts.limit {
            list.truncate(k);
        }
        let (n, b) = (list.len() as u64, list.iter().map(|c| c.size).sum::<i64>());
        stats.todo_bytes += b;
        job.add_todo(n);
        job.unit(ui, |u| {
            u.total = n;
            if n == 0 {
                u.state = "done".into();
                u.message = "в очереди ничего нет".into();
            }
        });
        lists.push(list);
    }
    let started = Instant::now();
    let stats = Mutex::new(stats);
    publish(job, mode, &stats.lock().unwrap(), &root, started);
    let fatal: Mutex<Option<String>> = Mutex::new(None);
    let batches: Mutex<HashMap<i64, i64>> = Mutex::new(HashMap::new());
    let touched: Mutex<HashSet<i64>> = Mutex::new(HashSet::new());
    let nworkers = job.snapshot().workers.max(1);
    let min_free = cfg.convert.min_free_gib as f64 * GIB;

    for (ui, e) in epochs.iter().enumerate() {
        if job.cancelled() || fatal.lock().unwrap().is_some() {
            break;
        }
        let list = &lists[ui];
        if list.is_empty() {
            continue;
        }
        job.unit(ui, |u| u.state = "working".into());
        let next = AtomicUsize::new(0);
        std::thread::scope(|s| {
            for w in 0..nworkers {
                let (stats, fatal, batches, touched, next, root, tmp_root) = (&stats, &fatal, &batches, &touched, &next, &root, &tmp_root);
                s.spawn(move || {
                    let Ok(wconn) = db::open(db_path) else { return };
                    let slot = tmp_root.join(format!("w{w}"));
                    loop {
                        // pause, the schedule, and "quiet" (only one worker stays at work)
                        let hold = || !allowed_now(cfg) || (w >= 1 && quiet_now(cfg));
                        if !job.wait_while_paused(&hold) {
                            return;
                        }
                        if job.cancelled() || fatal.lock().unwrap().is_some() {
                            return;
                        }
                        let i = next.fetch_add(1, Ordering::SeqCst);
                        if i >= list.len() {
                            return;
                        }
                        let clip = &list[i];
                        if mode == Mode::Live && min_free > 0.0 {
                            if let Some(free) = sys::free_space(root) {
                                if (free as f64) < min_free {
                                    *fatal.lock().unwrap() = Some(format!("Остановлено: на томе шары свободно {:.0} ГиБ, меньше порога {} ГиБ (оригиналы лежат в карантине и место пока не вернули; снапшоты DSM держат старое)", free as f64 / GIB, cfg.convert.min_free_gib));
                                    job.stop();
                                    return;
                                }
                            }
                        }
                        let batch = if mode == Mode::Live {
                            let mut g = batches.lock().unwrap();
                            match g.get(&e.camera_id) {
                                Some(b) => Some(*b),
                                None => match quarantine::convert_batch_open(&wconn, cfg, e.camera_id, &e.camera) {
                                    Ok(b) => {
                                        g.insert(e.camera_id, b);
                                        Some(b)
                                    }
                                    Err(msg) => {
                                        *fatal.lock().unwrap() = Some(format!("карантин: {msg}"));
                                        job.stop();
                                        return;
                                    }
                                },
                            }
                        } else {
                            None
                        };
                        let cx = Cx { cfg, conn: &wconn, job, root, e, mode, slot: &slot, threads: effective_threads(cfg, nworkers), batch };
                        let t0 = Instant::now();
                        let res = loop {
                            let r = process_clip(&cx, clip);
                            // the share vanished meanwhile: wait for it and take the same clip again
                            if r.io && mode != Mode::Trial && !share_alive(root) {
                                if !wait_for_share(job, root) {
                                    return;
                                }
                                continue;
                            }
                            break r;
                        };
                        if res.state == "aborted" {
                            return;
                        }
                        record(&wconn, e, clip, &res, mode);
                        touched.lock().unwrap().insert(e.camera_id);
                        let ok = !matches!(res.state, "error" | "bad");
                        {
                            let mut st = stats.lock().unwrap();
                            st.done_bytes += clip.size;
                            st.active_secs += t0.elapsed().as_secs_f64();
                            match res.state {
                                "done" => {
                                    st.done += 1;
                                    st.in_bytes += clip.size;
                                    st.out_bytes += res.new_size;
                                    st.freed += clip.size - res.new_size;
                                }
                                "dry" | "ok" => {
                                    st.dry += 1;
                                    st.in_bytes += clip.size;
                                    st.out_bytes += res.new_size;
                                }
                                "kept" => st.kept += 1,
                                "hevc" => st.hevc += 1,
                                "bad" => st.bad += 1,
                                "error" => st.errors += 1,
                                "young" => st.young += 1,
                                _ => st.skipped_other += 1,
                            }
                            publish(job, mode, &st, root, started);
                        }
                        let msg = (!res.err.is_empty() || res.state == "young").then(|| format!("{}: {}", clip.path, if res.err.is_empty() { "моложе минимального возраста".to_string() } else { res.err.clone() }));
                        job.timed(t0.elapsed().as_micros() as u64);
                        job.tick(ui, ok, msg);
                    }
                });
            }
        });
        let stopped = job.cancelled();
        job.unit(ui, |u| u.state = if stopped { "stopped".into() } else { "done".into() });
    }

    // ---- wrap up: close the batches (manifest, purge date), refresh the index summary, journal copy
    if mode == Mode::Live {
        if let Ok((c, u)) = recover(&conn, cfg) {
            if c + u > 0 {
                job.note(format!("Восстановлено после сбоя замены: доделано {c}, возвращено оригиналов {u}"));
            }
        }
        for (cam_id, batch) in batches.lock().unwrap().iter() {
            let name: String = conn.query_row("SELECT name FROM cameras WHERE id=?1", [cam_id], |r| r.get(0)).map_err(e2s)?;
            if let Err(e) = quarantine::convert_batch_close(&conn, cfg, *batch, &name) {
                job.note(format!("пакет карантина {batch}: {e}"));
            }
        }
        for cam in touched.lock().unwrap().iter() {
            let _ = indexer::rebuild_summary(&conn, *cam);
        }
        match export_journal(&conn, cfg) {
            Ok(n) => job.note(format!("Копия журнала записана на шару ({n} записей, формат старого конвертера)")),
            Err(e) => job.note(format!("Копия журнала на шару не записана: {e}")),
        }
    }
    let st = stats.lock().unwrap().clone();
    job.note(format!(
        "Итог: {}заменено {} · оставлено без замены {} · уже H.265 {} · битых {} · ошибок {} · моложе порога {}",
        if mode == Mode::Dry { "проверено без замены (сухой прогон): " } else if mode == Mode::Trial { "пробно: " } else { "" },
        st.done + st.dry,
        st.kept,
        st.hevc,
        st.bad,
        st.errors,
        st.young
    ));
    let stopped = job.cancelled();
    let note = fatal.lock().unwrap().clone().unwrap_or_default();
    conn.execute("UPDATE runs SET finished=?1, state=?2, note=?3 WHERE id=?4", params![db::now(), if stopped { "stopped" } else { "done" }, note, run_id]).map_err(e2s)?;
    let _ = std::fs::remove_dir_all(&tmp_root.join("w0"));
    match fatal.into_inner().unwrap() {
        Some(m) => Err(m),
        None => Ok(()),
    }
}

/// What a processed clip leaves in the journal / the trial table.
fn record(conn: &Connection, e: &EpochRange, clip: &QClip, r: &ClipOut, mode: Mode) {
    if mode == Mode::Trial {
        let state = match r.state {
            "ok" => "ok",
            "kept" => "kept",
            "hevc" => "hevc",
            "bad" => "bad",
            _ => "error",
        };
        let (w, h, ow, oh) = (r.probe.as_ref().map(|p| p.w), r.probe.as_ref().map(|p| p.h), r.out_probe.as_ref().map(|p| p.w), r.out_probe.as_ref().map(|p| p.h));
        let _ = conn.execute(
            "INSERT INTO convert_trials(epoch_id,camera_id,path,qhash,state,size,new_size,saving,secs,dur,ssim,vcodec,w,h,ow,oh,img,err,at) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19)",
            params![e.id, e.camera_id, clip.path, e.q.hash(), state, clip.size, (r.new_size > 0).then_some(r.new_size), (r.new_size > 0).then_some(r.saving), r.secs, r.dur, r.ssim, r.probe.as_ref().map(|p| p.vcodec.clone()), w, h, ow, oh, r.img, (!r.err.is_empty()).then_some(r.err.clone()), db::now()],
        );
        return;
    }
    let mut p = Put::new(clip.size, r.mtime, r.state);
    p.err = (!r.err.is_empty()).then_some(r.err.as_str());
    p.secs = Some(r.secs);
    p.ssim = r.ssim;
    match r.state {
        "done" | "aborted" | "young" | "changed" => {} // `done` is journaled by the swap itself
        "dry" => {
            p.new_size = Some(r.new_size);
            p.saving = Some(r.saving);
            let _ = journal_put(conn, e.camera_id, &clip.path, &p);
        }
        "kept" => {
            p.new_size = Some(r.new_size);
            p.saving = Some(r.saving);
            let _ = journal_put(conn, e.camera_id, &clip.path, &p);
        }
        "hevc" | "bad" | "conflict" => {
            let _ = journal_put(conn, e.camera_id, &clip.path, &p);
        }
        // a clip that is not there is the index's business (it marks it missing); a journal row would
        // keep it out of the queue for good if it comes back (an unmounted folder, a restore from a snapshot)
        "gone" => {}
        "error" => {
            // a failed attempt counts (3 attempts end the retries), but only in live mode: a dry run must not use them up
            if mode == Mode::Live && !r.recover {
                let _ = journal_put(conn, e.camera_id, &clip.path, &p);
            }
        }
        _ => {}
    }
}

// ---------------------------------------------------------------- quality settings

/// Applies a patch (`crf`, `preset`, `scale_height`, `audio`, `min_*`, `enabled`) to epochs; returns the camera ids touched.
pub fn set_quality(conn: &Connection, cfg: &Config, epoch_ids: &[i64], patch: &Value) -> Result<Vec<i64>, String> {
    let e2s = |x: rusqlite::Error| x.to_string();
    let mut cams = Vec::new();
    for id in epoch_ids {
        let (cam, json): (i64, String) = conn.query_row("SELECT camera_id,convert FROM epochs WHERE id=?1", [id], |r| Ok((r.get(0)?, r.get(1)?))).map_err(|_| "эпоха не найдена".to_string())?;
        let mut q = Quality::resolve(cfg, &json);
        if let Some(b) = patch.get("enabled").and_then(Value::as_bool) {
            q.enabled = b;
        }
        if let Some(n) = patch.get("crf").and_then(Value::as_u64) {
            q.crf = n as u32;
        }
        if let Some(s) = patch.get("preset").and_then(Value::as_str) {
            q.preset = s.to_string();
        }
        if let Some(n) = patch.get("scale_height").and_then(Value::as_u64) {
            q.scale_height = n as u32;
        }
        if let Some(s) = patch.get("audio").and_then(Value::as_str) {
            q.audio = s.to_string();
        }
        if let Some(n) = patch.get("min_saving_pct").and_then(Value::as_f64) {
            q.min_saving_pct = n;
        }
        if let Some(n) = patch.get("min_age_hours").and_then(Value::as_u64) {
            q.min_age_hours = n;
        }
        if let Some(n) = patch.get("min_ssim").and_then(Value::as_f64) {
            q.min_ssim = n;
        }
        q.validate()?;
        conn.execute("UPDATE epochs SET convert=?2, updated=?3 WHERE id=?1", params![id, q.to_json(), db::now()]).map_err(e2s)?;
        if !cams.contains(&cam) {
            cams.push(cam);
        }
    }
    Ok(cams)
}

/// Per-camera quality of the old converter (`camera-profiles.json`): applied to every epoch of the camera.
pub fn import_legacy_profiles(conn: &Connection, cfg: &Config, file: &str, enable: bool) -> Result<Value, String> {
    let text = std::fs::read_to_string(file).map_err(|e| format!("{file}: {e}"))?;
    let j: Value = serde_json::from_str(text.trim_start_matches('\u{feff}')).map_err(|e| format!("{file}: {e}"))?;
    let cams = j["cameras"].as_object().ok_or("в файле нет списка камер (cameras)")?;
    let (mut applied, mut missing) = (0, Vec::new());
    let mut touched = Vec::new();
    for (name, p) in cams {
        let Ok(cid) = conn.query_row("SELECT id FROM cameras WHERE name=?1", [name], |r| r.get::<_, i64>(0)) else {
            missing.push(name.clone());
            continue;
        };
        if p["skip"].as_bool() == Some(true) || p["crf"].is_null() {
            continue;
        }
        let ids: Vec<i64> = conn.prepare("SELECT id FROM epochs WHERE camera_id=?1").and_then(|mut s| s.query_map([cid], |r| r.get(0))?.collect::<Result<_, _>>()).map_err(|e| e.to_string())?;
        let mut patch = json!({
            "crf": p["crf"], "preset": p["preset"], "scale_height": p["scale_height"].as_u64().unwrap_or(0),
            "min_saving_pct": p["min_saving_pct"].as_f64().unwrap_or(cfg.convert.min_saving_pct), "min_age_hours": p["min_age_hours"].as_u64().unwrap_or(cfg.convert.min_age_hours),
        });
        match p["audio"].as_str() {
            Some("copy") | None => patch["audio"] = json!("copy"),
            Some(_) => patch["audio"] = json!("copy"),
        }
        if enable {
            patch["enabled"] = json!(true);
        }
        set_quality(conn, cfg, &ids, &patch)?;
        touched.push(cid);
        applied += ids.len();
    }
    Ok(json!({ "epochs": applied, "cameras": touched, "unknown_cameras": missing }))
}

// ---------------------------------------------------------------- numbers for the screen

/// Expected result of an epoch's queue from trial runs (or, failing that, from what the old converter achieved on the camera).
pub fn forecast(conn: &Connection, cfg: &Config, e: &EpochRange, queue_clips: i64, queue_bytes: i64) -> rusqlite::Result<Value> {
    let rows: Vec<(String, i64, Option<i64>, Option<f64>, Option<f64>)> = conn
        .prepare("SELECT state,size,new_size,secs,ssim FROM convert_trials WHERE epoch_id=?1 AND qhash=?2")?
        .query_map(params![e.id, e.q.hash()], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)))?
        .collect::<Result<_, _>>()?;
    let workers = cfg.convert.workers.max(1) as f64;
    if !rows.is_empty() {
        let total: f64 = rows.iter().map(|r| r.1 as f64).sum();
        let ok: Vec<_> = rows.iter().filter(|r| r.0 == "ok" && r.2.is_some()).collect();
        let ok_bytes: f64 = ok.iter().map(|r| r.1 as f64).sum();
        let ok_new: f64 = ok.iter().map(|r| r.2.unwrap_or(0) as f64).sum();
        let ratio_ok = if ok_bytes > 0.0 { ok_new / ok_bytes } else { 1.0 };
        let share_ok = if total > 0.0 { ok_bytes / total } else { 0.0 };
        let ratio = share_ok * ratio_ok + (1.0 - share_ok);
        let timed: Vec<_> = rows.iter().filter(|r| matches!(r.0.as_str(), "ok" | "kept") && r.3.is_some()).collect();
        let (t_secs, t_bytes): (f64, f64) = (timed.iter().map(|r| r.3.unwrap_or(0.0)).sum(), timed.iter().map(|r| r.1 as f64).sum());
        let secs = if t_bytes > 0.0 { queue_bytes as f64 * (1.0 - rows.iter().filter(|r| r.0 == "hevc").map(|r| r.1 as f64).sum::<f64>() / total.max(1.0)) * t_secs / t_bytes / workers } else { 0.0 };
        let new_bytes = queue_bytes as f64 * ratio;
        return Ok(json!({
            "source": "trial", "n": rows.len(), "ok": ok.len(), "kept": rows.iter().filter(|r| r.0 == "kept").count(), "hevc": rows.iter().filter(|r| r.0 == "hevc").count(),
            "bad": rows.iter().filter(|r| r.0 == "bad" || r.0 == "error").count(), "ratio": ratio, "ratio_converted": ratio_ok,
            "new_bytes": new_bytes, "saved_bytes": queue_bytes as f64 - new_bytes, "secs": secs,
            "ssim_min": rows.iter().filter_map(|r| r.4).fold(None, |a: Option<f64>, v| Some(a.map_or(v, |x| x.min(v)))), "queue_clips": queue_clips,
        }));
    }
    // no trial: what the old converter achieved on this camera is an indication
    let legacy: (f64, f64, i64) = conn.query_row(
        "SELECT coalesce(sum(size),0), coalesce(sum(new_size),0), count(*) FROM (SELECT size,new_size FROM convert_files WHERE camera_id=?1 AND state='done' AND new_size IS NOT NULL AND size>0 ORDER BY at DESC LIMIT 5000)",
        [e.camera_id],
        |r| Ok((r.get::<_, i64>(0)? as f64, r.get::<_, i64>(1)? as f64, r.get(2)?)),
    )?;
    if legacy.2 >= 20 && legacy.0 > 0.0 {
        let ratio = legacy.1 / legacy.0;
        return Ok(json!({ "source": "journal", "n": legacy.2, "ratio": ratio, "new_bytes": queue_bytes as f64 * ratio, "saved_bytes": queue_bytes as f64 * (1.0 - ratio), "secs": null, "queue_clips": queue_clips }));
    }
    Ok(Value::Null)
}

/// The "🎞️ Конвертер" screen: per camera and epoch the queue, quality, trial and forecast; the journal totals.
pub fn overview(conn: &Connection, cfg: &Config) -> rusqlite::Result<Value> {
    let epochs = epoch_ranges(conn, cfg, None)?;
    let mut cams: Vec<Value> = Vec::new();
    let mut order: Vec<i64> = Vec::new();
    let mut by_cam: HashMap<i64, Vec<Value>> = HashMap::new();
    let mut names: HashMap<i64, String> = HashMap::new();
    let mut total = json!({ "clips": 0, "bytes": 0, "saved_bytes": 0.0, "secs": 0.0, "with_forecast": 0, "junk_bytes": 0 });
    for e in &epochs {
        let (clips, bytes) = queue_stats(conn, cfg, e, None)?;
        let (jc, jb) = junk_pending(conn, e)?;
        let fc = forecast(conn, cfg, e, clips, bytes)?;
        let trials = conn.query_row("SELECT count(*) FROM convert_trials WHERE epoch_id=?1 AND qhash=?2", params![e.id, e.q.hash()], |r| r.get::<_, i64>(0))?;
        let stale_trials = conn.query_row("SELECT count(*) FROM convert_trials WHERE epoch_id=?1 AND qhash<>?2", params![e.id, e.q.hash()], |r| r.get::<_, i64>(0))?;
        let samples: Vec<Value> = {
            let mut st = conn.prepare("SELECT id,path,state,size,new_size,saving,secs,ssim,w,h,ow,oh,img,err FROM convert_trials WHERE epoch_id=?1 AND qhash=?2 ORDER BY id DESC LIMIT 12")?;
            let v = st
                .query_map(params![e.id, e.q.hash()], |r| {
                    Ok(json!({ "id": r.get::<_, i64>(0)?, "path": r.get::<_, String>(1)?, "state": r.get::<_, String>(2)?, "size": r.get::<_, i64>(3)?, "new_size": r.get::<_, Option<i64>>(4)?, "saving": r.get::<_, Option<f64>>(5)?,
                        "secs": r.get::<_, Option<f64>>(6)?, "ssim": r.get::<_, Option<f64>>(7)?, "w": r.get::<_, Option<i64>>(8)?, "h": r.get::<_, Option<i64>>(9)?, "ow": r.get::<_, Option<i64>>(10)?, "oh": r.get::<_, Option<i64>>(11)?,
                        "img": r.get::<_, Option<String>>(12)?.is_some(), "err": r.get::<_, Option<String>>(13)? }))
                })?
                .collect::<Result<_, _>>()?;
            v
        };
        if e.q.enabled {
            total["clips"] = json!(total["clips"].as_i64().unwrap_or(0) + clips);
            total["bytes"] = json!(total["bytes"].as_i64().unwrap_or(0) + bytes);
            total["junk_bytes"] = json!(total["junk_bytes"].as_i64().unwrap_or(0) + jb);
            if let Some(s) = fc["saved_bytes"].as_f64() {
                total["saved_bytes"] = json!(total["saved_bytes"].as_f64().unwrap_or(0.0) + s);
                total["with_forecast"] = json!(total["with_forecast"].as_i64().unwrap_or(0) + 1);
            }
            if let Some(s) = fc["secs"].as_f64() {
                total["secs"] = json!(total["secs"].as_f64().unwrap_or(0.0) + s);
            }
        }
        names.insert(e.camera_id, e.camera.clone());
        if !order.contains(&e.camera_id) {
            order.push(e.camera_id);
        }
        by_cam.entry(e.camera_id).or_default().push(json!({
            "id": e.id, "name": e.name, "role": e.role, "start": e.start, "end": e.end, "quality": e.q, "custom": e.custom, "label": e.q.label(),
            "queue": { "clips": clips, "bytes": bytes }, "junk_pending": { "clips": jc, "bytes": jb }, "forecast": fc, "trials": trials, "stale_trials": stale_trials, "samples": samples,
        }));
    }
    for cid in order {
        let (done, saved, new_bytes): (i64, i64, i64) = conn.query_row("SELECT count(*), coalesce(sum(size-new_size),0), coalesce(sum(new_size),0) FROM convert_files WHERE camera_id=?1 AND state='done' AND new_size IS NOT NULL", [cid], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
        let (done_old, saved_old): (i64, i64) = conn.query_row("SELECT count(*), coalesce(sum(size-new_size),0) FROM convert_files WHERE camera_id=?1 AND state='done' AND new_size IS NOT NULL AND src='legacy' AND size>new_size", [cid], |r| Ok((r.get(0)?, r.get(1)?)))?;
        let cnt = |state: &str| -> rusqlite::Result<i64> { conn.query_row("SELECT count(*) FROM convert_files WHERE camera_id=?1 AND state=?2", params![cid, state], |r| r.get(0)) };
        let eps = by_cam.remove(&cid).unwrap_or_default();
        let sum = |k: &str, f: &str| -> i64 { eps.iter().filter(|e| e["quality"]["enabled"].as_bool() == Some(true) || k == "all").map(|e| e[k][f].as_i64().unwrap_or(0)).sum() };
        cams.push(json!({
            "id": cid, "name": names[&cid], "epochs": eps,
            "queue": { "clips": sum("queue", "clips"), "bytes": sum("queue", "bytes") },
            "queue_all": { "clips": eps.iter().map(|e| e["queue"]["clips"].as_i64().unwrap_or(0)).sum::<i64>(), "bytes": eps.iter().map(|e| e["queue"]["bytes"].as_i64().unwrap_or(0)).sum::<i64>() },
            "junk_pending": { "clips": sum("junk_pending", "clips"), "bytes": sum("junk_pending", "bytes") },
            "enabled": eps.iter().filter(|e| e["quality"]["enabled"].as_bool() == Some(true)).count(),
            "journal": { "done": done, "saved_bytes": saved, "new_bytes": new_bytes, "done_legacy": done_old, "saved_legacy": saved_old, "kept": cnt("kept")?, "hevc": cnt("hevc")?, "bad": cnt("bad")?, "error": cnt("error")?, "conflict": cnt("conflict")?, "restored": cnt("restored")?, "dry": cnt("dry")? },
        }));
    }
    let in_quarantine: (i64, i64) = conn.query_row("SELECT count(*), coalesce(sum(size),0) FROM quarantine_items i JOIN quarantine_batches b ON b.id=i.batch_id WHERE b.kind='convert' AND i.state=1", [], |r| Ok((r.get(0)?, r.get(1)?)))?;
    let legacy_rows: i64 = conn.query_row("SELECT count(*) FROM convert_files WHERE src='legacy'", [], |r| r.get(0))?;
    let last_run: Option<i64> = conn.query_row("SELECT max(finished) FROM runs WHERE kind='convert' AND state='done'", [], |r| r.get(0))?;
    Ok(json!({ "cameras": cams, "total": total, "quarantine": { "clips": in_quarantine.0, "bytes": in_quarantine.1 }, "legacy_rows": legacy_rows, "last_run": last_run }))
}

/// Last journal lines of a camera or all (errors first when `state` says so).
pub fn journal_list(conn: &Connection, state: Option<&str>, camera: Option<&str>, limit: usize) -> rusqlite::Result<Vec<Value>> {
    let mut st = conn.prepare(
        "SELECT c.name,f.path,f.state,f.size,f.new_size,f.saving,f.err,f.attempts,f.at,f.src,f.ssim,f.batch_id FROM convert_files f JOIN cameras c ON c.id=f.camera_id
         WHERE (?1 IS NULL OR f.state=?1) AND (?2 IS NULL OR c.name=?2) ORDER BY f.at DESC LIMIT ?3",
    )?;
    let v = st
        .query_map(params![state, camera, limit as i64], |r| {
            Ok(json!({ "camera": r.get::<_, String>(0)?, "path": r.get::<_, String>(1)?, "state": r.get::<_, String>(2)?, "size": r.get::<_, i64>(3)?, "new_size": r.get::<_, Option<i64>>(4)?, "saving": r.get::<_, Option<f64>>(5)?,
                "err": r.get::<_, Option<String>>(6)?, "attempts": r.get::<_, i64>(7)?, "at": r.get::<_, i64>(8)?, "src": r.get::<_, String>(9)?, "ssim": r.get::<_, Option<f64>>(10)?, "batch": r.get::<_, Option<i64>>(11)? }))
        })?
        .collect::<Result<_, _>>();
    v
}

/// CLI: run synchronously and print progress.
pub fn run_blocking(cfg: &Config, db_path: &Path, opts: ConvOpts) -> Result<(), String> {
    let job = Arc::new(StageJob::default());
    start(job.clone(), cfg.clone(), db_path.to_path_buf(), opts)?;
    loop {
        std::thread::sleep(Duration::from_secs(5));
        let st = job.snapshot();
        eprintln!("  {}/{} (сбоев {}){}", st.done, st.todo, st.failed, if st.share_waiting > 0 { " — ждём шару…" } else { "" });
        if !st.running {
            for u in &st.units {
                eprintln!("{} {} — {}/{} (сбоев {}) {}", u.state, u.name, u.done, u.total, u.bad, u.message);
            }
            for n in &st.notes {
                eprintln!("  {n}");
            }
            return if st.error.is_empty() { Ok(()) } else { Err(st.error) };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DAY: i64 = 20000;
    const MTIME: i64 = 1_700_000_000;

    fn have_tools() -> bool {
        ["ffmpeg", "ffprobe"].iter().all(|t| Command::new(t).arg("-version").stdout(Stdio::null()).stderr(Stdio::null()).status().map(|s| s.success()).unwrap_or(false))
    }

    macro_rules! need_tools {
        () => {
            if !have_tools() {
                eprintln!("ffmpeg/ffprobe not found: test skipped");
                return;
            }
        };
    }

    struct Fx {
        dir: PathBuf,
        cfg: Config,
        conn: Connection,
        job: StageJob,
    }

    impl Fx {
        fn new(tag: &str, live: bool) -> Fx {
            let dir = std::env::temp_dir().join(format!("camclean-conv-{tag}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(dir.join("share/camA/d")).unwrap();
            let mut cfg = Config::default();
            cfg.archive.root = dir.join("share").display().to_string();
            cfg.storage.db = dir.join("t.sqlite").display().to_string();
            cfg.storage.cache = dir.join("cache").display().to_string();
            cfg.storage.profiles = dir.join("profiles").display().to_string();
            cfg.convert.tmp = dir.join("cache/convert").display().to_string();
            cfg.convert.mode = if live { "live".into() } else { "dry".into() };
            cfg.convert.min_age_hours = 0;
            cfg.convert.min_size_kib = 1;
            cfg.convert.min_saving_pct = 5.0;
            cfg.convert.min_free_gib = 0;
            cfg.convert.preset = "ultrafast".into();
            cfg.resources.prevent_sleep = false;
            let conn = db::open(Path::new(&cfg.storage.db)).unwrap();
            conn.execute("INSERT INTO cameras(name) VALUES('camA')", []).unwrap();
            conn.execute("INSERT INTO epochs(camera_id,start_day,role,created,updated,convert) VALUES(1,?1,'garden',0,0,'{\"enabled\":true}')", [DAY]).unwrap();
            Fx { dir, cfg, conn, job: StageJob::default() }
        }

        fn share(&self, rel: &str) -> PathBuf {
            self.dir.join("share/camA").join(rel)
        }

        /// A small test video; `h265` makes it already HEVC. Registered in the index.
        fn clip(&self, rel: &str, h265: bool) -> QClip {
            let out = self.share(rel);
            let args: Vec<String> = ["-y", "-v", "error", "-f", "lavfi", "-i", "testsrc2=size=320x180:rate=15", "-f", "lavfi", "-i", "sine=frequency=440", "-t", "3", "-c:v", if h265 { "libx265" } else { "libx264" }, "-preset", "ultrafast", "-crf", "14", "-pix_fmt", "yuv420p", "-c:a", "aac", "-b:a", "64k", &out.display().to_string()]
                .iter()
                .map(|s| s.to_string())
                .collect();
            let st = Command::new("ffmpeg").args(&args).stdin(Stdio::null()).status().unwrap();
            assert!(st.success());
            set_mtime(&out, MTIME).unwrap();
            self.register(rel)
        }

        fn register(&self, rel: &str) -> QClip {
            let size = std::fs::metadata(self.share(rel)).unwrap().len() as i64;
            let ts = DAY * 86400 + 3600;
            let top = rel.split('/').next().unwrap_or("");
            self.conn.execute("INSERT OR REPLACE INTO files(camera_id,path,top,size,ts,ts_src,seen_run,missing) VALUES(1,?1,?2,?3,?4,0,1,0)", params![rel, top, size, ts]).unwrap();
            self.conn.execute("INSERT OR REPLACE INTO rollup(camera_id,day,hour,clips,bytes) VALUES(1,?1,0,1,?2)", params![DAY, size]).unwrap();
            QClip { path: rel.into(), size, ts }
        }

        fn epoch(&self) -> EpochRange {
            epoch_ranges(&self.conn, &self.cfg, None).unwrap().remove(0)
        }

        fn cx<'a>(&'a self, e: &'a EpochRange, mode: Mode, batch: Option<i64>, slot: &'a Path) -> Cx<'a> {
            Cx { cfg: &self.cfg, conn: &self.conn, job: &self.job, root: Path::new(&self.cfg.archive.root), e, mode, slot, threads: 2, batch }
        }

        fn batch(&self) -> i64 {
            quarantine::convert_batch_open(&self.conn, &self.cfg, 1, "camA").unwrap()
        }

        fn journal(&self, rel: &str) -> Option<(String, Option<i64>, Option<String>)> {
            self.conn.query_row("SELECT state,new_size,err FROM convert_files WHERE camera_id=1 AND path=?1", [rel], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).ok()
        }

        fn leftovers(&self) -> Vec<String> {
            fn walk(d: &Path, out: &mut Vec<String>) {
                for e in std::fs::read_dir(d).unwrap().flatten() {
                    let p = e.path();
                    if p.is_dir() {
                        walk(&p, out);
                    } else if p.display().to_string().ends_with(TMP_SUFFIX) {
                        out.push(p.display().to_string());
                    }
                }
            }
            let mut v = Vec::new();
            walk(&self.dir.join("share"), &mut v);
            v
        }

        /// (relative path, size, mtime) of every file of the share: what "untouched" means.
        fn snapshot(&self) -> Vec<(String, u64, i64)> {
            fn walk(base: &Path, d: &Path, out: &mut Vec<(String, u64, i64)>) {
                for e in std::fs::read_dir(d).unwrap().flatten() {
                    let p = e.path();
                    if p.is_dir() {
                        walk(base, &p, out);
                    } else {
                        let m = std::fs::metadata(&p).unwrap();
                        out.push((p.strip_prefix(base).unwrap().display().to_string(), m.len(), secs_of(m.modified())));
                    }
                }
            }
            let base = self.dir.join("share");
            let mut v = Vec::new();
            walk(&base, &base, &mut v);
            v.sort();
            v
        }
    }

    impl Drop for Fx {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    #[test]
    fn quality_resolves_validates_and_hashes() {
        let cfg = Config::default();
        let q = Quality::resolve(&cfg, "{}");
        assert!(!q.enabled);
        assert_eq!((q.crf, q.preset.as_str()), (28, "medium"));
        let q2 = Quality::resolve(&cfg, r#"{"enabled":true,"crf":34,"scale_height":720}"#);
        assert!(q2.enabled && q2.crf == 34 && q2.scale_height == 720);
        assert_ne!(q.hash(), q2.hash());
        // checks around the output do not invalidate a trial
        let mut q3 = q.clone();
        q3.min_saving_pct = 50.0;
        assert_eq!(q.hash(), q3.hash());
        assert!(Quality { crf: 10, ..q.clone() }.validate().is_err());
        assert!(Quality { preset: "warp".into(), ..q.clone() }.validate().is_err());
        assert!(Quality { audio: "mp3".into(), ..q.clone() }.validate().is_err());
        assert!(q.validate().is_ok());
        assert_eq!(Quality::resolve(&cfg, "not json"), q);
    }

    #[test]
    fn windows_wrap_over_midnight() {
        assert!(window_has(23 * 60, "22:00-07:00"));
        assert!(window_has(3 * 60, "22:00-07:00"));
        assert!(!window_has(12 * 60, "22:00-07:00"));
        assert!(window_has(12 * 60, "09:00-17:30"));
        assert!(!window_has(17 * 60 + 30, "09:00-17:30"));
        assert!(!window_has(10, "garbage"));
    }

    #[test]
    fn safe_replace_swaps_and_quarantines_the_original() {
        need_tools!();
        let fx = Fx::new("swap", true);
        let clip = fx.clip("d/a.mp4", false);
        let before = std::fs::read(fx.share("d/a.mp4")).unwrap();
        let (e, batch) = (fx.epoch(), fx.batch());
        let slot = fx.dir.join("w0");
        let r = process_clip(&fx.cx(&e, Mode::Live, Some(batch), &slot), &clip);
        assert_eq!(r.state, "done", "{}", r.err);
        // the new file is HEVC, smaller, has the original's name and time
        let p = probe(&fx.cfg, &fx.share("d/a.mp4"), &|| false).unwrap();
        assert_eq!(p.vcodec, "hevc");
        let m = std::fs::metadata(fx.share("d/a.mp4")).unwrap();
        assert!((m.len() as i64) < clip.size);
        assert_eq!(secs_of(m.modified()), MTIME);
        // the original is in the quarantine, byte for byte, not deleted
        let q = quarantine::convert_batch_dir(&fx.cfg, "camA", batch).unwrap().join("d/a.mp4");
        assert_eq!(std::fs::read(&q).unwrap(), before);
        assert!(fx.leftovers().is_empty());
        // bookkeeping: journal, manifest item, index
        let j = fx.journal("d/a.mp4").unwrap();
        assert_eq!(j.0, "done");
        assert_eq!(j.1, Some(m.len() as i64));
        let item: i64 = fx.conn.query_row("SELECT state FROM quarantine_items WHERE batch_id=?1 AND path='d/a.mp4'", [batch], |r| r.get(0)).unwrap();
        assert_eq!(item, 1);
        let size: i64 = fx.conn.query_row("SELECT size FROM files WHERE camera_id=1 AND path='d/a.mp4'", [], |r| r.get(0)).unwrap();
        assert_eq!(size, m.len() as i64);
        // a second pass finds nothing to do for it
        assert!(queue(&fx.conn, &fx.cfg, &e, false, None).unwrap().is_empty());
    }

    #[test]
    fn dry_run_leaves_the_share_exactly_as_it_was() {
        need_tools!();
        let fx = Fx::new("dry", false);
        let clip = fx.clip("d/a.mp4", false);
        let snap = fx.snapshot();
        let e = fx.epoch();
        let slot = fx.dir.join("w0");
        let r = process_clip(&fx.cx(&e, Mode::Dry, None, &slot), &clip);
        assert_eq!(r.state, "dry", "{}", r.err);
        assert!(r.new_size > 0 && r.new_size < clip.size);
        assert_eq!(fx.snapshot(), snap);
        assert!(!fx.dir.join("share").join(&fx.cfg.archive.quarantine).exists());
        // the local scratch is cleaned too
        assert!(!slot.exists());
        record(&fx.conn, &e, &clip, &r, Mode::Dry);
        assert_eq!(fx.journal("d/a.mp4").unwrap().0, "dry");
        // a dry result is not "done": a live run still takes the clip, a dry run skips it
        assert_eq!(queue(&fx.conn, &fx.cfg, &e, false, None).unwrap().len(), 1);
        assert!(queue(&fx.conn, &fx.cfg, &e, true, None).unwrap().is_empty());
    }

    #[test]
    fn a_failed_check_keeps_the_original_and_says_why() {
        need_tools!();
        let mut fx = Fx::new("fail", true);
        // nothing lossy reaches SSIM 0.999: the check must reject the result
        fx.conn.execute("UPDATE epochs SET convert='{\"enabled\":true,\"min_ssim\":0.99}'", []).unwrap();
        fx.cfg.convert.crf = 40;
        fx.conn.execute("UPDATE epochs SET convert='{\"enabled\":true,\"min_ssim\":0.99,\"crf\":45}'", []).unwrap();
        let clip = fx.clip("d/a.mp4", false);
        let snap = fx.snapshot();
        let (e, batch) = (fx.epoch(), fx.batch());
        let slot = fx.dir.join("w0");
        let r = process_clip(&fx.cx(&e, Mode::Live, Some(batch), &slot), &clip);
        assert_eq!(r.state, "error");
        assert!(r.err.contains("проверка не пройдена"), "{}", r.err);
        assert_eq!(fx.snapshot(), snap, "the share must be untouched");
        record(&fx.conn, &e, &clip, &r, Mode::Live);
        let j = fx.journal("d/a.mp4").unwrap();
        assert_eq!(j.0, "error");
        assert!(j.2.unwrap().contains("SSIM"));
        let items: i64 = fx.conn.query_row("SELECT count(*) FROM quarantine_items", [], |r| r.get(0)).unwrap();
        assert_eq!(items, 0);
        // three failed attempts end the retries
        for _ in 0..2 {
            record(&fx.conn, &e, &clip, &r, Mode::Live);
        }
        assert!(queue(&fx.conn, &fx.cfg, &e, false, None).unwrap().is_empty());
    }

    #[test]
    fn too_small_a_saving_keeps_the_original() {
        need_tools!();
        let fx = Fx::new("kept", true);
        fx.conn.execute("UPDATE epochs SET convert='{\"enabled\":true,\"min_saving_pct\":90}'", []).unwrap();
        let clip = fx.clip("d/a.mp4", false);
        let snap = fx.snapshot();
        let (e, batch) = (fx.epoch(), fx.batch());
        let r = process_clip(&fx.cx(&e, Mode::Live, Some(batch), &fx.dir.join("w0")), &clip);
        assert_eq!(r.state, "kept");
        assert_eq!(fx.snapshot(), snap);
        record(&fx.conn, &e, &clip, &r, Mode::Live);
        assert_eq!(fx.journal("d/a.mp4").unwrap().0, "kept");
    }

    #[test]
    fn hevc_and_broken_clips_are_recognised_and_left_alone() {
        need_tools!();
        let fx = Fx::new("kinds", true);
        let good = fx.clip("d/h.mp4", true);
        std::fs::write(fx.share("d/bad.mp4"), vec![7u8; 4096]).unwrap();
        let bad = fx.register("d/bad.mp4");
        let snap = fx.snapshot();
        let (e, batch) = (fx.epoch(), fx.batch());
        let slot = fx.dir.join("w0");
        let cx = fx.cx(&e, Mode::Live, Some(batch), &slot);
        assert_eq!(process_clip(&cx, &good).state, "hevc");
        let r = process_clip(&cx, &bad);
        assert!(matches!(r.state, "bad" | "error"), "{}", r.state);
        assert_eq!(fx.snapshot(), snap);
    }

    #[test]
    fn an_unwritable_quarantine_leaves_the_original_in_place() {
        need_tools!();
        let fx = Fx::new("rw", true);
        let clip = fx.clip("d/a.mp4", false);
        // the quarantine folder cannot be made: a file stands in its place (no write right there)
        std::fs::write(fx.dir.join("share").join(&fx.cfg.archive.quarantine), b"x").unwrap();
        let snap = fx.snapshot();
        let e = fx.epoch();
        let r = process_clip(&fx.cx(&e, Mode::Live, Some(1), &fx.dir.join("w0")), &clip);
        assert_eq!(r.state, "error");
        assert_eq!(fx.snapshot(), snap);
        assert!(fx.leftovers().is_empty());
        assert_ne!(fx.journal("d/a.mp4").map(|j| j.0), Some("swapping".into()));
        let items: i64 = fx.conn.query_row("SELECT count(*) FROM quarantine_items", [], |r| r.get(0)).unwrap();
        assert_eq!(items, 0);
    }

    fn crash(fx: &Fx, point: &'static str) -> (QClip, EpochRange, i64) {
        let clip = fx.clip("d/a.mp4", false);
        let (e, batch) = (fx.epoch(), fx.batch());
        CRASH.with(|c| *c.borrow_mut() = Some(point));
        let r = process_clip(&fx.cx(&e, Mode::Live, Some(batch), &fx.dir.join("w0")), &clip);
        CRASH.with(|c| *c.borrow_mut() = None);
        assert_eq!(r.state, "aborted", "{}", r.err);
        (clip, e, batch)
    }

    #[test]
    fn a_crash_after_the_upload_loses_nothing_and_the_rerun_finishes() {
        need_tools!();
        let fx = Fx::new("crash1", true);
        let (clip, e, batch) = crash(&fx, "after_upload");
        assert_eq!(fx.leftovers().len(), 1);
        assert_eq!(std::fs::metadata(fx.share("d/a.mp4")).unwrap().len() as i64, clip.size);
        assert_eq!(recover(&fx.conn, &fx.cfg).unwrap(), (0, 0));
        // the clip is still in the queue; the re-run replaces the stale temp file
        assert_eq!(queue(&fx.conn, &fx.cfg, &e, false, None).unwrap().len(), 1);
        let r = process_clip(&fx.cx(&e, Mode::Live, Some(batch), &fx.dir.join("w0")), &clip);
        assert_eq!(r.state, "done", "{}", r.err);
        assert!(fx.leftovers().is_empty());
    }

    #[test]
    fn a_crash_after_the_journal_row_is_undone_by_recovery() {
        need_tools!();
        let fx = Fx::new("crash2", true);
        let (clip, e, batch) = crash(&fx, "after_journal");
        assert_eq!(fx.journal("d/a.mp4").unwrap().0, "swapping");
        // while a swap is unfinished the clip must not be taken again
        assert!(queue(&fx.conn, &fx.cfg, &e, false, None).unwrap().is_empty());
        assert_eq!(recover(&fx.conn, &fx.cfg).unwrap(), (0, 1));
        assert_eq!(std::fs::metadata(fx.share("d/a.mp4")).unwrap().len() as i64, clip.size);
        assert!(fx.leftovers().is_empty());
        assert!(fx.journal("d/a.mp4").is_none());
        let items: i64 = fx.conn.query_row("SELECT count(*) FROM quarantine_items", [], |r| r.get(0)).unwrap();
        assert_eq!(items, 0);
        let r = process_clip(&fx.cx(&e, Mode::Live, Some(batch), &fx.dir.join("w0")), &clip);
        assert_eq!(r.state, "done", "{}", r.err);
    }

    #[test]
    fn a_crash_after_the_quarantine_move_is_completed_by_recovery() {
        need_tools!();
        let fx = Fx::new("crash3", true);
        let (clip, _e, batch) = crash(&fx, "after_quarantine");
        assert!(!fx.share("d/a.mp4").exists());
        assert_eq!(recover(&fx.conn, &fx.cfg).unwrap(), (1, 0));
        let p = probe(&fx.cfg, &fx.share("d/a.mp4"), &|| false).unwrap();
        assert_eq!(p.vcodec, "hevc");
        assert!(fx.leftovers().is_empty());
        assert_eq!(fx.journal("d/a.mp4").unwrap().0, "done");
        let q = quarantine::convert_batch_dir(&fx.cfg, "camA", batch).unwrap().join("d/a.mp4");
        assert_eq!(std::fs::metadata(q).unwrap().len() as i64, clip.size);
        let item: i64 = fx.conn.query_row("SELECT state FROM quarantine_items WHERE batch_id=?1", [batch], |r| r.get(0)).unwrap();
        assert_eq!(item, 1);
    }

    #[test]
    fn a_crash_after_the_move_with_the_new_file_lost_brings_the_original_back() {
        need_tools!();
        let fx = Fx::new("crash4", true);
        let (clip, ..) = crash(&fx, "after_quarantine");
        for f in fx.leftovers() {
            std::fs::remove_file(f).unwrap();
        }
        assert_eq!(recover(&fx.conn, &fx.cfg).unwrap(), (0, 1));
        assert_eq!(std::fs::metadata(fx.share("d/a.mp4")).unwrap().len() as i64, clip.size);
        assert_eq!(fx.journal("d/a.mp4").unwrap().0, "error");
    }

    #[test]
    fn restoring_a_converted_clip_removes_the_new_file_first() {
        need_tools!();
        let fx = Fx::new("restore", true);
        let clip = fx.clip("d/a.mp4", false);
        let (e, batch) = (fx.epoch(), fx.batch());
        let r = process_clip(&fx.cx(&e, Mode::Live, Some(batch), &fx.dir.join("w0")), &clip);
        assert_eq!(r.state, "done");
        // a foreign file in its place is never removed
        let keep = std::fs::read(fx.share("d/a.mp4")).unwrap();
        std::fs::write(fx.share("d/a.mp4"), b"someone else's file").unwrap();
        assert!(before_restore(&fx.conn, &fx.cfg, 1, "d/a.mp4", false).is_err());
        assert_eq!(std::fs::read(fx.share("d/a.mp4")).unwrap(), b"someone else's file");
        std::fs::write(fx.share("d/a.mp4"), keep).unwrap();
        // dry: nothing removed
        before_restore(&fx.conn, &fx.cfg, 1, "d/a.mp4", true).unwrap();
        assert!(fx.share("d/a.mp4").exists());
        before_restore(&fx.conn, &fx.cfg, 1, "d/a.mp4", false).unwrap();
        assert!(!fx.share("d/a.mp4").exists());
        after_restore(&fx.conn, 1, "d/a.mp4", clip.size);
        assert_eq!(fx.journal("d/a.mp4").unwrap().0, "restored");
        let size: i64 = fx.conn.query_row("SELECT size FROM files WHERE camera_id=1 AND path='d/a.mp4'", [], |r| r.get(0)).unwrap();
        assert_eq!(size, clip.size);
    }

    #[test]
    fn the_old_journal_counts_as_done_and_ours_can_be_written_back() {
        let fx = Fx::new("journal", true);
        let a = {
            std::fs::write(fx.share("d/a.mp4"), vec![1u8; 5000]).unwrap();
            fx.register("d/a.mp4")
        };
        let b = {
            std::fs::write(fx.share("d/b.mp4"), vec![2u8; 6000]).unwrap();
            fx.register("d/b.mp4")
        };
        // the old converter's journal: `a` was converted (the file on the share is the NEW one: its size is new_size)
        let jdir = fx.dir.join("share/_h265-journal");
        std::fs::create_dir_all(&jdir).unwrap();
        {
            let old = Connection::open(jdir.join("convert.sqlite")).unwrap();
            old.execute_batch("create table files(cam text, path text, size int, mtime int, state text, new_path text, new_size int, saving real, attempts int default 0, err text, ts real, primary key(cam, path))").unwrap();
            old.execute("INSERT INTO files VALUES('camA','d/a.mp4',9000,?1,'done','d/a.mp4',?2,0.4,0,NULL,1.0)", params![MTIME, a.size]).unwrap();
            old.execute("INSERT INTO files VALUES('camA','d/b.mp4',?1,?2,'hevc',NULL,NULL,NULL,0,NULL,1.0)", params![b.size, MTIME]).unwrap();
            old.execute("INSERT INTO files VALUES('nope','x.mp4',1,1,'done',NULL,NULL,NULL,0,NULL,1.0)", []).unwrap();
        }
        let rep = import_legacy(&fx.conn, &fx.cfg, false).unwrap();
        assert_eq!(rep["imported"], 2);
        assert_eq!(rep["skipped_unknown_camera"], 1);
        assert!(queue(&fx.conn, &fx.cfg, &fx.epoch(), false, None).unwrap().is_empty());
        // a second import changes nothing
        assert_eq!(import_legacy(&fx.conn, &fx.cfg, false).unwrap()["imported"], 0);
        // a file that changed since is not "done" any more
        fx.conn.execute("UPDATE files SET size=size+1 WHERE path='d/b.mp4'", []).unwrap();
        assert_eq!(queue(&fx.conn, &fx.cfg, &fx.epoch(), false, None).unwrap().len(), 1);
        // write back in the old format, the old file is kept once
        let n = export_journal(&fx.conn, &fx.cfg).unwrap();
        assert_eq!(n, 2);
        assert!(jdir.join("convert.legacy.sqlite").exists());
        let again = Connection::open_with_flags(jdir.join("convert.sqlite"), OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
        let st: String = again.query_row("SELECT state FROM files WHERE cam='camA' AND path='d/a.mp4'", [], |r| r.get(0)).unwrap();
        assert_eq!(st, "done");
    }

    #[test]
    fn the_queue_skips_junk_pending_deletion_and_takes_only_new_days() {
        let fx = Fx::new("queue", false);
        std::fs::write(fx.share("d/a.mp4"), vec![1u8; 5000]).unwrap();
        std::fs::write(fx.share("d/b.mp4"), vec![1u8; 5000]).unwrap();
        fx.register("d/a.mp4");
        fx.register("d/b.mp4");
        fx.conn.execute("UPDATE files SET ts=ts+86400 WHERE path='d/b.mp4'", []).unwrap();
        fx.conn.execute("INSERT INTO rollup(camera_id,day,hour,clips,bytes) VALUES(1,?1,0,1,5000)", [DAY + 1]).unwrap();
        let e = fx.epoch();
        assert_eq!(queue(&fx.conn, &fx.cfg, &e, false, None).unwrap().len(), 2);
        // from a later day on: only the newer clip
        let q = queue(&fx.conn, &fx.cfg, &e, false, Some(DAY + 1)).unwrap();
        assert_eq!(q.iter().map(|c| c.path.as_str()).collect::<Vec<_>>(), vec!["d/b.mp4"]);
        // proposed for deletion and not decided: not re-encoded (the cleanup comes first)
        fx.conn
            .execute(
                "INSERT INTO blocks(id,camera_id,epoch_id,role,kind,t0,t1,clips,bytes,reason,params,method,created,status) VALUES(1,1,1,'garden','static',0,1,1,5000,'','{}','',0,'new')",
                [],
            )
            .unwrap();
        fx.conn.execute("INSERT INTO block_clips(block_id,camera_id,path,ts,size,keep) VALUES(1,1,'d/a.mp4',0,5000,0)", []).unwrap();
        let q = queue(&fx.conn, &fx.cfg, &e, false, None).unwrap();
        assert_eq!(q.iter().map(|c| c.path.as_str()).collect::<Vec<_>>(), vec!["d/b.mp4"]);
        assert_eq!(junk_pending(&fx.conn, &e).unwrap().0, 1);
        // a kept clip of the same block stays in the queue
        fx.conn.execute("UPDATE block_clips SET keep=1", []).unwrap();
        assert_eq!(queue(&fx.conn, &fx.cfg, &e, false, None).unwrap().len(), 2);
        // too small clips are not worth it
        assert!(queue(&fx.conn, &Config { convert: crate::config::Convert { min_size_kib: 64, ..fx.cfg.convert.clone() }, ..fx.cfg.clone() }, &e, false, None).unwrap().is_empty());
    }

    #[test]
    fn the_forecast_comes_from_the_trial_and_follows_the_quality() {
        let fx = Fx::new("forecast", false);
        fx.conn.execute("INSERT INTO rollup(camera_id,day,hour,clips,bytes) VALUES(1,?1,0,1,10)", [DAY]).unwrap();
        let e = fx.epoch();
        assert!(forecast(&fx.conn, &fx.cfg, &e, 100, 1_000_000).unwrap().is_null());
        let h = e.q.hash();
        for (state, size, new) in [("ok", 1000i64, Some(400i64)), ("ok", 1000, Some(600)), ("hevc", 1000, None), ("kept", 1000, Some(990))] {
            fx.conn
                .execute("INSERT INTO convert_trials(epoch_id,camera_id,path,qhash,state,size,new_size,secs,at) VALUES(1,1,?1,?2,?3,?4,?5,2.0,0)", params![format!("p{size}{state}{new:?}"), h, state, size, new])
                .unwrap();
        }
        let f = forecast(&fx.conn, &fx.cfg, &e, 100, 1_000_000).unwrap();
        assert_eq!(f["source"], "trial");
        assert_eq!(f["n"], 4);
        // half of the bytes were converted at 0.5; the rest stays as it is
        let ratio = f["ratio"].as_f64().unwrap();
        assert!((ratio - 0.75).abs() < 0.2, "{ratio}");
        assert!(f["saved_bytes"].as_f64().unwrap() > 0.0);
        // another quality: the old trial says nothing about it
        fx.conn.execute("UPDATE epochs SET convert='{\"enabled\":true,\"crf\":33}'", []).unwrap();
        assert!(forecast(&fx.conn, &fx.cfg, &fx.epoch(), 100, 1_000_000).unwrap().is_null());
    }

    #[test]
    fn a_whole_live_run_replaces_the_good_clip_and_marks_the_broken_one() {
        need_tools!();
        let fx = Fx::new("run", true);
        fx.clip("d/a.mp4", false);
        std::fs::write(fx.share("d/bad.mp4"), vec![7u8; 4096]).unwrap();
        fx.register("d/bad.mp4");
        // `run_blocking` opens the DB by path: the fixture's connection is closed first
        let (cfg, dbp) = (fx.cfg.clone(), PathBuf::from(&fx.cfg.storage.db));
        run_blocking(&cfg, &dbp, ConvOpts::default()).unwrap();
        assert_eq!(fx.journal("d/a.mp4").unwrap().0, "done");
        assert!(matches!(fx.journal("d/bad.mp4").unwrap().0.as_str(), "bad" | "error"));
        assert_eq!(probe(&fx.cfg, &fx.share("d/a.mp4"), &|| false).unwrap().vcodec, "hevc");
        assert!(fx.leftovers().is_empty());
        // the batch is closed, the manifest and the copy of the journal are on the share
        let (state, moved): (String, i64) = fx.conn.query_row("SELECT state,moved FROM quarantine_batches WHERE kind='convert'", [], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        assert_eq!((state.as_str(), moved), ("done", 1));
        assert!(fx.dir.join("share/_h265-journal/convert.sqlite").exists());
        // nothing is left to do
        run_blocking(&cfg, &dbp, ConvOpts::default()).unwrap_or(());
        assert_eq!(queue(&fx.conn, &fx.cfg, &fx.epoch(), false, None).unwrap().iter().filter(|c| c.path == "d/a.mp4").count(), 0);
    }

    #[test]
    fn a_trial_writes_pictures_and_numbers_but_no_journal() {
        need_tools!();
        let fx = Fx::new("trial", false);
        fx.clip("d/a.mp4", false);
        let snap = fx.snapshot();
        let (cfg, dbp) = (fx.cfg.clone(), PathBuf::from(&fx.cfg.storage.db));
        run_blocking(&cfg, &dbp, ConvOpts { epochs: Some(vec![1]), limit: Some(3), trial: true, since: None }).unwrap();
        assert_eq!(fx.snapshot(), snap);
        let (state, img): (String, Option<String>) = fx.conn.query_row("SELECT state,img FROM convert_trials", [], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        assert_eq!(state, "ok");
        let key = img.expect("pictures");
        let dir = fx.dir.join("cache/convert/trial/1");
        assert!(dir.join(format!("{key}_a.jpg")).exists() && dir.join(format!("{key}_b.jpg")).exists());
        let journal: i64 = fx.conn.query_row("SELECT count(*) FROM convert_files", [], |r| r.get(0)).unwrap();
        assert_eq!(journal, 0);
        // the same trial is not repeated for the same quality
        run_blocking(&cfg, &dbp, ConvOpts { epochs: Some(vec![1]), limit: Some(3), trial: true, since: None }).unwrap();
        let n: i64 = fx.conn.query_row("SELECT count(*) FROM convert_trials", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 1);
    }
}
