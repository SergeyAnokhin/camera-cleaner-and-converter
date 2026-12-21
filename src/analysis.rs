//! Stages `profile` and `motion` (docs/design.md §4, steps 3 and 4). READ ONLY on the share.
//!
//! * `profile` — per epoch with a role: noise masks. The epoch is cut into windows (a few
//!   weeks, sliding); each window samples ~150 clips spread over its time, notes which
//!   cells of the picture keep moving (leaves, glare), separately for day and night
//!   (decided from the picture itself). Also brightness and typical clip length.
//! * `motion` — per clip: how much changes outside the mask, where, flashes (see motion.rs).
//!   Resumable: a row is written after every clip; a clip whose ffmpeg run fails three
//!   times is marked `bad` and does not hold the others up. Every row carries the method
//!   version and a hash of everything the result depends on (parameters, zones, masks).

use crate::config::Config;
use crate::indexer::DENSE_CLIPS;
use crate::motion::{self, analyze_file_opts, AnErr, Chooser, MaskAcc, Metrics, Params, Selected, Zones, FH, FW, GH, GW, MH, MW};
use crate::profiles;
use crate::providers::b64;
use crate::stage::{crop_rgb, share_alive, shrink_rgb, wait_for_share, LiveShot, LiveZoom, StageJob, Unit, SHOT_H, SHOT_W};
use crate::{db, sys};
use rusqlite::{params, Connection};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Time per clip when nothing has been measured yet (seconds, one worker).
pub const DEFAULT_CLIP_SECS: f64 = 1.5;
/// Clips below this size are broken stubs: not sampled for masks.
const MIN_SAMPLE_BYTES: i64 = 20 * 1024;
/// The windows of an epoch: at most this many, so a long epoch does not cost thousands of clips.
const MAX_WINDOWS: i64 = 60;

#[derive(Clone, Debug)]
pub struct EpochInfo {
    pub id: i64,
    pub camera_id: i64,
    pub camera: String,
    pub name: String,
    pub role: String,
    pub zones: String,
    pub start: i64,
    pub end: i64,
    /// The epoch's own thresholds (stage M5) and their version.
    pub method: crate::method::Method,
    pub mver: i64,
    /// Last day the PROFILE (noise masks) was built for. The epoch of a camera that is still
    /// recording grows every month, but its masks and all results hashed with them must not
    /// change by themselves: new days use the nearest window. Refreshed only by the "Профиль" button.
    pub pend: i64,
    /// Stages that look at clips (motion, detector, AI) start from this day: the monthly mode
    /// narrows it to the new clips. Equals `start` normally.
    pub from_day: i64,
}

impl EpochInfo {
    pub fn label(&self) -> String {
        let n = if self.name.is_empty() { format!("эпоха {}", self.start) } else { self.name.clone() };
        format!("{} · {}", self.camera, n)
    }
    pub fn ts_range(&self) -> (i64, i64) {
        (self.from_day.max(self.start) * 86400, (self.end + 1) * 86400)
    }
}

/// The profile end an epoch is pinned to: what the user's last "Профиль" run chose, else the end of
/// the windows already built, else the epoch's real end.
fn pinned_end(conn: &Connection, id: i64, start: i64, end: i64) -> i64 {
    let pinned = db::kv_get(conn, &format!("prof_end:{id}")).and_then(|s| s.parse::<i64>().ok()).or_else(|| {
        conn.query_row("SELECT max(day_to) FROM masks WHERE epoch_id=?1", [id], |r| r.get::<_, Option<i64>>(0)).ok().flatten()
    });
    pinned.map(|p| p.clamp(start, end)).unwrap_or(end)
}

/// Epochs narrowed to clips of `since` (camera id -> first day) and later; epochs of other cameras
/// and epochs that end before the day are dropped.
pub fn narrow_since(epochs: Vec<EpochInfo>, since: &std::collections::HashMap<i64, i64>) -> Vec<EpochInfo> {
    epochs
        .into_iter()
        .filter_map(|mut e| {
            let d = *since.get(&e.camera_id)?;
            if e.end < d {
                return None;
            }
            e.from_day = d.max(e.start);
            Some(e)
        })
        .collect()
}

/// The method does not look at the video of a test epoch at all: the whole epoch is one block.
pub fn needs_analysis(role: &str) -> bool {
    role != "test"
}

/// Epochs the user gave a role (the only ones the pipeline works on), with their day ranges.
pub fn role_epochs(conn: &Connection, only: Option<&[i64]>) -> rusqlite::Result<Vec<EpochInfo>> {
    let cams: Vec<(i64, String)> = conn
        .prepare("SELECT DISTINCT c.id, c.name FROM cameras c JOIN epochs e ON e.camera_id=c.id WHERE e.role<>'' ORDER BY c.name")?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<Result<_, _>>()?;
    let mut out = Vec::new();
    for (cid, cname) in cams {
        let Some((first, last)) = profiles::span(conn, cid)? else { continue };
        let rows = profiles::load_epochs(conn, cid)?;
        for (i, e) in rows.iter().enumerate() {
            if e.role.is_empty() || only.is_some_and(|ids| !ids.contains(&e.id)) {
                continue;
            }
            let start = if i == 0 { first.min(e.start_day) } else { e.start_day };
            let end = rows.get(i + 1).map(|n| n.start_day - 1).unwrap_or(last);
            out.push(EpochInfo {
                id: e.id,
                camera_id: cid,
                camera: cname.clone(),
                name: e.name.clone(),
                role: e.role.clone(),
                zones: e.zones.clone(),
                start,
                end,
                method: crate::method::Method::parse(&e.method),
                mver: e.method_ver,
                pend: pinned_end(conn, e.id, start, end),
                from_day: start,
            });
        }
    }
    Ok(out)
}

// ---------------------------------------------------------------- windows and hashes

#[derive(Clone, Debug, PartialEq)]
pub struct Win {
    /// Clips of these days (inclusive) use this window's mask.
    pub from: i64,
    pub to: i64,
    /// Days the sample is drawn from (wider than the core: the window slides).
    pub s0: i64,
    pub s1: i64,
}

pub fn windows(start: i64, end: i64, p: &Params) -> Vec<Win> {
    let span = (end - start + 1).max(1);
    let step = (((span + MAX_WINDOWS - 1) / MAX_WINDOWS + 6) / 7 * 7).max(14);
    let pad = ((p.win_days - step) / 2).max(0);
    let mut out = Vec::new();
    let mut from = start;
    while from <= end {
        let mut to = (from + step - 1).min(end);
        if end - to < step / 2 {
            to = end; // do not leave a sliver at the end
        }
        out.push(Win { from, to, s0: (from - pad).max(start), s1: (to + pad).min(end) });
        from = to + 1;
    }
    out
}

/// Hash the profile of an epoch depends on: method, parameters and the epoch's span.
pub fn profile_hash(p: &Params, e: &EpochInfo) -> String {
    db::fnv_hex(&[p.profile_text().as_bytes(), &e.start.to_le_bytes(), &e.pend.to_le_bytes()])
}

fn masks_digest(rows: &[MaskRow]) -> String {
    let mut parts: Vec<Vec<u8>> = Vec::new();
    for r in rows {
        parts.push([r.phase.to_le_bytes().as_slice(), &r.from.to_le_bytes(), &r.to.to_le_bytes(), &r.freq].concat());
    }
    let refs: Vec<&[u8]> = parts.iter().map(|v| v.as_slice()).collect();
    db::fnv_hex(&refs)
}

/// Hash every motion row of an epoch carries: when it changes, the old rows are stale.
pub fn motion_hash(p: &Params, zones: &str, digest: &str) -> String {
    db::fnv_hex(&[p.text().as_bytes(), zones.as_bytes(), digest.as_bytes()])
}

/// The hash motion rows of this epoch must carry to count as current (cheap: no pixel work).
pub fn current_hash(conn: &Connection, p: &Params, e: &EpochInfo) -> rusqlite::Result<String> {
    let mut st = conn.prepare("SELECT phase,day_from,day_to,freq FROM masks WHERE epoch_id=?1 AND hash=?2 AND phase<2 ORDER BY phase,day_from")?;
    let rows: Vec<MaskRow> = st
        .query_map(params![e.id, profile_hash(p, e)], |r| Ok(MaskRow { phase: r.get::<_, i64>(0)? as u8, from: r.get(1)?, to: r.get(2)?, freq: r.get(3)? }))?
        .collect::<Result<_, _>>()?;
    let used: Vec<MaskRow> = rows.into_iter().filter(|r| r.freq.len() == MW * MH).collect();
    Ok(motion_hash(p, &e.zones, &masks_digest(&used)))
}

pub struct MaskRow {
    pub phase: u8,
    pub from: i64,
    pub to: i64,
    pub freq: Vec<u8>,
}

/// Ready-to-use pixel selections of one epoch: a mask per window and phase.
pub struct EpochCtx {
    pub hash: String,
    pub has_profile: bool,
    pub windows_done: usize,
    base: Arc<Selected>,
    wins: Vec<(u8, i64, i64, Arc<Selected>)>,
    pub cover_day: Option<f32>,
    pub cover_night: Option<f32>,
}

impl EpochCtx {
    pub fn load(conn: &Connection, p: &Params, e: &EpochInfo) -> rusqlite::Result<EpochCtx> {
        let ph = profile_hash(p, e);
        let mut st = conn.prepare("SELECT phase,day_from,day_to,freq FROM masks WHERE epoch_id=?1 AND hash=?2 ORDER BY phase,day_from")?;
        let all: Vec<MaskRow> = st
            .query_map(params![e.id, ph], |r| Ok(MaskRow { phase: r.get::<_, i64>(0)? as u8, from: r.get(1)?, to: r.get(2)?, freq: r.get(3)? }))?
            .collect::<Result<_, _>>()?;
        let rows: Vec<&MaskRow> = all.iter().filter(|r| r.phase < 2 && r.freq.len() == MW * MH).collect();
        let used: Vec<MaskRow> = rows.iter().map(|r| MaskRow { phase: r.phase, from: r.from, to: r.to, freq: r.freq.clone() }).collect();
        let zones = motion::rasterize_zones(&e.zones);
        let base = Arc::new(Selected::build(None, &zones));
        let mut wins = Vec::new();
        let (mut cd, mut nd, mut cn, mut nn) = (0f32, 0, 0f32, 0);
        for r in &used {
            let mask = motion::mask_from_freq(&r.freq, p);
            let sel = Selected::build(Some(&mask), &zones);
            if r.phase == 0 {
                cd += sel.cover;
                nd += 1;
            } else {
                cn += sel.cover;
                nn += 1;
            }
            wins.push((r.phase, r.from, r.to, Arc::new(sel)));
        }
        Ok(EpochCtx {
            hash: motion_hash(p, &e.zones, &masks_digest(&used)),
            has_profile: !all.is_empty(),
            windows_done: all.iter().filter(|r| r.phase == 2).count(),
            base,
            wins,
            cover_day: (nd > 0).then(|| cd / nd as f32),
            cover_night: (nn > 0).then(|| cn / nn as f32),
        })
    }

    /// The mask for a clip of `day` in `phase`: the window that contains the day, else the
    /// nearest one of the same phase, else the nearest of the other; without masks, zones only.
    pub fn choose(&self, day: i64, phase: u8) -> Arc<Selected> {
        let dist = |from: i64, to: i64| if day < from { from - day } else if day > to { day - to } else { 0 };
        for ph in [phase, 1 - phase] {
            if let Some((_, _, _, sel)) = self.wins.iter().filter(|w| w.0 == ph).min_by_key(|w| dist(w.1, w.2)) {
                return sel.clone();
            }
        }
        self.base.clone()
    }
}

// ---------------------------------------------------------------- profile stage

pub fn clip_secs(conn: &Connection, key: &str) -> f64 {
    db::kv_get(conn, key).and_then(|s| s.parse().ok()).filter(|v: &f64| *v > 0.0).unwrap_or(DEFAULT_CLIP_SECS)
}

/// Clips sampled for one window: evenly spread over its time (so every hour of the day is
/// represented), broken stubs left out.
pub fn sample_window(conn: &Connection, e: &EpochInfo, w: &Win, p: &Params) -> rusqlite::Result<Vec<(String, i64)>> {
    let mut st = conn.prepare_cached("SELECT path,ts FROM files WHERE camera_id=?1 AND missing=0 AND ts>=?2 AND ts<?3 AND size>=?4 ORDER BY ts")?;
    let all: Vec<(String, i64)> = st.query_map(params![e.camera_id, w.s0 * 86400, (w.s1 + 1) * 86400, MIN_SAMPLE_BYTES], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<Result<_, _>>()?;
    let n = all.len();
    let k = n.min(p.sample_clips);
    Ok((0..k).map(|i| all[i * n / k].clone()).collect())
}

struct ProfTask {
    unit: usize,
    win: usize,
    path: String,
}

struct WinState {
    acc: Mutex<MaskAcc>,
    remaining: AtomicUsize,
    sampled: usize,
    epoch_idx: usize,
}

pub fn start_profile(job: Arc<StageJob>, cfg: Config, db_path: PathBuf, epoch_ids: Option<Vec<i64>>) -> Result<(), String> {
    check_ready(&cfg)?;
    let conn = db::open(&db_path).map_err(|e| e.to_string())?;
    let p = Params::default();
    let mut epochs: Vec<EpochInfo> = role_epochs(&conn, epoch_ids.as_deref()).map_err(|e| e.to_string())?.into_iter().filter(|e| needs_analysis(&e.role)).collect();
    if epochs.is_empty() {
        return Err("Нет эпох с ролью (кроме «Тест»): выберите роли на экране «Эпохи»".into());
    }
    // The button refreshes the profile up to today: the pin moves to the epoch's real end.
    for e in epochs.iter_mut() {
        e.pend = e.end;
        db::kv_set(&conn, &format!("prof_end:{}", e.id), &e.end.to_string()).map_err(|x| x.to_string())?;
    }
    // The hottest epochs (most bytes in dense hours) go first.
    let mut heat: Vec<(i64, i64)> = Vec::new();
    for e in &epochs {
        let b: i64 = conn
            .query_row("SELECT coalesce(sum(bytes),0) FROM rollup WHERE camera_id=?1 AND day BETWEEN ?2 AND ?3 AND clips>=?4", params![e.camera_id, e.start, e.end, DENSE_CLIPS], |r| r.get(0))
            .map_err(|x| x.to_string())?;
        heat.push((e.id, b));
    }
    epochs.sort_by_key(|e| std::cmp::Reverse(heat.iter().find(|h| h.0 == e.id).map(|h| h.1).unwrap_or(0)));
    let units: Vec<Unit> = epochs.iter().map(|e| Unit { name: e.label(), id: e.id, state: "queued".into(), ..Default::default() }).collect();
    job.begin("profile", cfg.resources.workers.clamp(1, 8), 0, units)?;
    std::thread::spawn(move || {
        if cfg.resources.prevent_sleep {
            sys::keep_awake(true);
        }
        let r = run_profile(&job, &cfg, &db_path, &p, &epochs);
        sys::keep_awake(false);
        job.end(r);
    });
    Ok(())
}

pub(crate) fn check_ready(cfg: &Config) -> Result<(), String> {
    if cfg.archive.root.trim().is_empty() {
        return Err("Не задан путь к архиву (Настройки)".into());
    }
    crate::epochs::check_ffmpeg(cfg)?;
    Ok(())
}

fn run_profile(job: &Arc<StageJob>, cfg: &Config, db_path: &Path, p: &Params, epochs: &[EpochInfo]) -> Result<(), String> {
    let conn = db::open(db_path).map_err(|e| e.to_string())?;
    let e2s = |x: rusqlite::Error| x.to_string();
    conn.execute("INSERT INTO runs(kind,started,state) VALUES('profile',?1,'running')", [db::now()]).map_err(e2s)?;
    let run_id = conn.last_insert_rowid();
    let root = PathBuf::from(&cfg.archive.root);

    // Plan: which windows still need a sample. Total work is known before the first clip.
    struct Plan {
        wins: Vec<Win>,
        todo: Vec<usize>,
        hash: String,
        samples: Vec<Vec<String>>,
    }
    let mut plans = Vec::new();
    let mut total = 0u64;
    for (ui, e) in epochs.iter().enumerate() {
        let hash = profile_hash(p, e);
        conn.execute("DELETE FROM masks WHERE epoch_id=?1 AND hash<>?2", params![e.id, hash]).map_err(e2s)?;
        let wins = windows(e.start, e.pend, p);
        let done: Vec<(i64, i64)> = conn
            .prepare("SELECT day_from,day_to FROM masks WHERE epoch_id=?1 AND phase=2 AND hash=?2")
            .and_then(|mut s| s.query_map(params![e.id, hash], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<Result<_, _>>())
            .map_err(e2s)?;
        let mut todo = Vec::new();
        let mut samples = Vec::new();
        let mut n = 0u64;
        for (wi, w) in wins.iter().enumerate() {
            if done.contains(&(w.from, w.to)) {
                samples.push(Vec::new());
                continue;
            }
            let s: Vec<String> = sample_window(&conn, e, w, p).map_err(e2s)?.into_iter().map(|x| x.0).collect();
            n += s.len() as u64;
            todo.push(wi);
            samples.push(s);
        }
        total += n;
        job.unit(ui, |u| {
            u.total = n;
            if n == 0 {
                u.state = "done".into();
                u.message = "профиль уже построен".into();
            }
        });
        plans.push(Plan { wins, todo, hash, samples });
    }
    job.add_todo(total);

    let ffmpeg = cfg.tools.ffmpeg.clone();
    for (ui, e) in epochs.iter().enumerate() {
        if job.cancelled() {
            break;
        }
        let plan = &plans[ui];
        if plan.todo.is_empty() {
            continue;
        }
        let mut tasks = Vec::new();
        let mut states: Vec<Option<WinState>> = (0..plan.wins.len()).map(|_| None).collect();
        for &wi in &plan.todo {
            let s = &plan.samples[wi];
            states[wi] = Some(WinState { acc: Mutex::new(MaskAcc::default()), remaining: AtomicUsize::new(s.len()), sampled: s.len(), epoch_idx: ui });
            for path in s {
                tasks.push(ProfTask { unit: ui, win: wi, path: path.clone() });
            }
        }
        // A window without any sample is recorded as done straight away (an epoch without usable clips).
        for &wi in &plan.todo {
            if plan.samples[wi].is_empty() {
                write_window(&conn, e, &plan.wins[wi], &plan.hash, &MaskAcc::default(), 0, p).map_err(e2s)?;
            }
        }
        job.unit(ui, |u| u.state = "working".into());
        let next = AtomicUsize::new(0);
        let open: Arc<Selected> = Arc::new(Selected::build(None, &Zones::default()));
        std::thread::scope(|s| {
            for _ in 0..job.snapshot().workers.max(1) {
                s.spawn(|| {
                    let Ok(conn) = db::open(db_path) else { return };
                    let choose = |_: u8| open.clone();
                    loop {
                        if !job.wait_while_paused(&|| false) {
                            return;
                        }
                        let i = next.fetch_add(1, Ordering::SeqCst);
                        if i >= tasks.len() || job.cancelled() {
                            return;
                        }
                        let t = &tasks[i];
                        let clip = root.join(&e.camera).join(&t.path);
                        let t0 = Instant::now();
                        let res = analyze_with_share_wait(job, &root, &ffmpeg, &clip, p, &choose, true);
                        let st = states[t.win].as_ref().expect("window state");
                        match res {
                            Err(AnErr::Cancelled) => return,
                            Err(AnErr::Failed(msg)) => job.tick(t.unit, false, Some(format!("{}: {msg}", t.path))),
                            Ok(m) => {
                                st.acc.lock().unwrap().add(&m);
                                live_clip(job, e, &t.path, 0, &m, "profile", None, None);
                                job.timed(t0.elapsed().as_micros() as u64);
                                job.tick(t.unit, true, None);
                            }
                        }
                        if st.remaining.fetch_sub(1, Ordering::SeqCst) == 1 {
                            let acc = st.acc.lock().unwrap();
                            if let Err(err) = write_window(&conn, &epochs[st.epoch_idx], &plan.wins[t.win], &plan.hash, &acc, st.sampled, p) {
                                job.unit(t.unit, |u| u.message = format!("база данных: {err}"));
                            }
                        }
                    }
                });
            }
        });
        let stopped = job.cancelled();
        job.unit(ui, |u| u.state = if stopped { "stopped".into() } else { "done".into() });
    }

    let snap = job.snapshot();
    if snap.unit_secs > 0.0 && job.snapshot().done >= 20 {
        let _ = db::kv_set(&conn, "profile_clip_secs", &format!("{:.3}", snap.unit_secs));
    }
    let stopped = job.cancelled();
    conn.execute("UPDATE runs SET finished=?1, state=?2 WHERE id=?3", params![db::now(), if stopped { "stopped" } else { "done" }, run_id]).map_err(e2s)?;
    Ok(())
}

fn write_window(conn: &Connection, e: &EpochInfo, w: &Win, hash: &str, acc: &MaskAcc, sampled: usize, p: &Params) -> rusqlite::Result<()> {
    let now = db::now();
    for phase in 0..2usize {
        if let Some(pm) = acc.finish(phase, p.min_phase_clips) {
            conn.execute(
                "INSERT OR REPLACE INTO masks(epoch_id,phase,day_from,day_to,clips,freq,bright,dur,hash,at) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)",
                params![e.id, phase as i64, w.from, w.to, pm.clips, pm.freq, pm.bright, pm.dur, hash, now],
            )?;
        }
    }
    // The marker: this window has been sampled (even if too few clips of a phase were found).
    conn.execute(
        "INSERT OR REPLACE INTO masks(epoch_id,phase,day_from,day_to,clips,freq,bright,dur,hash,at) VALUES(?1,2,?2,?3,?4,x'',NULL,NULL,?5,?6)",
        params![e.id, w.from, w.to, sampled as i64, hash, now],
    )?;
    Ok(())
}

/// One analysis with the share watched: when ffmpeg fails and the share is gone, wait for it
/// and retry the same clip (not the clip's fault). Gives up after `attempts` real failures.
fn analyze_with_share_wait(job: &StageJob, root: &Path, ffmpeg: &str, clip: &Path, p: &Params, choose: Chooser, profile: bool) -> Result<Metrics, AnErr> {
    analyze_attempts(job, root, ffmpeg, clip, p, choose, profile, 1)
}

#[allow(clippy::too_many_arguments)]
fn analyze_attempts(job: &StageJob, root: &Path, ffmpeg: &str, clip: &Path, p: &Params, choose: Chooser, profile: bool, attempts: u32) -> Result<Metrics, AnErr> {
    let mut failures = 0;
    // One picture per interval, and only for a viewer: the frame of the peak is copied out of this clip.
    let keep = job.live.want_frame();
    loop {
        match analyze_file_opts(ffmpeg, clip, p, choose, profile, keep, &|| job.cancelled()) {
            Ok(m) => return Ok(m),
            Err(AnErr::Cancelled) => return Err(AnErr::Cancelled),
            Err(AnErr::Failed(msg)) => {
                if !share_alive(root) {
                    if !wait_for_share(job, root) {
                        return Err(AnErr::Cancelled);
                    }
                    continue;
                }
                failures += 1;
                if failures >= attempts || !clip.exists() {
                    return Err(AnErr::Failed(msg));
                }
                std::thread::sleep(Duration::from_secs(2));
            }
        }
    }
}

// ---------------------------------------------------------------- live view

fn rd1(x: f32) -> String {
    format!("{x:.1}").replace('.', ",")
}

/// Short name of a clip for the ticker: the last two parts of its path.
pub(crate) fn clip_tail(path: &str) -> String {
    let mut parts: Vec<&str> = path.rsplit(['/', '\\']).take(2).collect();
    parts.reverse();
    parts.join("/")
}

/// 32x18 cells, how much of each is hidden by the noise mask (0..255).
fn cells_from_selected(sel: &Selected) -> Vec<u8> {
    let (cw, ch) = (FW / GW, FH / GH);
    let mut out = vec![0u8; GW * GH];
    for gy in 0..GH {
        for gx in 0..GW {
            let mut hidden = 0usize;
            for y in gy * ch..(gy + 1) * ch {
                for x in gx * cw..(gx + 1) * cw {
                    hidden += (sel.outside[y * FW + x] == 0) as usize;
                }
            }
            out[gy * GW + gx] = (hidden * 255 / (cw * ch)) as u8;
        }
    }
    out
}

/// 160x90 cells of 0/1 (kept moving) reduced to 32x18 (share of moving cells, 0..255).
fn cells_from_moving(cells: &[u8]) -> Vec<u8> {
    let mut out = vec![0u8; GW * GH];
    if cells.len() < MW * MH {
        return out;
    }
    let (bw, bh) = (MW / GW, MH / GH);
    for gy in 0..GH {
        for gx in 0..GW {
            let mut n = 0usize;
            for y in gy * bh..(gy + 1) * bh {
                for x in gx * bw..(gx + 1) * bw {
                    n += cells[y * MW + x] as usize;
                }
            }
            out[gy * GW + gx] = (n * 255 / (bw * bh)) as u8;
        }
    }
    out
}

/// Size of the magnified piece, in pixels of the 320x180 frame: shown 5 times larger.
const ZOOM_W: usize = 64;
const ZOOM_H: usize = 36;

/// Top-left corner of the piece to magnify: centred on the strongest changes of the peak pair
/// (cells within half of the strongest one, weighted), kept inside the frame. `None` = nothing changed.
fn zoom_origin(peak_map: &[u8]) -> Option<(usize, usize)> {
    let max = peak_map.iter().copied().max().unwrap_or(0);
    if max < 20 || peak_map.len() != GW * GH {
        return None;
    }
    let (cw, ch) = (FW / GW, FH / GH);
    let (mut sx, mut sy, mut sw) = (0f32, 0f32, 0f32);
    for (i, &v) in peak_map.iter().enumerate() {
        if v as u32 * 2 >= max as u32 {
            let w = v as f32;
            sx += w * (((i % GW) * cw) as f32 + cw as f32 / 2.0);
            sy += w * (((i / GW) * ch) as f32 + ch as f32 / 2.0);
            sw += w;
        }
    }
    let (cx, cy) = (sx / sw, sy / sw);
    let x0 = (cx - ZOOM_W as f32 / 2.0).round().clamp(0.0, (FW - ZOOM_W) as f32) as usize;
    let y0 = (cy - ZOOM_H as f32 / 2.0).round().clamp(0.0, (FH - ZOOM_H) as f32) as usize;
    Some((x0, y0))
}

/// What a finished clip adds to the live view: a ticker line always, a picture when one was copied.
///
/// `hi` = (ffmpeg, clip, frames per second of the analysis): where to cut the sharp zoom from. The cut is one short
/// ffmpeg run in its own thread, only for a clip with movement, only while somebody watches, only one at a time
/// (and at most one picture per 1.5 s anyway); if it is busy or fails, the small zoom made from the analysis frames stays.
fn live_clip(job: &Arc<StageJob>, e: &EpochInfo, path: &str, ts: i64, m: &Metrics, kind: &str, sel: Option<&Selected>, hi: Option<(&str, &Path, u32)>) {
    let moving = m.blob_max >= 0.01 || m.m_out_max >= 0.02;
    let night = m.phase == 1;
    let (cls, verdict, note) = if kind == "profile" {
        let n = m.moving_cells.iter().filter(|c| **c != 0).count();
        ("info", "ШУМ", format!("профиль: клеток шума {n}"))
    } else if m.pairs == 0 {
        ("info", "НЕТ КАДРОВ", "кадров для сравнения нет".to_string())
    } else if moving {
        ("motion", "ДВИЖЕНИЕ", format!("вне маски {} % кадра, пятно {} %, пик на {} с{}", rd1(m.m_out_max * 100.0), rd1(m.blob_max * 100.0), m.peak.round() as i64, if m.hit_pairs <= 1 { " (всплеск в одном кадре)" } else { "" }))
    } else {
        ("quiet", "ТИХО", format!("вне маски {} %", rd1(m.m_out_max * 100.0)))
    };
    let tags = format!("{}{}", if night { " 🌙" } else { "" }, if m.flashes > 0 { " ⚡" } else { "" });
    job.live.event(cls, format!("{} · {} · {note}{tags}", e.camera, clip_tail(path)));
    // A picture only for a clip that kept its frame, and when the screen's pace allows (calm clips are rarer).
    if m.shot.is_empty() || !job.live.take_slot(cls != "quiet") {
        return;
    }
    let mask = match (kind, sel) {
        ("profile", _) => cells_from_moving(&m.moving_cells),
        (_, Some(s)) => cells_from_selected(s),
        _ => vec![0u8; GW * GH],
    };
    let zoom = if cls == "motion" && m.shot_prev.len() == m.shot.len() { zoom_origin(&m.peak_map).map(|(x0, y0)| zoom_of(m, x0, y0)) } else { None };
    let shot = LiveShot {
        kind: kind.into(),
        camera: e.camera.clone(),
        epoch: e.label(),
        epoch_id: e.id,
        clip: path.into(),
        ts,
        w: SHOT_W as u32,
        h: SHOT_H as u32,
        img: b64(&shrink_rgb(&m.shot, FW, FH, SHOT_W, SHOT_H)),
        map: if kind == "profile" { String::new() } else { b64(&m.peak_map) },
        mask: b64(&mask),
        boxes: Vec::new(),
        verdict: format!("{verdict}{tags}"),
        cls: cls.into(),
        note,
        zoom: None,
        ..Default::default()
    };
    let Some((ffmpeg, clip, fps)) = hi else {
        job.live.shot(LiveShot { zoom, ..shot });
        return;
    };
    let Some(small) = zoom else {
        job.live.shot(shot);
        return;
    };
    if !job.live.take_hires() {
        job.live.shot(LiveShot { zoom: Some(small), ..shot });
        return;
    }
    // The sharp piece: the same place, cut from the video itself, the frame before the peak and the peak frame.
    let (job, ffmpeg, clip) = (job.clone(), ffmpeg.to_string(), clip.to_path_buf());
    let start = (m.peak as f64 - 1.0 / fps.max(1) as f64).max(0.0);
    std::thread::spawn(move || {
        struct Release(Arc<StageJob>);
        impl Drop for Release {
            fn drop(&mut self) {
                self.0.live.release_hires();
            }
        }
        let _free = Release(job.clone());
        let mut z = small;
        if let Ok((a, b)) = motion::grab_zoom_pair(&ffmpeg, &clip, start, fps, z.x, z.y, z.w, z.h, &|| job.cancelled()) {
            z.pw = motion::ZOOM_HI_W as u32;
            z.ph = motion::ZOOM_HI_H as u32;
            z.a = b64(&a);
            z.b = b64(&b);
        }
        job.live.shot(LiveShot { zoom: Some(z), ..shot });
    });
}

fn zoom_of(m: &Metrics, x0: usize, y0: usize) -> LiveZoom {
    LiveZoom {
        x: x0 as f32 / FW as f32,
        y: y0 as f32 / FH as f32,
        w: ZOOM_W as f32 / FW as f32,
        h: ZOOM_H as f32 / FH as f32,
        pw: ZOOM_W as u32,
        ph: ZOOM_H as u32,
        a: b64(&crop_rgb(&m.shot_prev, FW, FH, x0, y0, ZOOM_W, ZOOM_H)),
        b: b64(&crop_rgb(&m.shot, FW, FH, x0, y0, ZOOM_W, ZOOM_H)),
    }
}

// ---------------------------------------------------------------- motion stage

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Scope {
    /// Only clips of "dense" hours (>= 30 clips in the hour): continuous recording or false-alarm storms.
    Dense,
    All,
}

impl Scope {
    pub fn parse(s: &str) -> Scope {
        if s == "all" {
            Scope::All
        } else {
            Scope::Dense
        }
    }
}

/// `?7 = 1` ("continue with the new zones"): a clip with a result of ANY hash counts as done, so only
/// clips never looked at are taken; the older results stay (stale) until the epoch is recomputed.
const PENDING_SQL: &str = "SELECT f.path, f.ts, f.size FROM files f
     LEFT JOIN rollup r ON r.camera_id=f.camera_id AND r.day=f.ts/86400 AND r.hour=(f.ts%86400)/3600
     WHERE f.camera_id=?1 AND f.missing=0 AND f.ts>=?2 AND f.ts<?3 AND (?5=0 OR r.clips>=?6)
       AND NOT EXISTS (SELECT 1 FROM motion m WHERE m.camera_id=f.camera_id AND m.path=f.path AND (?7=1 OR m.hash=?4))
     ORDER BY (r.clips>=?6) DESC, f.ts";

/// Clips of the epoch whose motion result was computed with other masks, zones or parameters.
pub fn stale_rows(conn: &Connection, e: &EpochInfo, hash: &str) -> rusqlite::Result<Vec<(String, i64, i64)>> {
    let (t0, t1) = e.ts_range();
    let mut st = conn.prepare(
        "SELECT m.path, m.ts, m.size FROM motion m JOIN files f ON f.camera_id=m.camera_id AND f.path=m.path AND f.missing=0
         WHERE m.camera_id=?1 AND m.ts>=?2 AND m.ts<?3 AND m.hash<>?4 ORDER BY m.ts",
    )?;
    let v = st.query_map(params![e.camera_id, t0, t1, hash], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?.collect::<Result<_, _>>();
    v
}

/// What the zone editor on the live monitor tells after a save: how many clips of the epoch have a
/// motion result made with the zones as they are now, and how many only with older ones (stale).
pub fn zones_state(conn: &Connection, epoch_id: i64) -> rusqlite::Result<Value> {
    let Some(e) = role_epochs(conn, Some(&[epoch_id]))?.into_iter().next() else {
        return Ok(json!({ "analysed": false }));
    };
    let ctx = EpochCtx::load(conn, &e.method.mp(), &e)?;
    let (t0, t1) = e.ts_range();
    let count = |cmp: &str| conn.query_row(&format!("SELECT count(*) FROM motion WHERE camera_id=?1 AND ts>=?2 AND ts<?3 AND hash{cmp}?4"), params![e.camera_id, t0, t1, ctx.hash], |r| r.get::<_, i64>(0));
    Ok(json!({ "analysed": true, "epoch": e.label(), "camera_id": e.camera_id, "role": e.role, "current": count("=")?, "stale": count("<>")?, "zones": serde_json::from_str::<Value>(&e.zones).unwrap_or(json!([])) }))
}

/// Clips of the epoch inside the scope, done or not: the whole of what a full run would cover.
fn scope_count(conn: &Connection, e: &EpochInfo, scope: Scope) -> rusqlite::Result<u64> {
    let (t0, t1) = e.ts_range();
    let n: i64 = conn.query_row(
        "SELECT count(*) FROM files f
         LEFT JOIN rollup r ON r.camera_id=f.camera_id AND r.day=f.ts/86400 AND r.hour=(f.ts%86400)/3600
         WHERE f.camera_id=?1 AND f.missing=0 AND f.ts>=?2 AND f.ts<?3 AND (?4=0 OR r.clips>=?5)",
        params![e.camera_id, t0, t1, (scope == Scope::Dense) as i64, DENSE_CLIPS],
        |r| r.get(0),
    )?;
    Ok(n.max(0) as u64)
}

/// Clips of the epoch that have no result under the current hash, hot hours first.
fn pending(conn: &Connection, e: &EpochInfo, hash: &str, scope: Scope, keep_done: bool) -> rusqlite::Result<Vec<(String, i64, i64)>> {
    let (t0, t1) = e.ts_range();
    let mut st = conn.prepare(PENDING_SQL)?;
    let v = st.query_map(params![e.camera_id, t0, t1, hash, (scope == Scope::Dense) as i64, DENSE_CLIPS, keep_done as i64], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?.collect::<Result<_, _>>();
    v
}

/// Trial run: `k` consecutive clips (by time) with the largest total size, i.e. a stretch of the
/// densest recording. Consecutive, because blocks are made of runs of neighbouring clips: a trial
/// spread over the whole epoch could never form one.
fn densest_run(mut v: Vec<(String, i64, i64)>, k: usize) -> Vec<(String, i64, i64)> {
    let n = v.len();
    if k == 0 || n <= k {
        return v;
    }
    v.sort_by_key(|c| c.1);
    let mut sum: i64 = v[..k].iter().map(|c| c.2).sum();
    let (mut best, mut at) = (sum, 0usize);
    for i in k..n {
        sum += v[i].2 - v[i - k].2;
        if sum > best {
            best = sum;
            at = i - k + 1;
        }
    }
    v[at..at + k].to_vec()
}

pub struct MotionOpts {
    pub scope: Scope,
    /// Trial run: at most this many consecutive clips per epoch (the densest stretch).
    pub limit: Option<usize>,
    /// Re-run after a change of the method (stage M5): only clips that already have a result,
    /// computed with other masks / zones / parameters. New clips are not added.
    pub only_stale: bool,
    /// Monthly mode: only clips from these days on (camera id -> first day); other cameras are left out.
    pub since: Option<std::collections::HashMap<i64, i64>>,
    /// "Continue" after the zones were edited mid-run: take only clips that have no result at all
    /// (results made with the old zones stay as they are, marked stale). `false` = recompute every
    /// clip that has no result under the current zones, i.e. the whole edited epoch.
    pub keep_done: bool,
}

pub fn start_motion(job: Arc<StageJob>, cfg: Config, db_path: PathBuf, epoch_ids: Option<Vec<i64>>, opts: MotionOpts) -> Result<(), String> {
    check_ready(&cfg)?;
    let conn = db::open(&db_path).map_err(|e| e.to_string())?;
    let p = Params::default();
    let mut all = role_epochs(&conn, epoch_ids.as_deref()).map_err(|e| e.to_string())?;
    if let Some(since) = &opts.since {
        all = narrow_since(all, since);
    }
    let mut epochs: Vec<EpochInfo> = Vec::new();
    let mut skipped = Vec::new();
    for e in all.into_iter().filter(|e| needs_analysis(&e.role)) {
        let ctx = EpochCtx::load(&conn, &e.method.mp(), &e).map_err(|x| x.to_string())?;
        if ctx.has_profile {
            epochs.push(e);
        } else {
            skipped.push(format!("{}: нет профиля эпохи — сначала этап «Профиль»", e.label()));
        }
    }
    if epochs.is_empty() {
        return Err(if skipped.is_empty() { "Нет эпох с ролью (кроме «Тест»): выберите роли на экране «Эпохи»".into() } else { skipped.join("; ") });
    }
    // The hottest epochs (most bytes in dense hours) go first.
    let mut heat: Vec<(i64, i64)> = Vec::new();
    for e in &epochs {
        let b: i64 = conn
            .query_row("SELECT coalesce(sum(bytes),0) FROM rollup WHERE camera_id=?1 AND day BETWEEN ?2 AND ?3 AND clips>=?4", params![e.camera_id, e.start, e.end, DENSE_CLIPS], |r| r.get(0))
            .map_err(|x| x.to_string())?;
        heat.push((e.id, b));
    }
    epochs.sort_by_key(|e| std::cmp::Reverse(heat.iter().find(|h| h.0 == e.id).map(|h| h.1).unwrap_or(0)));
    let units: Vec<Unit> = epochs.iter().map(|e| Unit { name: e.label(), id: e.id, state: "queued".into(), ..Default::default() }).collect();
    job.begin("motion", cfg.resources.workers.clamp(1, 8), 0, units)?;
    job.state.lock().unwrap().notes = skipped;
    std::thread::spawn(move || {
        if cfg.resources.prevent_sleep {
            sys::keep_awake(true);
        }
        let r = run_motion(&job, &cfg, &db_path, &p, epochs, &opts);
        sys::keep_awake(false);
        job.end(r);
    });
    Ok(())
}

pub(crate) fn run_motion(job: &Arc<StageJob>, cfg: &Config, db_path: &Path, p: &Params, epochs: Vec<EpochInfo>, opts: &MotionOpts) -> Result<(), String> {
    let conn = db::open(db_path).map_err(|e| e.to_string())?;
    let e2s = |x: rusqlite::Error| x.to_string();
    conn.execute("INSERT INTO runs(kind,started,state) VALUES('motion',?1,'running')", [db::now()]).map_err(e2s)?;
    let run_id = conn.last_insert_rowid();
    let root = PathBuf::from(&cfg.archive.root);

    // Totals are known before the first clip: forecast, progress and ETA need them.
    let mut ctxs = Vec::new();
    let mut lists: Vec<Vec<(String, i64, i64)>> = Vec::new();
    let mut total = 0u64;
    for (ui, e) in epochs.iter().enumerate() {
        let ctx = Arc::new(EpochCtx::load(&conn, &e.method.mp(), e).map_err(e2s)?);
        let mut list = if opts.only_stale { stale_rows(&conn, e, &ctx.hash).map_err(e2s)? } else { pending(&conn, e, &ctx.hash, opts.scope, opts.keep_done).map_err(e2s)? };
        // What earlier runs already did in this scope: shown as progress, so "continue" does not look like a restart.
        // A trial run (limit) and a re-run of stale clips are their own small tasks: no carried-over part.
        let before = if opts.limit.is_none() && !opts.only_stale { scope_count(&conn, e, opts.scope).map_err(e2s)?.saturating_sub(list.len() as u64) } else { 0 };
        if let Some(k) = opts.limit {
            list = densest_run(list, k);
        }
        total += list.len() as u64;
        let n = list.len() as u64;
        job.add_before(before);
        job.unit(ui, |u| {
            u.total = n + before;
            u.done = before;
            if n == 0 {
                u.state = "done".into();
                u.message = "всё уже посчитано".into();
            }
        });
        ctxs.push(ctx);
        lists.push(list);
    }
    job.add_todo(total);

    let ffmpeg = cfg.tools.ffmpeg.clone();
    for (ui, e) in epochs.iter().enumerate() {
        if job.cancelled() {
            break;
        }
        let list = &lists[ui];
        if list.is_empty() {
            continue;
        }
        let ctx = ctxs[ui].clone();
        job.unit(ui, |u| u.state = "working".into());
        let next = AtomicUsize::new(0);
        std::thread::scope(|s| {
            for _ in 0..job.snapshot().workers.max(1) {
                s.spawn(|| {
                    let Ok(conn) = db::open(db_path) else { return };
                    loop {
                        if !job.wait_while_paused(&|| false) {
                            return;
                        }
                        let i = next.fetch_add(1, Ordering::SeqCst);
                        if i >= list.len() || job.cancelled() {
                            return;
                        }
                        let (path, ts, size) = &list[i];
                        let clip = root.join(&e.camera).join(path);
                        let day = ts.div_euclid(86400);
                        let choose = |phase: u8| ctx.choose(day, phase);
                        let t0 = Instant::now();
                        match analyze_attempts(job, &root, &ffmpeg, &clip, p, &choose, false, 3) {
                            Err(AnErr::Cancelled) => return,
                            Err(AnErr::Failed(msg)) => {
                                if !clip.exists() {
                                    // Gone since the index: nothing to store, the next index will notice.
                                    job.tick(ui, false, Some(format!("{path}: файла нет на шаре")));
                                    continue;
                                }
                                let r = save_row(&conn, e, &ctx.hash, path, *ts, *size, 2, None, &msg);
                                job.tick(ui, false, Some(format!("{path}: {msg}")));
                                if let Err(x) = r {
                                    job.unit(ui, |u| u.message = format!("база данных: {x}"));
                                }
                            }
                            Ok(m) => {
                                let state = if m.pairs == 0 { 3 } else { 1 };
                                let r = save_row(&conn, e, &ctx.hash, path, *ts, *size, state, Some(&m), "");
                                live_clip(job, e, path, *ts, &m, "motion", Some(&ctx.choose(day, m.phase)), Some((&ffmpeg, &clip, p.fps)));
                                job.timed(t0.elapsed().as_micros() as u64);
                                job.tick(ui, r.is_ok(), r.err().map(|x| format!("база данных: {x}")));
                            }
                        }
                    }
                });
            }
        });
        let stopped = job.cancelled();
        job.unit(ui, |u| u.state = if stopped { "stopped".into() } else { "done".into() });
    }
    let snap = job.snapshot();
    if snap.unit_secs > 0.0 && snap.done >= 20 {
        let _ = db::kv_set(&conn, "motion_clip_secs", &format!("{:.3}", snap.unit_secs));
    }
    let stopped = job.cancelled();
    conn.execute("UPDATE runs SET finished=?1, state=?2 WHERE id=?3", params![db::now(), if stopped { "stopped" } else { "done" }, run_id]).map_err(e2s)?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn save_row(conn: &Connection, e: &EpochInfo, hash: &str, path: &str, ts: i64, size: i64, state: i64, m: Option<&Metrics>, err: &str) -> rusqlite::Result<()> {
    let z = Metrics::default();
    let mm = m.unwrap_or(&z);
    let metrics = m.is_some();
    conn.execute(
        "INSERT OR REPLACE INTO motion(camera_id,path,ts,size,epoch_id,hash,state,phase,frames,dur,bright,sat,flashes,m_all,m_out,m_out_p90,m_out_max,blob_max,zp_max,zblob_max,peak,map,err,at)
         VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,?20,?21,?22,?23,?24)",
        params![
            e.camera_id, path, ts, size, e.id, hash, state,
            metrics.then_some(mm.phase as i64), metrics.then_some(mm.frames as i64), metrics.then_some(mm.dur),
            metrics.then_some(mm.bright as f64), metrics.then_some(mm.sat as f64), metrics.then_some(mm.flashes as i64),
            metrics.then_some(mm.m_all as f64), metrics.then_some(mm.m_out as f64), metrics.then_some(mm.m_out_p90 as f64), metrics.then_some(mm.m_out_max as f64),
            metrics.then_some(mm.blob_max as f64), mm.zp_max.map(|v| v as f64), mm.zblob_max.map(|v| v as f64), metrics.then_some(mm.peak as f64),
            metrics.then_some(mm.map.clone()), if err.is_empty() { None } else { Some(err.to_string()) }, db::now()
        ],
    )?;
    Ok(())
}

// ---------------------------------------------------------------- numbers for the screens

/// Everything the "Этапы" screen shows per epoch with a role: sizes, profile, motion progress, forecast.
pub fn overview(conn: &Connection) -> rusqlite::Result<Value> {
    let p = Params::default();
    let prof_secs = clip_secs(conn, "profile_clip_secs");
    let motion_secs = clip_secs(conn, "motion_clip_secs");
    let mut out = Vec::new();
    for e in role_epochs(conn, None)? {
        let (clips, bytes): (i64, i64) = conn.query_row("SELECT coalesce(sum(clips),0), coalesce(sum(bytes),0) FROM rollup WHERE camera_id=?1 AND day BETWEEN ?2 AND ?3", params![e.camera_id, e.start, e.end], |r| Ok((r.get(0)?, r.get(1)?)))?;
        let (dclips, dbytes): (i64, i64) = conn.query_row(
            "SELECT coalesce(sum(clips),0), coalesce(sum(bytes),0) FROM rollup WHERE camera_id=?1 AND day BETWEEN ?2 AND ?3 AND clips>=?4",
            params![e.camera_id, e.start, e.end, DENSE_CLIPS],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        let analysed = needs_analysis(&e.role);
        let wins = windows(e.start, e.pend, &p);
        let mut item = json!({
            "id": e.id, "camera": e.camera, "camera_id": e.camera_id, "name": e.name, "role": e.role,
            "start": e.start, "end": e.end, "clips": clips, "bytes": bytes, "dense_clips": dclips, "dense_bytes": dbytes,
            "needs_analysis": analysed, "zones": serde_json::from_str::<Value>(&e.zones).map(|v| v.as_array().map(|a| a.len()).unwrap_or(0)).unwrap_or(0),
        });
        if analysed {
            let ctx = EpochCtx::load(conn, &e.method.mp(), &e)?;
            let (t0, t1) = e.ts_range();
            let sample_total: usize = {
                let mut n = 0;
                for w in &wins {
                    let c: i64 = conn.query_row("SELECT count(*) FROM (SELECT 1 FROM files WHERE camera_id=?1 AND missing=0 AND ts>=?2 AND ts<?3 AND size>=?4 LIMIT ?5)", params![e.camera_id, w.s0 * 86400, (w.s1 + 1) * 86400, MIN_SAMPLE_BYTES, p.sample_clips as i64], |r| r.get(0))?;
                    n += c as usize;
                }
                n
            };
            let prof: (Option<f64>, Option<f64>, Option<f64>) = conn.query_row(
                "SELECT avg(CASE WHEN phase=0 THEN bright END), avg(CASE WHEN phase=1 THEN bright END), avg(dur) FROM masks WHERE epoch_id=?1 AND phase<2 AND hash=?2",
                params![e.id, profile_hash(&p, &e)],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )?;
            let ok_now: i64 = conn.query_row("SELECT count(*) FROM motion WHERE camera_id=?1 AND ts>=?2 AND ts<?3 AND hash=?4 AND state=1", params![e.camera_id, t0, t1, ctx.hash], |r| r.get(0))?;
            let bad: i64 = conn.query_row("SELECT count(*) FROM motion WHERE camera_id=?1 AND ts>=?2 AND ts<?3 AND hash=?4 AND state<>1", params![e.camera_id, t0, t1, ctx.hash], |r| r.get(0))?;
            let stale: i64 = conn.query_row("SELECT count(*) FROM motion WHERE camera_id=?1 AND ts>=?2 AND ts<?3 AND hash<>?4", params![e.camera_id, t0, t1, ctx.hash], |r| r.get(0))?;
            let done_dense: i64 = conn.query_row(
                "SELECT count(*) FROM motion m JOIN rollup r ON r.camera_id=m.camera_id AND r.day=m.ts/86400 AND r.hour=(m.ts%86400)/3600
                 WHERE m.camera_id=?1 AND m.ts>=?2 AND m.ts<?3 AND m.hash=?4 AND r.clips>=?5",
                params![e.camera_id, t0, t1, ctx.hash, DENSE_CLIPS],
                |r| r.get(0),
            )?;
            let done_all = ok_now + bad;
            item["profile"] = json!({
                "windows": wins.len(), "windows_done": ctx.windows_done.min(wins.len()), "sample_total": sample_total,
                "bright_day": prof.0, "bright_night": prof.1, "dur": prof.2, "cover_day": ctx.cover_day, "cover_night": ctx.cover_night,
                "has_profile": ctx.has_profile, "sample_left": if ctx.windows_done >= wins.len() { 0 } else { sample_total * (wins.len() - ctx.windows_done.min(wins.len())) / wins.len().max(1) },
            });
            item["motion"] = json!({
                "ok": ok_now, "bad": bad, "stale": stale,
                "pending_dense": (dclips - done_dense).max(0), "pending_all": (clips - done_all).max(0),
            });
        }
        out.push(item);
    }
    Ok(json!({ "epochs": out, "profile_secs": prof_secs, "motion_secs": motion_secs, "dense_clips": DENSE_CLIPS, "method": motion::METHOD, "sample_clips": p.sample_clips }))
}

// ---------------------------------------------------------------- the whole chain

/// "All in order": profile, motion, people and animals, blocks for the chosen epochs, one run, one progress.
#[derive(Clone, Debug)]
pub struct ChainOpts {
    pub scope: Scope,
    pub limit: Option<usize>,
    pub samples: bool,
    /// What the screen computed before the start: seconds per step, for the total forecast (kept as is).
    pub plan: Value,
    /// See `MotionOpts::keep_done`.
    pub keep_done: bool,
}

pub fn start_chain(job: Arc<StageJob>, cfg: Config, db_path: PathBuf, epoch_ids: Option<Vec<i64>>, opts: ChainOpts) -> Result<(), String> {
    check_ready(&cfg)?;
    let conn = db::open(&db_path).map_err(|e| e.to_string())?;
    let mut epochs: Vec<EpochInfo> = role_epochs(&conn, epoch_ids.as_deref()).map_err(|e| e.to_string())?.into_iter().filter(|e| needs_analysis(&e.role)).collect();
    if epochs.is_empty() {
        return Err("Нет эпох с ролью (кроме «Тест»): выберите роли на экране «Эпохи»".into());
    }
    sort_hottest(&conn, &mut epochs)?;
    let units = units_of(&epochs);
    job.begin("chain", cfg.resources.workers.clamp(1, 8), 0, units)?;
    job.set_extra(serde_json::json!({ "plan": opts.plan, "steps": CHAIN_STEPS.iter().map(|s| s.1).collect::<Vec<_>>() }));
    std::thread::spawn(move || {
        if cfg.resources.prevent_sleep {
            sys::keep_awake(true);
        }
        let r = run_chain(&job, &cfg, &db_path, epochs, &opts);
        sys::keep_awake(false);
        job.end(r);
    });
    Ok(())
}

/// (key, label) of the chain's steps; the screen shows the same list.
pub const CHAIN_STEPS: [(&str, &str); 4] = [("profile", "профиль"), ("motion", "движение"), ("detect", "люди и звери"), ("blocks", "блоки")];

fn units_of(epochs: &[EpochInfo]) -> Vec<Unit> {
    epochs.iter().map(|e| Unit { name: e.label(), id: e.id, state: "queued".into(), ..Default::default() }).collect()
}

fn sort_hottest(conn: &Connection, epochs: &mut [EpochInfo]) -> Result<(), String> {
    let mut heat: std::collections::HashMap<i64, i64> = std::collections::HashMap::new();
    for e in epochs.iter() {
        let b: i64 = conn
            .query_row("SELECT coalesce(sum(bytes),0) FROM rollup WHERE camera_id=?1 AND day BETWEEN ?2 AND ?3 AND clips>=?4", params![e.camera_id, e.start, e.end, DENSE_CLIPS], |r| r.get(0))
            .map_err(|x| x.to_string())?;
        heat.insert(e.id, b);
    }
    epochs.sort_by_key(|e| std::cmp::Reverse(heat.get(&e.id).copied().unwrap_or(0)));
    Ok(())
}

fn run_chain(job: &Arc<StageJob>, cfg: &Config, db_path: &Path, epochs: Vec<EpochInfo>, opts: &ChainOpts) -> Result<(), String> {
    let e2s = |x: rusqlite::Error| x.to_string();
    let p = Params::default();
    let ids: Vec<i64> = epochs.iter().map(|e| e.id).collect();
    let n = CHAIN_STEPS.len();
    let label = |i: usize| format!("{}/{} · {}", i + 1, n, CHAIN_STEPS[i].1);

    // 1. profile (the pin moves to the epoch's real end, like the button does)
    {
        let conn = db::open(db_path).map_err(e2s)?;
        let mut eps = epochs.clone();
        for e in eps.iter_mut() {
            e.pend = e.end;
            db::kv_set(&conn, &format!("prof_end:{}", e.id), &e.end.to_string()).map_err(e2s)?;
        }
        job.restep(&label(0), units_of(&eps));
        run_profile(job, cfg, db_path, &p, &eps)?;
    }
    if job.cancelled() {
        return Ok(());
    }

    // 2. motion: epochs that now have a profile
    let conn = db::open(db_path).map_err(e2s)?;
    let mut with_motion: Vec<EpochInfo> = Vec::new();
    for e in role_epochs(&conn, Some(&ids)).map_err(e2s)?.into_iter().filter(|e| needs_analysis(&e.role)) {
        let ctx = EpochCtx::load(&conn, &e.method.mp(), &e).map_err(e2s)?;
        if ctx.has_profile {
            with_motion.push(e);
        } else {
            job.note(format!("{}: профиль не построился — движение пропущено", e.label()));
        }
    }
    sort_hottest(&conn, &mut with_motion)?;
    job.restep(&label(1), units_of(&with_motion));
    if !with_motion.is_empty() {
        run_motion(job, cfg, db_path, &p, with_motion.clone(), &MotionOpts { scope: opts.scope, limit: opts.limit, only_stale: false, since: None, keep_done: opts.keep_done })?;
    }
    if job.cancelled() {
        return Ok(());
    }

    // 3. people and animals: epochs that want a detector and have motion results
    match crate::detect::model_status(cfg) {
        Err(msg) => {
            job.restep(&label(2), Vec::new());
            job.note(format!("Люди и звери пропущены: {msg}"));
        }
        Ok(model_id) => {
            db::kv_set(&conn, "detect_model_id", &model_id).map_err(e2s)?;
            let mut eps: Vec<EpochInfo> = Vec::new();
            for e in role_epochs(&conn, Some(&ids)).map_err(e2s)?.into_iter().filter(|e| crate::detect::wants_detect(&e.role)) {
                let ctx = EpochCtx::load(&conn, &e.method.mp(), &e).map_err(e2s)?;
                let have: i64 = conn.query_row("SELECT count(*) FROM motion WHERE epoch_id=?1 AND hash=?2 AND state=1", params![e.id, ctx.hash], |r| r.get(0)).map_err(e2s)?;
                if have > 0 {
                    eps.push(e);
                } else {
                    job.note(format!("{}: нет движения — детектор пропущен", e.label()));
                }
            }
            sort_hottest(&conn, &mut eps)?;
            job.restep(&label(2), units_of(&eps));
            if !eps.is_empty() {
                crate::detect::run_detect(job, cfg, db_path, &model_id, eps, &crate::detect::DetOpts { limit: opts.limit, samples: opts.samples, only_stale: false, since: None })?;
            }
        }
    }
    if job.cancelled() {
        return Ok(());
    }

    // 4. blocks for the cameras of these epochs
    job.restep(&label(3), vec![Unit { name: "сборка блоков".into(), state: "working".into(), ..Default::default() }]);
    job.add_todo(1);
    let mut cams: Vec<i64> = epochs.iter().map(|e| e.camera_id).collect();
    cams.sort_unstable();
    cams.dedup();
    let mut conn2 = db::open(db_path).map_err(e2s)?;
    let r = crate::blocks::build(&mut conn2, Some(&cams))?;
    job.tick(0, true, Some(format!("блоков: {}, клипов: {}", r["blocks"], r["clips"])));
    job.unit(0, |u| {
        u.state = "done".into();
        u.total = 1;
    });
    Ok(())
}

// ---------------------------------------------------------------- CLI

pub fn run_blocking(cfg: &Config, db_path: &Path, what: &str, scope: Scope, limit: Option<usize>) -> Result<(), String> {
    let job = Arc::new(StageJob::default());
    match what {
        "profile" => start_profile(job.clone(), cfg.clone(), db_path.to_path_buf(), None)?,
        _ => start_motion(job.clone(), cfg.clone(), db_path.to_path_buf(), None, MotionOpts { scope, limit, only_stale: false, since: None, keep_done: false })?,
    }
    loop {
        std::thread::sleep(Duration::from_secs(5));
        let st = job.snapshot();
        eprintln!("  {}/{} (сбоев {}){}", st.done, st.todo, st.failed, if st.share_waiting > 0 { " — ждём шару…" } else { "" });
        if !st.running {
            for u in &st.units {
                eprintln!("{} {} — {}/{} (сбоев {}) {}", u.state, u.name, u.done, u.total, u.bad, u.message);
            }
            return if st.error.is_empty() { Ok(()) } else { Err(st.error) };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_tile_the_epoch_and_overlap_in_sampling() {
        let p = Params::default();
        let w = windows(1000, 1400, &p);
        assert_eq!(w[0].from, 1000);
        assert_eq!(w.last().unwrap().to, 1400);
        for pair in w.windows(2) {
            assert_eq!(pair[0].to + 1, pair[1].from, "cores tile without gaps");
        }
        assert!(w.iter().all(|x| x.s0 <= x.from && x.s1 >= x.to && x.s0 >= 1000 && x.s1 <= 1400));
        // 400 days: a 14-day step, 28-day sampling window -> neighbours share samples
        assert!(w[1].s0 < w[0].to);
        // a very long epoch is capped
        assert!(windows(0, 4000, &p).len() <= 62);
        // a short epoch is one window
        assert_eq!(windows(0, 9, &p).len(), 1);
    }

    #[test]
    fn trial_run_takes_the_densest_consecutive_stretch() {
        let v: Vec<(String, i64, i64)> = (0..100).map(|i| (format!("c{i}"), i * 60, if (40..50).contains(&i) { 1000 } else { 10 })).collect();
        let t = densest_run(v, 10);
        assert_eq!(t.len(), 10);
        assert_eq!(t[0].0, "c40");
        assert_eq!(t[9].0, "c49");
    }

    /// A run that died after two of four clips: the next run takes only the other two and the
    /// results written before the break stay as they were.
    #[test]
    fn a_broken_run_continues_with_the_rest_only() {
        let dir = std::env::temp_dir().join(format!("camclean-resume-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let conn = db::open(&dir.join("t.db")).unwrap();
        conn.execute("INSERT INTO cameras(id,name) VALUES(1,'cam')", []).unwrap();
        let day = 20000i64;
        for i in 0..4i64 {
            conn.execute("INSERT INTO files(camera_id,path,top,size,ts,ts_src,seen_run) VALUES(1,?1,'',100000,?2,0,1)", params![format!("a/{i}.mp4"), day * 86400 + i * 60]).unwrap();
        }
        let e = EpochInfo { id: 7, camera_id: 1, camera: "cam".into(), name: "e".into(), role: "garden".into(), zones: "[]".into(), start: day, end: day, method: Default::default(), mver: 0, pend: day, from_day: day };
        let first = pending(&conn, &e, "h1", Scope::All, false).unwrap();
        assert_eq!(first.len(), 4);
        // the run "died" after the first two clips
        for (path, ts, size) in first.iter().take(2) {
            save_row(&conn, &e, "h1", path, *ts, *size, 1, Some(&Metrics { pairs: 3, frames: 4, ..Default::default() }), "").unwrap();
        }
        let again = pending(&conn, &e, "h1", Scope::All, false).unwrap();
        assert_eq!(again.len(), 2, "only what is not done");
        // the progress of the continued run counts what was done before it: 2 of 4, not 0 of 2
        assert_eq!(scope_count(&conn, &e, Scope::All).unwrap() - again.len() as u64, 2);
        assert!(again.iter().all(|c| first[2..].contains(c)));
        let saved: i64 = conn.query_row("SELECT count(*) FROM motion WHERE hash='h1' AND state=1", [], |r| r.get(0)).unwrap();
        assert_eq!(saved, 2, "nothing written before the break is lost");
        // after the rest is done there is nothing left
        for (path, ts, size) in again.iter() {
            save_row(&conn, &e, "h1", path, *ts, *size, 1, Some(&Metrics { pairs: 3, frames: 4, ..Default::default() }), "").unwrap();
        }
        assert!(pending(&conn, &e, "h1", Scope::All, false).unwrap().is_empty());
        drop(conn);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Zones edited mid-run: "continue" takes only clips never looked at (the old results stay, stale);
    /// "redo" takes every clip that has no result under the new zones, the whole epoch.
    #[test]
    fn after_a_zone_edit_continue_keeps_old_results_and_redo_recomputes_them() {
        let dir = std::env::temp_dir().join(format!("camclean-zedit-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let conn = db::open(&dir.join("t.db")).unwrap();
        conn.execute("INSERT INTO cameras(id,name) VALUES(1,'cam')", []).unwrap();
        let day = 20000i64;
        for i in 0..4i64 {
            conn.execute("INSERT INTO files(camera_id,path,top,size,ts,ts_src,seen_run) VALUES(1,?1,'',100000,?2,0,1)", params![format!("a/{i}.mp4"), day * 86400 + i * 60]).unwrap();
        }
        let e = EpochInfo { id: 7, camera_id: 1, camera: "cam".into(), name: "e".into(), role: "garden".into(), zones: "[]".into(), start: day, end: day, method: Default::default(), mver: 0, pend: day, from_day: day };
        // two clips were analysed with the old zones (hash "old")
        for (path, ts, size) in pending(&conn, &e, "old", Scope::All, false).unwrap().iter().take(2) {
            save_row(&conn, &e, "old", path, *ts, *size, 1, Some(&Metrics { pairs: 3, frames: 4, ..Default::default() }), "").unwrap();
        }
        // the zones changed: the hash is now "new"
        let redo = pending(&conn, &e, "new", Scope::All, false).unwrap();
        assert_eq!(redo.len(), 4, "redo: the clips done with the old zones count as not done");
        let cont = pending(&conn, &e, "new", Scope::All, true).unwrap();
        assert_eq!(cont.len(), 2, "continue: only the clips nobody looked at");
        assert!(cont.iter().all(|c| c.0 == "a/2.mp4" || c.0 == "a/3.mp4"));
        // continuing writes the new hash for those two; the first two stay stale
        for (path, ts, size) in cont.iter() {
            save_row(&conn, &e, "new", path, *ts, *size, 1, Some(&Metrics { pairs: 3, frames: 4, ..Default::default() }), "").unwrap();
        }
        assert_eq!(stale_rows(&conn, &e, "new").unwrap().len(), 2, "the old results are reported as stale, not lost");
        assert_eq!(pending(&conn, &e, "new", Scope::All, true).unwrap().len(), 0);
        assert_eq!(pending(&conn, &e, "new", Scope::All, false).unwrap().len(), 2, "a later redo takes exactly the stale two");
        drop(conn);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn zoom_is_centred_on_the_change_and_stays_inside_the_frame() {
        assert_eq!(zoom_origin(&vec![0u8; GW * GH]), None, "nothing changed: nothing to magnify");
        assert_eq!(zoom_origin(&[1, 2, 3]), None, "a map of the wrong size is ignored");
        let mut map = vec![0u8; GW * GH];
        map[9 * GW + 16] = 200; // the middle of the frame
        let (x0, y0) = zoom_origin(&map).unwrap();
        assert_eq!((x0, y0), (16 * 10 + 5 - ZOOM_W / 2, 9 * 10 + 5 - ZOOM_H / 2));
        let mut corner = vec![0u8; GW * GH];
        corner[0] = 255; // the very corner: the piece is pushed inside
        assert_eq!(zoom_origin(&corner), Some((0, 0)));
        let mut far = vec![0u8; GW * GH];
        far[GW * GH - 1] = 255;
        assert_eq!(zoom_origin(&far), Some((FW - ZOOM_W, FH - ZOOM_H)));
    }

    #[test]
    fn crop_takes_the_right_pixels() {
        let (sw, sh) = (8usize, 6usize);
        let src: Vec<u8> = (0..sw * sh).flat_map(|i| [i as u8, 0, 0]).collect();
        let c = crop_rgb(&src, sw, sh, 2, 1, 3, 2);
        assert_eq!(c.len(), 3 * 2 * 3);
        assert_eq!(c[0], (sw + 2) as u8, "top-left of the piece is pixel (2,1)");
        assert_eq!(c[3 * 3], (2 * sw + 2) as u8, "the second row starts at (2,2)");
        assert_eq!(crop_rgb(&src, sw, sh, 7, 5, 3, 3), vec![0u8; 27], "a piece sticking out gives black, not a panic");
    }

    #[test]
    fn hash_changes_with_zones_or_masks() {
        let p = Params::default();
        let a = motion_hash(&p, "[]", "x");
        assert_ne!(a, motion_hash(&p, "[{\"kind\":\"noise\"}]", "x"));
        assert_ne!(a, motion_hash(&p, "[]", "y"));
        assert_eq!(a, motion_hash(&p, "[]", "x"));
    }

    #[test]
    fn mask_choice_prefers_window_and_phase() {
        let zones = Zones::default();
        let mk = |cover_cells: usize| {
            let mut m = vec![false; MW * MH];
            m.iter_mut().take(cover_cells).for_each(|b| *b = true);
            Arc::new(Selected::build(Some(&m), &zones))
        };
        let ctx = EpochCtx { hash: "h".into(), has_profile: true, windows_done: 2, base: mk(0), wins: vec![(0, 0, 13, mk(100)), (0, 14, 27, mk(200)), (1, 0, 27, mk(300))], cover_day: None, cover_night: None };
        let area = |s: &Selected| MW * MH - s.out_area / 4;
        assert_eq!(area(&ctx.choose(5, 0)), 100);
        assert_eq!(area(&ctx.choose(20, 0)), 200);
        assert_eq!(area(&ctx.choose(100, 0)), 200, "nearest window beyond the end");
        assert_eq!(area(&ctx.choose(5, 1)), 300);
        let only_day = EpochCtx { wins: vec![(0, 0, 13, mk(100))], ..EpochCtx { hash: "h".into(), has_profile: true, windows_done: 1, base: mk(0), wins: vec![], cover_day: None, cover_night: None } };
        assert_eq!(area(&only_day.choose(5, 1)), 100, "no night mask: falls back to the day one");
    }
}
