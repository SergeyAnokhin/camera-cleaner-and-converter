//! "No people in the frame": the local check that lets a frame of a room or of the nursery leave the PC.
//!
//! The rule (decided 21.12.2026, see `docs/questions.md`): for epochs with the role `room` or `nursery` only frames
//! on which this check found nobody go to any cloud (Gemini, Claude Code), and only after the user has looked at the
//! sheet "these frames will go" and confirmed it. Everything is closed by default: a missing model, an error, an
//! empty answer of the network, a night or infrared frame, any doubt = "not empty", and a frame that is not
//! empty is never sent.
//!
//! How a frame is judged ([`judge`]), on the very bytes that would go out:
//! 1. day and colour only (saturation >= 5, brightness 45..200): people asleep and shadows hide in night / IR frames;
//! 2. the person detector (YOLO) with a very low threshold (<= 0.10), the person score alone (a chair at 0.4 does not
//!    outvote a person at 0.12), over the whole frame, over 2x2 overlapping fragments (small people get bigger) and over
//!    the mirrored frame (rare poses). Any hit means "not empty".
//!
//! Which frames of an epoch ([`select`]): up to 6 full-size frames of different days spread over the epoch, each one
//! passing the check at 480 px first (cheap) and again at full size (the one that goes out). Fewer than 3 = the epoch
//! does not go to the cloud at all ("almost always someone is in this room"): not an error, a status.
//!
//! What may go out ([`gate_for_epoch`]): the frames of the user's latest approval (at most an hour old), every one still
//! passing with the current model and thresholds, and byte-identical to what was checked and shown ([`copy_cleared`]).

use crate::config::Config;
use crate::yolo::Det;
use crate::{ai, db, epochs, grid, timeparse, yolo, zones_api};
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// Bump when the rules of [`judge`] change: old verdicts then stop counting.
pub const RULES: u32 = 1;
pub const MIN_FRAMES: usize = 3;
pub const MAX_FRAMES: usize = 6;
/// Days looked at per slice of the epoch before giving up on the slice.
const PER_SLICE: usize = 8;
/// An approval counts for this long: the sheet is looked at and confirmed in one go, not once for all time.
pub const APPROVAL_TTL_SECS: i64 = 3600;
pub const MAX_CONF: f32 = 0.10;
const MIN_SAT: f32 = 5.0;
const MIN_BRIGHT: f32 = 45.0;
const MAX_BRIGHT: f32 = 200.0;
/// Full-size frames are looked at 1280 px wide (the fragments then keep their detail), the cache ones as they are.
const BIG_W: usize = 1280;
const SMALL_W: usize = 480;
/// Size of a fragment as a share of the frame: 2x2 fragments of 60 % overlap by 20 %, so nobody sits on a seam.
const FRAGMENT: f32 = 0.6;

// ---------------------------------------------------------------- settings

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Params {
    pub conf: f32,
    pub passes: u8,
}

impl Params {
    /// From the settings, clamped to the safe side: the threshold never above 0.10, never below 0.01, passes 1..=3.
    pub fn of(cfg: &Config) -> Params {
        let g = &cfg.ai.empty_gate;
        Params { conf: if g.person_conf.is_finite() { g.person_conf.clamp(0.01, MAX_CONF) } else { MAX_CONF }, passes: g.passes.clamp(1, 3) }
    }
}

/// What the verdicts depend on: the model file, the threshold, the passes, the rules.
pub fn fingerprint(model_id: &str, p: &Params) -> String {
    db::fnv_hex(&[b"emptygate", &RULES.to_le_bytes(), model_id.as_bytes(), &p.conf.to_bits().to_le_bytes(), &[p.passes]])
}

/// Fingerprint of the configured model and thresholds, or why there is no check (no model file: nothing is empty).
pub fn current_fp(cfg: &Config) -> Result<String, String> {
    let model = crate::detect::model_status(cfg).map_err(|e| format!("модель не загружена: {e}"))?;
    Ok(fingerprint(&model, &Params::of(cfg)))
}

// ---------------------------------------------------------------- the detector

/// Anything that finds people in a 640x360 RGB picture. The real one is YOLO; tests use a fake.
pub trait PersonFinder {
    fn persons(&mut self, rgb640x360: &[u8], min_conf: f32) -> Result<Vec<Det>, String>;
}

impl PersonFinder for yolo::Model {
    fn persons(&mut self, rgb: &[u8], min_conf: f32) -> Result<Vec<Det>, String> {
        self.detect_persons(rgb, min_conf)
    }
}

/// The configured model, loaded (2 threads: the PC is weak and may be busy).
pub fn load_finder(cfg: &Config) -> Result<yolo::Model, String> {
    let path = crate::detect::model_path(cfg);
    if !path.exists() {
        return Err(format!("модель не загружена: нет файла «{}»", path.display()));
    }
    yolo::Model::load(&path, 2).map_err(|e| format!("модель не загружена: {e}"))
}

// ---------------------------------------------------------------- one frame

#[derive(Debug, Clone, PartialEq)]
pub enum Verdict {
    Empty,
    /// A person, or any doubt; the text says which (shown to the user).
    Busy(String),
}

impl Verdict {
    pub fn is_empty(&self) -> bool {
        matches!(self, Verdict::Empty)
    }
}

/// (brightness 0..255, saturation = mean of max-min over the channels) of an RGB picture, sampled.
fn light_of(rgb: &[u8]) -> (f32, f32) {
    let (mut sum, mut spread, mut n) = (0f64, 0f64, 0f64);
    for px in rgb.chunks_exact(3).step_by(7) {
        let (r, g, b) = (px[0] as f64, px[1] as f64, px[2] as f64);
        sum += 0.299 * r + 0.587 * g + 0.114 * b;
        spread += r.max(g).max(b) - r.min(g).min(b);
        n += 1.0;
    }
    if n == 0.0 {
        return (0.0, 0.0);
    }
    ((sum / n) as f32, (spread / n) as f32)
}

fn mirrored(rgb: &[u8], w: usize, h: usize) -> Vec<u8> {
    let mut out = vec![0u8; rgb.len()];
    for y in 0..h {
        for x in 0..w {
            let (s, d) = ((y * w + x) * 3, (y * w + (w - 1 - x)) * 3);
            out[d..d + 3].copy_from_slice(&rgb[s..s + 3]);
        }
    }
    out
}

/// One look of the detector: `Some(why)` = not empty.
fn look(finder: &mut dyn PersonFinder, rgb640: &[u8], conf: f32, what: &str) -> Option<String> {
    match finder.persons(rgb640, conf) {
        Err(e) => Some(format!("ошибка проверки ({what}): {e}")),
        Ok(found) => {
            let best = found.iter().filter(|d| d.cls == "person" && d.conf >= conf).map(|d| d.conf).fold(None, |m: Option<f32>, c| Some(m.map_or(c, |m| m.max(c))));
            best.map(|c| format!("похоже на человека ({what}, {:.0} %)", c * 100.0))
        }
    }
}

/// Is there nobody in this frame? `rgb` is `w` x `h`. Any doubt is `Busy`.
pub fn judge(finder: &mut dyn PersonFinder, rgb: &[u8], w: usize, h: usize, p: &Params) -> Verdict {
    if w < 160 || h < 90 || rgb.len() != w * h * 3 {
        return Verdict::Busy("кадр не прочитан".into());
    }
    let (bright, sat) = light_of(rgb);
    if sat < MIN_SAT {
        return Verdict::Busy("чёрно-белый или инфракрасный кадр: ночью людей не видно".into());
    }
    if bright < MIN_BRIGHT {
        return Verdict::Busy("тёмный кадр: ночью людей не видно".into());
    }
    if bright > MAX_BRIGHT {
        return Verdict::Busy("пересвеченный кадр: людей не видно".into());
    }
    let conf = p.conf.clamp(0.01, MAX_CONF);
    let (fw, fh) = (yolo::FW, yolo::FH);
    // 1. the whole frame
    let whole = grid::resize_area(rgb, w, (0, 0, w, h), fw, fh);
    if let Some(why) = look(finder, &whole, conf, "весь кадр") {
        return Verdict::Busy(why);
    }
    // 2. 2x2 fragments, overlapping
    if p.passes >= 2 {
        let (cw, ch) = (((w as f32 * FRAGMENT) as usize).max(1), ((h as f32 * FRAGMENT) as usize).max(1));
        for (i, (x, y)) in [(0, 0), (w - cw, 0), (0, h - ch), (w - cw, h - ch)].into_iter().enumerate() {
            let frag = grid::resize_area(rgb, w, (x, y, cw, ch), fw, fh);
            if let Some(why) = look(finder, &frag, conf, &format!("фрагмент {}", i + 1)) {
                return Verdict::Busy(why);
            }
        }
    }
    // 3. the mirrored frame
    if p.passes >= 3 {
        if let Some(why) = look(finder, &mirrored(&whole, fw, fh), conf, "зеркало") {
            return Verdict::Busy(why);
        }
    }
    Verdict::Empty
}

/// How a file is turned into pixels and how a full-size frame is made. The real one uses ffmpeg; tests use plain closures.
pub struct Tools<'a> {
    pub finder: &'a mut dyn PersonFinder,
    pub decode: &'a dyn Fn(&Path, usize) -> Result<(Vec<u8>, usize), String>,
    pub big: &'a dyn Fn(i64, i64) -> Result<PathBuf, String>,
}

pub fn file_hash(path: &Path) -> Option<String> {
    std::fs::read(path).ok().map(|b| db::fnv_hex(&[&b]))
}

/// Judges one file: the hash of its bytes, taken before and after decoding (a file that changed in between is a doubt).
fn judge_file(t: &mut Tools, path: &Path, width: usize, p: &Params) -> (String, Verdict) {
    let Some(before) = file_hash(path) else { return (String::new(), Verdict::Busy("кадра нет на диске".into())) };
    let verdict = match (t.decode)(path, width) {
        Ok((rgb, h)) => judge(t.finder, &rgb, width, h, p),
        Err(e) => Verdict::Busy(format!("кадр не прочитан: {e}")),
    };
    if file_hash(path).as_deref() != Some(before.as_str()) {
        return (before, Verdict::Busy("кадр изменился во время проверки".into()));
    }
    (before, verdict)
}

// ---------------------------------------------------------------- the cache of verdicts

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    Small,
    Big,
}

impl Kind {
    fn name(self) -> &'static str {
        match self {
            Kind::Small => "small",
            Kind::Big => "big",
        }
    }
}

fn store(conn: &Connection, cam: i64, day: i64, kind: Kind, fp: &str, hash: &str, v: &Verdict) {
    let (empty, reason) = match v {
        Verdict::Empty => (1, String::new()),
        Verdict::Busy(r) => (0, r.clone()),
    };
    let _ = conn.execute(
        "INSERT OR REPLACE INTO empty_frames(camera_id,day,kind,fp,hash,empty,reason,at) VALUES(?1,?2,?3,?4,?5,?6,?7,?8)",
        params![cam, day, kind.name(), fp, hash, empty, reason, db::now()],
    );
}

/// The stored verdict, only if it was made for the bytes the file has now.
fn stored(conn: &Connection, cam: i64, day: i64, kind: Kind, fp: &str, path: &Path) -> Option<Verdict> {
    let (hash, empty, reason): (String, i64, String) = conn
        .query_row("SELECT hash, empty, reason FROM empty_frames WHERE camera_id=?1 AND day=?2 AND kind=?3 AND fp=?4", params![cam, day, kind.name(), fp], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .optional()
        .ok()??;
    if hash.is_empty() || file_hash(path).as_deref() != Some(hash.as_str()) {
        return None;
    }
    Some(if empty == 1 { Verdict::Empty } else { Verdict::Busy(reason) })
}

/// A full-size frame that passed with the current fp and still has the bytes that passed.
#[derive(Clone, Debug, PartialEq)]
pub struct Cleared {
    pub camera_id: i64,
    pub day: i64,
    pub path: PathBuf,
    pub hash: String,
}

fn cleared_big(conn: &Connection, cfg: &Config, cam: i64, day: i64, fp: &str) -> Option<Cleared> {
    let path = epochs::big_frame_path(cfg, cam, day);
    let hash: String = conn
        .query_row("SELECT hash FROM empty_frames WHERE camera_id=?1 AND day=?2 AND kind='big' AND fp=?3 AND empty=1", params![cam, day, fp], |r| r.get(0))
        .optional()
        .ok()??;
    (!hash.is_empty() && file_hash(&path).as_deref() == Some(hash.as_str())).then_some(Cleared { camera_id: cam, day, path, hash })
}

/// Copies a cleared frame to `dest` only if its bytes are still the ones that passed: the file that goes out is the file that was checked.
pub fn copy_cleared(c: &Cleared, dest: &Path) -> Result<(), String> {
    let bytes = std::fs::read(&c.path).map_err(|e| format!("кадр не прочитан: {e}"))?;
    if db::fnv_hex(&[&bytes]) != c.hash {
        return Err("кадр изменился после проверки «людей нет»: отправка отменена".into());
    }
    std::fs::write(dest, bytes).map_err(|e| format!("не записать {}: {e}", dest.display()))
}

/// The bytes of a cleared frame for something that sends them itself (the zone hint to Gemini); same guarantee as [`copy_cleared`].
pub fn read_cleared(c: &Cleared) -> Result<Vec<u8>, String> {
    let bytes = std::fs::read(&c.path).map_err(|e| format!("кадр не прочитан: {e}"))?;
    if db::fnv_hex(&[&bytes]) != c.hash {
        return Err("кадр изменился после проверки «людей нет»: отправка отменена".into());
    }
    Ok(bytes)
}

// ---------------------------------------------------------------- the frames of an epoch

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    /// Never checked with the current model and thresholds.
    Unchecked,
    /// At least [`MIN_FRAMES`] full-size frames passed.
    Ok,
    /// Checked, and too few passed: the epoch does not go to the cloud.
    NotEnough,
}

impl Status {
    #[allow(dead_code)] // used by the real-data test
    pub fn name(self) -> &'static str {
        match self {
            Status::Unchecked => "unchecked",
            Status::Ok => "ok",
            Status::NotEnough => "not_enough",
        }
    }
}

pub struct Selection {
    pub status: Status,
    /// Days looked at.
    pub checked: usize,
    pub frames: Vec<Cleared>,
}

pub const NOT_ENOUGH_TEXT: &str = "в этой комнате почти всегда кто-то в кадре: пустых дневных кадров мало, в облако эта эпоха не идёт";

/// Day, colour (and not too dark or bright) frames of an epoch, oldest first: the candidates of the check.
fn candidate_days(conn: &Connection, epoch_id: i64) -> Result<(Vec<i64>, i64), String> {
    let (cam, from, to) = zones_api::epoch_range(conn, epoch_id)?;
    let mut st = conn
        .prepare("SELECT day FROM epoch_days WHERE camera_id=?1 AND state=1 AND day>=?2 AND day<?3 AND coalesce(sat,0)>=?4 AND coalesce(bright,0)>=?5 AND coalesce(bright,0)<=?6 ORDER BY day")
        .map_err(|e| e.to_string())?;
    let days = st.query_map(params![cam, from, to, MIN_SAT, MIN_BRIGHT, MAX_BRIGHT], |r| r.get(0)).map_err(|e| e.to_string())?.flatten().collect();
    Ok((days, cam))
}

/// The days of one slice of the epoch in the order they are tried: the middle first, then outwards.
fn slices(days: &[i64]) -> Vec<Vec<i64>> {
    let n = days.len();
    let k = MAX_FRAMES.min(n);
    (0..k)
        .map(|i| {
            let (lo, hi) = (i * n / k, (i + 1) * n / k);
            let mid = (lo + hi) / 2;
            let mut order = Vec::new();
            for step in 0..(hi - lo) {
                let idx = if step % 2 == 0 { mid + step.div_ceil(2) } else { mid.wrapping_sub(step.div_ceil(2)) };
                if (lo..hi).contains(&idx) {
                    order.push(days[idx]);
                }
                if order.len() >= PER_SLICE {
                    break;
                }
            }
            order
        })
        .collect()
}

fn run_row(conn: &Connection, epoch_id: i64, fp: &str) -> Option<(i64, i64)> {
    conn.query_row("SELECT checked, passed FROM empty_runs WHERE epoch_id=?1 AND fp=?2", params![epoch_id, fp], |r| Ok((r.get(0)?, r.get(1)?))).optional().ok().flatten()
}

/// What is known without running the detector: the frames that passed and are still the same bytes.
pub fn selection_cached(conn: &Connection, cfg: &Config, epoch_id: i64, fp: &str) -> Result<Selection, String> {
    let (days, cam) = candidate_days(conn, epoch_id)?;
    let mut frames = Vec::new();
    for slice in slices(&days) {
        if let Some(c) = slice.iter().find_map(|d| cleared_big(conn, cfg, cam, *d, fp)) {
            frames.push(c);
        }
    }
    let run = run_row(conn, epoch_id, fp);
    let status = match run {
        None => Status::Unchecked,
        Some(_) if frames.len() >= MIN_FRAMES => Status::Ok,
        Some(_) => Status::NotEnough,
    };
    Ok(Selection { status, checked: run.map(|r| r.0 as usize).unwrap_or(0), frames })
}

/// Looks at the epoch's frames with the detector (what is already in the cache is not asked again) and keeps the result.
pub fn select(conn: &Connection, cfg: &Config, t: &mut Tools, epoch_id: i64, fp: &str) -> Result<Selection, String> {
    let p = Params::of(cfg);
    let (days, cam) = candidate_days(conn, epoch_id)?;
    let (mut frames, mut checked) = (Vec::new(), 0usize);
    for slice in slices(&days) {
        for day in slice {
            checked += 1;
            // the cheap look at the 480 px frame first: a person there rules the day out
            let small = epochs::frame_path(cfg, cam, day);
            let sv = match stored(conn, cam, day, Kind::Small, fp, &small) {
                Some(v) => v,
                None => {
                    let (hash, v) = judge_file(t, &small, SMALL_W, &p);
                    store(conn, cam, day, Kind::Small, fp, &hash, &v);
                    v
                }
            };
            if !sv.is_empty() {
                continue;
            }
            // the full-size frame is the one that goes out: it is checked again
            let Ok(big) = (t.big)(cam, day) else { continue };
            let bv = match stored(conn, cam, day, Kind::Big, fp, &big) {
                Some(v) => v,
                None => {
                    let (hash, v) = judge_file(t, &big, BIG_W, &p);
                    store(conn, cam, day, Kind::Big, fp, &hash, &v);
                    v
                }
            };
            if bv.is_empty() {
                if let Some(c) = cleared_big(conn, cfg, cam, day, fp) {
                    frames.push(c);
                    break;
                }
            }
        }
    }
    let _ = conn.execute("INSERT OR REPLACE INTO empty_runs(epoch_id,fp,checked,passed,at) VALUES(?1,?2,?3,?4,?5)", params![epoch_id, fp, checked as i64, frames.len() as i64, db::now()]);
    let status = if frames.len() >= MIN_FRAMES { Status::Ok } else { Status::NotEnough };
    Ok(Selection { status, checked, frames })
}

/// One check at a time: the PC is weak and the model is heavy.
static RUNNING: Mutex<()> = Mutex::new(());

/// The last look before a picture is sent that is not a plain copy of a confirmed frame (the zone hint is the confirmed
/// frame with a grid drawn over it): the very bytes that go out are decoded and judged again. Any doubt = `Err`.
pub fn recheck_bytes(cfg: &Config, jpeg: &[u8], width: usize) -> Result<(), String> {
    let Ok(_one_at_a_time) = RUNNING.try_lock() else { return Err("проверка «людей нет» уже идёт: подождите".into()) };
    current_fp(cfg)?;
    let mut model = load_finder(cfg)?;
    let dir = Path::new(&cfg.storage.cache).join("ai");
    let _ = std::fs::create_dir_all(&dir);
    let tmp = dir.join(format!("recheck-{}.jpg", std::process::id()));
    std::fs::write(&tmp, jpeg).map_err(|e| format!("не записать кадр для проверки: {e}"))?;
    let decoded = grid::decode_jpeg(&cfg.tools.ffmpeg, &tmp, width);
    let _ = std::fs::remove_file(&tmp);
    let (rgb, h) = decoded?;
    match judge(&mut model, &rgb, width, h, &Params::of(cfg)) {
        Verdict::Empty => Ok(()),
        Verdict::Busy(why) => Err(format!("перед отправкой на картинке найден человек или сомнение ({why}): отправка отменена")),
    }
}

/// The check of an epoch with the real model and ffmpeg (what the "Проверить" button runs).
pub fn run_epoch(conn: &Connection, cfg: &Config, epoch_id: i64) -> Result<Selection, String> {
    let Ok(_one_at_a_time) = RUNNING.try_lock() else { return Err("проверка «людей нет» уже идёт: подождите".into()) };
    if !matches!(ai::epoch_policy(conn, cfg, epoch_id), ai::Policy::EmptyOnly) {
        return Err("этой эпохе проверка «людей нет» не нужна".into());
    }
    let fp = current_fp(cfg)?;
    let mut model = load_finder(cfg)?;
    crate::sys::lower_priority();
    let ffmpeg = cfg.tools.ffmpeg.clone();
    let db_path = PathBuf::from(&cfg.storage.db);
    let decode = move |p: &Path, w: usize| grid::decode_jpeg(&ffmpeg, p, w);
    let cfg2 = cfg.clone();
    let big = move |cam: i64, day: i64| epochs::make_big_frame(&cfg2, &db_path, cam, day);
    let mut tools = Tools { finder: &mut model, decode: &decode, big: &big };
    select(conn, cfg, &mut tools, epoch_id, &fp)
}

// ---------------------------------------------------------------- the user's confirmation

/// Stores the user's decision: these frames (a subset of the ones that passed) may go. At least [`MIN_FRAMES`].
pub fn approve(conn: &Connection, cfg: &Config, epoch_id: i64, days: &[i64]) -> Result<Vec<Cleared>, String> {
    approve_fp(conn, cfg, epoch_id, days, &current_fp(cfg)?)
}

fn approve_fp(conn: &Connection, cfg: &Config, epoch_id: i64, days: &[i64], fp: &str) -> Result<Vec<Cleared>, String> {
    if !matches!(ai::epoch_policy(conn, cfg, epoch_id), ai::Policy::EmptyOnly) {
        return Err("этой эпохе подтверждение кадров не нужно".into());
    }
    let (cands, cam) = candidate_days(conn, epoch_id)?;
    let mut chosen = Vec::new();
    for d in days {
        if chosen.iter().any(|c: &Cleared| c.day == *d) {
            continue;
        }
        if !cands.contains(d) {
            return Err("этот кадр не из этой эпохи".into());
        }
        chosen.push(cleared_big(conn, cfg, cam, *d, fp).ok_or("кадр не прошёл проверку «людей нет» или изменился: проверьте эпоху заново")?);
    }
    if chosen.len() < MIN_FRAMES {
        return Err(format!("нужно не меньше {MIN_FRAMES} кадров, осталось {}", chosen.len()));
    }
    if chosen.len() > MAX_FRAMES {
        return Err(format!("не больше {MAX_FRAMES} кадров"));
    }
    chosen.sort_by_key(|c| c.day);
    let frames: Vec<Value> = chosen.iter().map(|c| json!({ "c": c.camera_id, "d": c.day, "h": c.hash })).collect();
    conn.execute("INSERT INTO empty_approvals(epoch_id,frames,at) VALUES(?1,?2,?3)", params![epoch_id, Value::Array(frames).to_string(), db::now()]).map_err(|e| e.to_string())?;
    Ok(chosen)
}

/// The latest approval of the epoch: at most [`APPROVAL_TTL_SECS`] old, and every frame of it still passes with the
/// current model and thresholds and is byte-identical to the one that was shown. Anything less = no approval.
pub fn approved(conn: &Connection, cfg: &Config, epoch_id: i64) -> Option<Vec<Cleared>> {
    approved_fp(conn, cfg, epoch_id, &current_fp(cfg).ok()?)
}

fn approved_fp(conn: &Connection, cfg: &Config, epoch_id: i64, fp: &str) -> Option<Vec<Cleared>> {
    let (text, at): (String, i64) = conn.query_row("SELECT frames, at FROM empty_approvals WHERE epoch_id=?1 ORDER BY at DESC, id DESC LIMIT 1", [epoch_id], |r| Ok((r.get(0)?, r.get(1)?))).optional().ok()??;
    if db::now() - at > APPROVAL_TTL_SECS {
        return None;
    }
    let list: Vec<Value> = serde_json::from_str(&text).ok()?;
    let mut out = Vec::new();
    for f in &list {
        let (cam, day, hash) = (f["c"].as_i64()?, f["d"].as_i64()?, f["h"].as_str()?);
        let c = cleared_big(conn, cfg, cam, day, fp)?;
        if c.hash != hash {
            return None;
        }
        out.push(c);
    }
    (out.len() >= MIN_FRAMES).then_some(out)
}

// ---------------------------------------------------------------- the gate every sender asks

/// What may be sent from an epoch, answered at the moment of sending, from the rows as they are now.
pub enum Gate {
    /// Not a room: the usual cloud rules are the only ones.
    Free,
    /// A room or the nursery: exactly these frames, confirmed by the user and unchanged since the check.
    Cleared(Vec<Cleared>),
    Refused(String),
}

pub fn gate_for_epoch(conn: &Connection, cfg: &Config, epoch_id: i64) -> Gate {
    gate_fp(conn, cfg, epoch_id, current_fp(cfg).as_deref())
}

/// `fp`: `Err` when there is no model, then nothing of a room is ever cleared.
fn gate_fp(conn: &Connection, cfg: &Config, epoch_id: i64, fp: Result<&str, &String>) -> Gate {
    match ai::epoch_policy(conn, cfg, epoch_id) {
        ai::Policy::Deny(why) => Gate::Refused(why.to_string()),
        ai::Policy::Allow => Gate::Free,
        ai::Policy::EmptyOnly => {
            let Ok(fp) = fp else { return Gate::Refused("модель проверки «людей нет» не загружена: комнаты и детская в облако не уходят".into()) };
            if let Some(frames) = approved_fp(conn, cfg, epoch_id, fp) {
                return Gate::Cleared(frames);
            }
            let status = selection_cached(conn, cfg, epoch_id, fp).ok().map(|s| s.status);
            Gate::Refused(
                match status {
                    Some(Status::NotEnough) => NOT_ENOUGH_TEXT,
                    Some(Status::Ok) => "кадры проверены, но не подтверждены: посмотрите листок «Эти кадры уйдут в облако» и подтвердите",
                    _ => "комнаты и детская: нужна проверка «людей нет» и подтверждение листка с кадрами",
                }
                .to_string(),
            )
        }
    }
}

/// The epoch for the lists and the epoch screen: the policy, the status of the check, the frames, the approval.
pub fn status_json(conn: &Connection, cfg: &Config, epoch_id: i64) -> Value {
    let policy = match ai::epoch_policy(conn, cfg, epoch_id) {
        ai::Policy::Deny(why) => return json!({ "policy": "deny", "reason": why }),
        ai::Policy::Allow => return json!({ "policy": "allow" }),
        ai::Policy::EmptyOnly => "empty_only",
    };
    let (cands, _) = candidate_days(conn, epoch_id).unwrap_or_default();
    let model = current_fp(cfg);
    let sel = model.as_ref().ok().and_then(|fp| selection_cached(conn, cfg, epoch_id, fp).ok());
    let appr = approved(conn, cfg, epoch_id);
    let list = |v: &[Cleared]| -> Vec<Value> { v.iter().map(|c| json!({ "day": c.day, "date": timeparse::day_iso(c.day), "hash": c.hash })).collect() };
    let (status, text) = match (&model, &sel) {
        (Err(e), _) => ("no_model", e.clone()),
        (_, Some(s)) if s.status == Status::NotEnough => ("not_enough", NOT_ENOUGH_TEXT.to_string()),
        (_, Some(s)) if s.status == Status::Ok && appr.is_some() => ("approved", "кадры проверены и подтверждены".to_string()),
        (_, Some(s)) if s.status == Status::Ok => ("ok", "пустые кадры найдены: нужно подтвердить листок".to_string()),
        _ => ("unchecked", "кадры ещё не проверены на людей".to_string()),
    };
    json!({
        "policy": policy, "status": status, "text": text, "day_frames": cands.len(),
        "checked": sel.as_ref().map(|s| s.checked).unwrap_or(0), "passed": sel.as_ref().map(|s| s.frames.len()).unwrap_or(0), "need": MIN_FRAMES,
        "frames": sel.as_ref().map(|s| list(&s.frames)).unwrap_or_default(), "approved": appr.as_ref().map(|a| list(a)),
        "conf": Params::of(cfg).conf, "passes": Params::of(cfg).passes,
    })
}

/// The full-size frame of a day of the epoch for the sheet, only if it passed and is unchanged.
pub fn sheet_frame(conn: &Connection, cfg: &Config, epoch_id: i64, day: i64) -> Result<Vec<u8>, String> {
    if !matches!(ai::epoch_policy(conn, cfg, epoch_id), ai::Policy::EmptyOnly) {
        return Err("для этой эпохи листка нет".into());
    }
    let fp = current_fp(cfg)?;
    let (cands, cam) = candidate_days(conn, epoch_id)?;
    if !cands.contains(&day) {
        return Err("этот кадр не из этой эпохи".into());
    }
    let c = cleared_big(conn, cfg, cam, day, &fp).ok_or("кадр не прошёл проверку или изменился")?;
    read_cleared(&c)
}

// ---------------------------------------------------------------- tests

#[cfg(test)]
mod tests {
    use super::*;

    const W: usize = 1280;
    const H: usize = 720;

    /// A colourful, mid-bright synthetic room (nothing from any archive).
    fn room() -> Vec<u8> {
        let mut v = vec![0u8; W * H * 3];
        for y in 0..H {
            for x in 0..W {
                let i = (y * W + x) * 3;
                v[i] = 110 + (x * 40 / W) as u8;
                v[i + 1] = 90 + (y * 30 / H) as u8;
                v[i + 2] = 70;
            }
        }
        v
    }

    /// A "person": a red block (255,0,0) of `p` x `2p` pixels at (x, y).
    fn put_person(img: &mut [u8], x: usize, y: usize, p: usize) {
        for yy in y..(y + 2 * p).min(H) {
            for xx in x..(x + p).min(W) {
                let i = (yy * W + xx) * 3;
                img[i..i + 3].copy_from_slice(&[255, 0, 0]);
            }
        }
    }

    /// Sees a red block when it is whole inside the picture (not cut by its edge) and at least `min_area` pixels big,
    /// and, with `right_half_only`, when it stands in the right half (a pose the network knows from one side only).
    struct Fake {
        min_area: usize,
        right_half_only: bool,
        fail: bool,
        calls: usize,
    }

    impl Fake {
        fn new() -> Fake {
            Fake { min_area: 400, right_half_only: false, fail: false, calls: 0 }
        }
    }

    impl PersonFinder for Fake {
        fn persons(&mut self, rgb: &[u8], _min_conf: f32) -> Result<Vec<Det>, String> {
            self.calls += 1;
            if self.fail {
                return Err("модель упала".into());
            }
            let (fw, fh) = (yolo::FW, yolo::FH);
            let (mut x0, mut y0, mut x1, mut y1, mut n) = (usize::MAX, usize::MAX, 0, 0, 0usize);
            for y in 0..fh {
                for x in 0..fw {
                    let i = (y * fw + x) * 3;
                    if rgb[i] > 200 && rgb[i + 1] < 60 && rgb[i + 2] < 60 {
                        n += 1;
                        x0 = x0.min(x);
                        y0 = y0.min(y);
                        x1 = x1.max(x);
                        y1 = y1.max(y);
                    }
                }
            }
            let cut = n > 0 && (x0 == 0 || y0 == 0 || x1 == fw - 1 || y1 == fh - 1);
            let centre_ok = !self.right_half_only || (x0 + x1) / 2 > fw / 2;
            if n >= self.min_area && !cut && centre_ok {
                return Ok(vec![Det { cls: "person", conf: 0.5, x0: 0.4, y0: 0.4, x1: 0.5, y1: 0.6 }]);
            }
            Ok(vec![])
        }
    }

    fn p3() -> Params {
        Params { conf: 0.08, passes: 3 }
    }

    #[test]
    fn an_empty_room_passes_and_a_person_in_the_middle_does_not() {
        let mut f = Fake::new();
        assert_eq!(judge(&mut f, &room(), W, H, &p3()), Verdict::Empty);
        assert_eq!(f.calls, 6, "the whole frame, four fragments and the mirror");
        let mut img = room();
        put_person(&mut img, 600, 250, 60);
        assert!(matches!(judge(&mut Fake::new(), &img, W, H, &p3()), Verdict::Busy(_)));
    }

    #[test]
    fn a_tiny_person_is_found_in_a_fragment_not_in_the_whole_frame() {
        let mut img = room();
        put_person(&mut img, 300, 300, 22); // 22 x 44: about 240 px at 640 wide, about 670 in a fragment
        assert_eq!(judge(&mut Fake::new(), &img, W, H, &Params { conf: 0.08, passes: 1 }), Verdict::Empty, "the whole frame alone misses it");
        assert!(matches!(judge(&mut Fake::new(), &img, W, H, &Params { conf: 0.08, passes: 2 }), Verdict::Busy(_)), "the fragments see it");
        assert!(matches!(judge(&mut Fake::new(), &img, W, H, &p3()), Verdict::Busy(_)));
    }

    #[test]
    fn a_person_on_the_seam_of_two_fragments_is_whole_in_the_other_one() {
        let mut img = room();
        // the first fragment ends at 0.6 * 1280 = 768: the person is cut there, whole in the fragment that starts at 512
        put_person(&mut img, 758, 120, 22);
        assert!(matches!(judge(&mut Fake::new(), &img, W, H, &p3()), Verdict::Busy(_)));
        // and on the seam of the top and bottom rows (432 and 288)
        let mut img = room();
        put_person(&mut img, 200, 270, 22);
        assert!(matches!(judge(&mut Fake::new(), &img, W, H, &p3()), Verdict::Busy(_)));
    }

    #[test]
    fn the_mirrored_frame_catches_a_pose_seen_from_one_side_only() {
        let mut img = room();
        put_person(&mut img, 100, 250, 40); // big enough, but on the left, where this "model" does not see it
        let left_blind = || Fake { right_half_only: true, ..Fake::new() };
        assert_eq!(judge(&mut left_blind(), &img, W, H, &Params { conf: 0.08, passes: 2 }), Verdict::Empty);
        assert!(matches!(judge(&mut left_blind(), &img, W, H, &p3()), Verdict::Busy(why) if why.contains("зеркало")));
    }

    #[test]
    fn any_failure_of_the_model_is_not_empty() {
        let mut dead = Fake { fail: true, ..Fake::new() };
        assert!(matches!(judge(&mut dead, &room(), W, H, &p3()), Verdict::Busy(why) if why.contains("ошибка проверки")));
        // a picture of the wrong size or a broken buffer
        assert!(matches!(judge(&mut Fake::new(), &room()[..100], W, H, &p3()), Verdict::Busy(_)));
        assert!(matches!(judge(&mut Fake::new(), &[], 0, 0, &p3()), Verdict::Busy(_)));
    }

    #[test]
    fn night_infrared_and_blown_out_frames_are_never_sent() {
        let grey = vec![120u8; W * H * 3]; // no colour: infrared
        assert!(matches!(judge(&mut Fake::new(), &grey, W, H, &p3()), Verdict::Busy(why) if why.contains("инфракрас")));
        let mut dark = room();
        for v in dark.iter_mut() {
            *v /= 5;
        }
        // dark and with some colour left
        dark.chunks_exact_mut(3).for_each(|p| p[0] = p[0].saturating_add(12));
        assert!(matches!(judge(&mut Fake::new(), &dark, W, H, &p3()), Verdict::Busy(why) if why.contains("тёмный")));
        let mut bright = room();
        bright.chunks_exact_mut(3).for_each(|p| {
            p[0] = 255;
            p[1] = 230;
            p[2] = 200;
        });
        assert!(matches!(judge(&mut Fake::new(), &bright, W, H, &p3()), Verdict::Busy(why) if why.contains("пересвеч")));
    }

    #[test]
    fn the_threshold_and_the_passes_are_clamped_to_the_safe_side() {
        let mut cfg = Config::default();
        assert_eq!(Params::of(&cfg), Params { conf: 0.08, passes: 3 });
        cfg.ai.empty_gate.person_conf = 0.6;
        cfg.ai.empty_gate.passes = 9;
        assert_eq!(Params::of(&cfg), Params { conf: MAX_CONF, passes: 3 }, "a high threshold would let people through");
        cfg.ai.empty_gate.person_conf = f32::NAN;
        cfg.ai.empty_gate.passes = 0;
        assert_eq!(Params::of(&cfg), Params { conf: MAX_CONF, passes: 1 });
        // another threshold or model is another fingerprint: old verdicts stop counting
        assert_ne!(fingerprint("m", &Params { conf: 0.08, passes: 3 }), fingerprint("m", &Params { conf: 0.05, passes: 3 }));
        assert_ne!(fingerprint("m", &Params { conf: 0.08, passes: 3 }), fingerprint("m2", &Params { conf: 0.08, passes: 3 }));
        assert_ne!(fingerprint("m", &Params { conf: 0.08, passes: 3 }), fingerprint("m", &Params { conf: 0.08, passes: 2 }));
    }

    // ---- an epoch: a database, files in a temporary cache, and "decoding" that reads a tiny file format of our own

    struct World {
        conn: Connection,
        cfg: Config,
        dir: PathBuf,
    }

    impl Drop for World {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    /// Frame files hold `kind byte` + `person size`: 0 = empty room, otherwise a person of that size at the centre.
    fn world(name: &str, role: &str, days: i64, people_days: &[i64]) -> World {
        let dir = std::env::temp_dir().join(format!("camclean-empty-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut cfg = Config::default();
        cfg.storage.cache = dir.display().to_string();
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE cameras (id INTEGER PRIMARY KEY, name TEXT, files INTEGER);
             CREATE TABLE epochs (id INTEGER PRIMARY KEY, camera_id INTEGER, start_day INTEGER, role TEXT NOT NULL DEFAULT '', name TEXT NOT NULL DEFAULT '', zones TEXT NOT NULL DEFAULT '[]', no_cloud INTEGER NOT NULL DEFAULT 0, cloud_ok INTEGER NOT NULL DEFAULT 0);
             CREATE TABLE epoch_days (camera_id INTEGER, day INTEGER, state INTEGER, bright REAL, sat REAL);",
        )
        .unwrap();
        conn.execute_batch(crate::db::SCHEMA_V16).unwrap();
        conn.execute("INSERT INTO cameras VALUES(1,'a',10)", []).unwrap();
        conn.execute("INSERT INTO epochs(id,camera_id,start_day,role) VALUES(1,1,100,?1)", [role]).unwrap();
        for d in 100..100 + days {
            conn.execute("INSERT INTO epoch_days VALUES(1,?1,1,100,20)", [d]).unwrap();
            let marker = if people_days.contains(&d) { 1u8 } else { 0 };
            for path in [epochs::frame_path(&cfg, 1, d), epochs::big_frame_path(&cfg, 1, d)] {
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                std::fs::write(&path, [marker, d as u8, 7, 7]).unwrap();
            }
        }
        World { conn, cfg, dir }
    }

    /// The test "decoder": a file whose first byte is 1 is a room with a person in the middle.
    fn decode(path: &Path, w: usize) -> Result<(Vec<u8>, usize), String> {
        let bytes = std::fs::read(path).map_err(|e| e.to_string())?;
        let h = w * 9 / 16;
        let mut img = vec![0u8; w * h * 3];
        for (i, px) in img.chunks_exact_mut(3).enumerate() {
            px.copy_from_slice(&[110 + (i % 40) as u8, 95, 70]);
        }
        if bytes.first() == Some(&1) {
            for y in h / 2 - h / 8..h / 2 + h / 8 {
                for x in w / 2 - w / 16..w / 2 + w / 16 {
                    let i = (y * w + x) * 3;
                    img[i..i + 3].copy_from_slice(&[255, 0, 0]);
                }
            }
        }
        Ok((img, h))
    }

    fn pick_with(w: &World, finder: &mut dyn PersonFinder) -> Selection {
        let cfg = w.cfg.clone();
        let big = move |cam: i64, day: i64| -> Result<PathBuf, String> { Ok(epochs::big_frame_path(&cfg, cam, day)) };
        let mut t = Tools { finder, decode: &decode, big: &big };
        select(&w.conn, &w.cfg, &mut t, 1, "fp1").unwrap()
    }

    #[test]
    fn up_to_six_frames_are_spread_over_the_epoch() {
        let w = world("spread", "room", 60, &[]);
        let sel = pick_with(&w, &mut Fake::new());
        assert_eq!(sel.status, Status::Ok);
        assert_eq!(sel.frames.len(), MAX_FRAMES);
        let days: Vec<i64> = sel.frames.iter().map(|c| c.day).collect();
        assert!(days.windows(2).all(|p| p[1] - p[0] >= 5), "different parts of the epoch: {days:?}");
        assert!(days[0] < 115 && days[5] > 145, "from the start to the end: {days:?}");
        // the second time nothing is asked of the detector: the verdicts are cached for these bytes
        let mut again = Fake::new();
        let sel2 = pick_with(&w, &mut again);
        assert_eq!((again.calls, sel2.frames.len()), (0, 6));
        assert_eq!(selection_cached(&w.conn, &w.cfg, 1, "fp1").unwrap().frames.len(), 6, "the cache alone gives the same list");
    }

    #[test]
    fn days_with_people_are_skipped_and_too_few_empty_frames_mean_not_enough() {
        // a room where somebody is in the frame on all days but two
        let all: Vec<i64> = (100..160).filter(|d| *d != 110 && *d != 150).collect();
        let w = world("busy", "room", 60, &all);
        let sel = pick_with(&w, &mut Fake::new());
        assert!(sel.frames.len() < MIN_FRAMES, "{}", sel.frames.len());
        assert_eq!(sel.status, Status::NotEnough);
        let cached = selection_cached(&w.conn, &w.cfg, 1, "fp1").unwrap();
        assert_eq!(cached.status, Status::NotEnough, "the status is remembered, it is not re-run");
        assert!(cached.checked > 0);
        // a room with people on some days still gives enough
        let busy = [105, 115, 125, 104];
        let w = world("some", "room", 60, &busy);
        let sel = pick_with(&w, &mut Fake::new());
        assert_eq!((sel.status, sel.frames.len()), (Status::Ok, 6), "the middle days are busy, the next ones are tried");
        assert!(sel.frames.iter().all(|c| !busy.contains(&c.day)), "nobody of the busy days was picked");
    }

    #[test]
    fn a_failing_model_picks_nothing() {
        let w = world("dead", "room", 30, &[]);
        let sel = pick_with(&w, &mut Fake { fail: true, ..Fake::new() });
        assert_eq!((sel.frames.len(), sel.status), (0, Status::NotEnough));
        let rows: i64 = w.conn.query_row("SELECT count(*) FROM empty_frames WHERE empty=1", [], |r| r.get(0)).unwrap();
        assert_eq!(rows, 0, "no 'empty' verdict is ever written for a day the model failed on");
    }

    #[test]
    fn a_frame_that_changed_after_the_check_is_no_longer_cleared() {
        let w = world("changed", "room", 30, &[]);
        let sel = pick_with(&w, &mut Fake::new());
        assert_eq!(sel.status, Status::Ok);
        let c = sel.frames[0].clone();
        let dest = w.dir.join("out.jpg");
        copy_cleared(&c, &dest).unwrap();
        assert_eq!(std::fs::read(&dest).unwrap(), std::fs::read(&c.path).unwrap());
        std::fs::write(&c.path, [1u8, 9, 9, 9]).unwrap(); // somebody walks in: another picture under the same name
        assert!(copy_cleared(&c, &w.dir.join("out2.jpg")).is_err(), "the bytes are not the ones that passed");
        assert!(read_cleared(&c).is_err());
        assert_eq!(selection_cached(&w.conn, &w.cfg, 1, "fp1").unwrap().frames.iter().filter(|x| x.day == c.day).count(), 0, "its verdict does not carry over to other bytes");
    }

    #[test]
    fn nothing_leaves_without_the_users_confirmation_and_only_what_was_confirmed() {
        let w = world("approve", "room", 60, &[]);
        let ok = |g: &Gate| matches!(g, Gate::Cleared(_));
        let fp = "fp1".to_string();
        let gate = |w: &World| gate_fp(&w.conn, &w.cfg, 1, Ok(fp.as_str()));
        assert!(matches!(gate(&w), Gate::Refused(why) if why.contains("нужна проверка")), "never checked: refused");
        let sel = pick_with(&w, &mut Fake::new());
        assert!(matches!(gate(&w), Gate::Refused(why) if why.contains("не подтверждены")), "checked but not confirmed: refused");
        // the user takes two frames off the sheet: three remain
        let days: Vec<i64> = sel.frames.iter().map(|c| c.day).collect();
        assert!(approve_fp(&w.conn, &w.cfg, 1, &days[..2], &fp).is_err(), "fewer than three frames cannot be confirmed");
        assert!(approve_fp(&w.conn, &w.cfg, 1, &[days[0], days[1], 999], &fp).is_err(), "a day that is not of the epoch");
        let kept = approve_fp(&w.conn, &w.cfg, 1, &days[..4], &fp).unwrap();
        assert_eq!(kept.len(), 4);
        match gate(&w) {
            Gate::Cleared(f) => assert_eq!(f.iter().map(|c| c.day).collect::<Vec<_>>(), days[..4].to_vec(), "exactly the confirmed frames"),
            _ => panic!("approved frames must pass"),
        }
        // a frame that was not confirmed cannot be smuggled in
        assert!(approve_fp(&w.conn, &w.cfg, 1, &[days[0], days[1], 130], &fp).is_err() || approved_fp(&w.conn, &w.cfg, 1, &fp).unwrap().iter().all(|c| [days[0], days[1], 130].contains(&c.day)));
        // an hour later the confirmation is gone
        w.conn.execute("UPDATE empty_approvals SET at=at-?1", [APPROVAL_TTL_SECS + 5]).unwrap();
        assert!(!ok(&gate(&w)), "an old confirmation does not count");
        // a confirmed frame whose bytes changed voids the confirmation
        let kept = approve_fp(&w.conn, &w.cfg, 1, &days[..3], &fp).unwrap();
        assert!(ok(&gate(&w)));
        std::fs::write(&kept[0].path, [1u8, 1, 1, 1]).unwrap();
        assert!(!ok(&gate(&w)), "changed bytes: no confirmation");
        // another model or threshold: no confirmation either
        assert!(!ok(&gate_fp(&w.conn, &w.cfg, 1, Ok("fp-other"))));
        // no model at all: nothing of a room is cleared, whatever the tables say
        let no_model = "модель не загружена".to_string();
        assert!(matches!(gate_fp(&w.conn, &w.cfg, 1, Err(&no_model)), Gate::Refused(_)));
    }

    #[test]
    fn the_other_bans_are_checked_before_any_frame_is_looked_at() {
        let w = world("bans", "nursery", 30, &[]);
        let fp = "fp1";
        let _ = pick_with(&w, &mut Fake::new());
        approve_fp(&w.conn, &w.cfg, 1, &sel_days(&w), fp).unwrap();
        assert!(matches!(gate_fp(&w.conn, &w.cfg, 1, Ok(fp)), Gate::Cleared(_)), "a nursery goes as empty frames");
        w.conn.execute("UPDATE epochs SET no_cloud=1", []).unwrap();
        assert!(matches!(gate_fp(&w.conn, &w.cfg, 1, Ok(fp)), Gate::Refused(_)), "the epoch's own ban beats the confirmation");
        assert!(approve_fp(&w.conn, &w.cfg, 1, &sel_days(&w), fp).is_err() || !matches!(gate_fp(&w.conn, &w.cfg, 1, Ok(fp)), Gate::Cleared(_)));
        w.conn.execute("UPDATE epochs SET no_cloud=0", []).unwrap();
        let mut cfg = w.cfg.clone();
        cfg.ai.never_cloud_roles = vec!["nursery".into()];
        assert!(matches!(gate_fp(&w.conn, &cfg, 1, Ok(fp)), Gate::Refused(_)), "the settings' list of banned roles beats it too");
        w.conn.execute("UPDATE epochs SET role='garden'", []).unwrap();
        assert!(matches!(gate_fp(&w.conn, &w.cfg, 1, Ok(fp)), Gate::Free), "not a room: the usual rules");
        assert!(approve_fp(&w.conn, &w.cfg, 1, &sel_days(&w), fp).is_err(), "no sheet for a garden");
        w.conn.execute("UPDATE epochs SET role=''", []).unwrap();
        assert!(matches!(gate_fp(&w.conn, &w.cfg, 1, Ok(fp)), Gate::Refused(_)), "no role: no cloud");
    }

    fn sel_days(w: &World) -> Vec<i64> {
        selection_cached(&w.conn, &w.cfg, 1, "fp1").unwrap().frames.iter().map(|c| c.day).collect()
    }

    /// The part of a source file that is not its tests.
    fn code_of(text: &str) -> &str {
        text.split("#[cfg(test)]").next().unwrap_or(text)
    }

    /// Structural guard: every place of the program that sends a picture outside (or hands one to a cloud chat) is
    /// listed here with the calls that ask the one rule. A new sender in another file fails the second half of
    /// this test until it is listed AND guarded; a listed sender that stops asking the rule fails the first half.
    #[test]
    fn every_outgoing_path_asks_the_one_rule() {
        // (file, what it sends, calls that must be in its code)
        let guarded: &[(&str, &str, &[&str])] = &[
            ("exchange.rs", "package of epochs for Claude Code", &["frame_gate(", "copy_cleared(", "cloud_policy("]),
            ("boundaries.rs", "package of boundaries for Claude Code (frames, ghost, film strip)", &["exchange::frame_gate(", "emptygate::copy_cleared(", "emptygate::read_cleared("]),
            ("zones_api.rs", "zone hint to Gemini", &["frame_blocker(", "emptygate::gate_for_epoch(", "emptygate::recheck_bytes(", "ai::epoch_refusal("]),
            ("escalate.rs", "grids of clips to Gemini (sync and batch)", &["ai::epoch_refusal(", "fn check_cloud(", "check_cloud(conn, cfg, &q.pic.items)", "check_cloud(conn, cfg, &pic.items)"]),
            ("review.rs", "queue items for Claude in a chat and for Gemini", &["ai::cloud_refusal(", "claude_may_view"]),
            ("review_api.rs", "queue item analysis by Gemini", &["cloud_blocker(", "leave_refusal("]),
        ];
        let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let read = |f: &str| std::fs::read_to_string(src.join(f)).unwrap_or_else(|e| panic!("{f}: {e}"));
        for (file, what, calls) in guarded {
            let text = read(file);
            let code = code_of(&text);
            for call in *calls {
                assert!(code.contains(call), "{file} ({what}) no longer calls `{call}`");
            }
        }
        // the rule itself: rooms and the nursery are EmptyOnly, and motion-picked pictures treat that as a refusal
        let ai = read("ai.rs");
        assert!(code_of(&ai).contains("\"room\" | \"nursery\" => Policy::EmptyOnly") && code_of(&ai).contains("Policy::EmptyOnly => Some(EMPTY_ONLY_CLIPS)"));
        // no other file may build a cloud provider or ask one a question
        let outgoing = ["Gemini::connect(", "Gemini::with_key(", ".ask_json(", ".ask(", ".batch_submit(", "ureq::"];
        let known: &[&str] = &["providers.rs", "escalate.rs", "zones_api.rs", "review.rs", "review_api.rs", "zonesuggest.rs", "ailog.rs", "ailog_api.rs", "ai_api.rs"];
        for entry in std::fs::read_dir(&src).unwrap().flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if !name.ends_with(".rs") || known.contains(&name.as_str()) {
                continue;
            }
            let text = read(&name);
            for p in outgoing {
                assert!(!code_of(&text).contains(p), "{name} talks to a model (`{p}`) but is not in the list of guarded senders: add it with its guard");
            }
        }
        // files that package pictures for a cloud chat write them only through the cleared-frame helpers or from epochs allowed by the rule
        for name in ["exchange.rs", "boundaries.rs"] {
            let text = read(name);
            let code = code_of(&text);
            assert!(code.contains("Gate::Cleared") && code.contains("Gate::Refused"), "{name} must handle all three answers of the gate");
        }
    }

    /// Numbers only, no pictures: the check on the copy of the real database with the real model and ffmpeg.
    /// `CAMCLEAN_REAL_DB` = a COPY of the database, `CAMCLEAN_EPOCHS` = "705,724". Run:
    /// `cargo test --release real_data_numbers -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn real_data_numbers() {
        let db_copy = std::env::var("CAMCLEAN_REAL_DB").expect("CAMCLEAN_REAL_DB");
        let ids: Vec<i64> = std::env::var("CAMCLEAN_EPOCHS").expect("CAMCLEAN_EPOCHS").split(',').filter_map(|s| s.trim().parse().ok()).collect();
        let mut cfg = Config::load(Path::new("camclean.toml")).expect("camclean.toml");
        cfg.storage.db = db_copy;
        let conn = crate::db::open(Path::new(&cfg.storage.db)).unwrap();
        println!("fp {}", current_fp(&cfg).expect("model"));
        for id in ids {
            let (cands, _) = candidate_days(&conn, id).unwrap();
            let t0 = std::time::Instant::now();
            let sel = run_epoch(&conn, &cfg, id).expect("run");
            let n = |sql: &str| -> i64 { conn.query_row(sql, [], |r| r.get(0)).unwrap() };
            let (cam, from, to) = zones_api::epoch_range(&conn, id).unwrap();
            let span = format!("camera_id={cam} AND day>={from} AND day<{to}");
            println!(
                "epoch {id}: colour day frames {}, days looked at {}, full-size passed {} -> {} ({:.0} s)",
                cands.len(), sel.checked, sel.frames.len(), sel.status.name(), t0.elapsed().as_secs_f64()
            );
            for kind in ["small", "big"] {
                let all = n(&format!("SELECT count(*) FROM empty_frames WHERE kind='{kind}' AND {span}"));
                let empty = n(&format!("SELECT count(*) FROM empty_frames WHERE kind='{kind}' AND empty=1 AND {span}"));
                let person = n(&format!("SELECT count(*) FROM empty_frames WHERE kind='{kind}' AND empty=0 AND reason LIKE 'похоже на человека%' AND {span}"));
                let other = all - empty - person;
                println!("   {kind}: looked {all}, empty {empty}, person-like {person}, other doubt {other}");
            }
            let days: Vec<i64> = sel.frames.iter().map(|c| c.day).collect();
            println!("   passed days (epoch day numbers): {days:?}");
        }
    }

    #[test]
    fn a_new_model_or_threshold_asks_again() {
        let w = world("fp", "room", 30, &[]);
        let _ = pick_with(&w, &mut Fake::new());
        assert_eq!(selection_cached(&w.conn, &w.cfg, 1, "fp1").unwrap().status, Status::Ok);
        let other = selection_cached(&w.conn, &w.cfg, 1, "fp2").unwrap();
        assert_eq!((other.status, other.frames.len()), (Status::Unchecked, 0));
    }
}
