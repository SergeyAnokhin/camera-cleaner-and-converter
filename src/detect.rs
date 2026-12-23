//! Stage `detect` (docs/design.md §4 step 5, docs/methods.md): who is in the frame.
//! READ ONLY on the share.
//!
//! For every clip with motion outside the noise mask (the *gate*) up to five frames around
//! the second of the motion peak are taken (one ffmpeg call, 640x360, 1 frame/s) and shown to
//! YOLO. A found object *counts* only when its box **moves** (pixels of the box that lie outside
//! the mask change between neighbouring frames: an armchair taken for "person 0.54" does not
//! move) and lies in a plausible area of the epoch (zones drawn by the user; without zones: not
//! in the noise mask). The clip then gets a verdict:
//!
//! * `person`, `animal` (cat / dog, confident), `bird` - counted objects;
//! * `unsure` - doubtful: an animal of an unknown species (COCO has no fox, weasel, hedgehog),
//!   a weak detection, or a night blob on the ground in the animals' zone that nothing explains;
//! * `none`.
//!
//! A second, cheap kind of work serves the *empty room* check of the nursery: one quiet clip
//! per ten minutes is shown to YOLO over three frames spread across the clip, and only the
//! question "is there a person-like box at all" is recorded (a sleeping child does not move).
//!
//! Every result carries the model id and a hash of the parameters + the motion hash of the
//! epoch; a change of any of them makes the old rows stale and only those clips are redone.
//! One row per clip is written right after the clip, so the stage resumes where it stopped.

use crate::analysis::{self, EpochCtx, EpochInfo};
use crate::config::Config;
use crate::indexer::DENSE_CLIPS;
use crate::motion::{self, AnErr, Params as MParams, Selected};
use crate::stage::{share_alive, wait_for_share, StageJob, Unit};
use crate::yolo::{self, Det};
use crate::{db, sys};
use rusqlite::{params, Connection};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

pub const METHOD: &str = "d1";
/// Time per clip when nothing has been measured yet (seconds, one worker).
pub const DEFAULT_CLIP_SECS: f64 = 3.0;
const GRAB_TIMEOUT: Duration = Duration::from_secs(120);
/// Frames are 640x360; the movement of boxes is measured on a 320x180 copy (the motion grid).
const HW: usize = motion::FW;
const HH: usize = motion::FH;

#[derive(Clone, Debug)]
pub struct DParams {
    /// Frames around the motion peak (3..=5 are actually shown to YOLO: see `min_frames`).
    pub frames: usize,
    /// At least this many frames are shown before the "nothing there, stop early" shortcut.
    pub min_frames: usize,
    /// Seconds before the peak where the window starts.
    pub before: f64,
    /// Detections below this confidence are dropped (persons: `person_seen_conf`).
    pub min_conf: f32,
    pub person_seen_conf: f32,
    /// Confidence a moving box needs to count, per group.
    pub person_conf: f32,
    pub animal_conf: f32,
    pub bird_conf: f32,
    /// A cat / dog at least this confident is "animal"; anything less is "unsure: species".
    pub pet_conf: f32,
    /// One frame is enough above this confidence; below it the object must be seen in two frames.
    pub strong_conf: f32,
    /// Share of the box (outside the mask) that must change between two frames, and at least so many pixels (of 320x180).
    pub move_frac: f32,
    pub move_px: usize,
    /// At least this share of the box must lie outside the noise mask.
    pub min_outside: f32,
    /// Share of the box that must lie in a plausible area (or its foot point).
    pub zone_overlap: f32,
    /// Gate: clips whose largest change outside the mask is below this get no detector (they are quiet).
    pub gate: f32,
    /// Night blob in the animals' zone (share of the frame) that makes a clip `unsure`.
    pub night_blob: f32,
    /// Empty-room samples: one quiet clip per this many seconds.
    pub sample_step: i64,
    /// Outdoors: a nameless animal that sits still counts from this confidence (moving or not).
    pub still_conf: f32,
}

impl Default for DParams {
    fn default() -> Self {
        Self {
            frames: 5,
            min_frames: 3,
            before: 2.0,
            min_conf: 0.20,
            person_seen_conf: 0.15,
            person_conf: 0.35,
            animal_conf: 0.30,
            bird_conf: 0.35,
            pet_conf: 0.50,
            strong_conf: 0.60,
            move_frac: 0.05,
            move_px: 30,
            min_outside: 0.30,
            zone_overlap: 0.40,
            gate: crate::blocks::TRACE,
            night_blob: 0.006,
            sample_step: 600,
            still_conf: 0.35,
        }
    }
}

impl DParams {
    pub fn text(&self) -> String {
        format!("{METHOD}|{self:?}")
    }
}

/// Roles whose clips are looked at by the detector. "Shelf / closed" and "test" are not.
pub fn wants_detect(role: &str) -> bool {
    matches!(role, "nursery" | "garden" | "coop" | "trap" | "room" | "street" | "other")
}

/// Roles where a four-legged visitor is a pest that matters most.
pub fn predator_role(role: &str) -> bool {
    matches!(role, "coop" | "trap")
}

/// Outdoor places where a sitting or far animal is a find. Indoors toys and pets would drown it.
pub fn wild_role(role: &str) -> bool {
    matches!(role, "garden" | "coop" | "trap" | "other")
}

/// Is a clip without motion shown to the detector as well? An animal that sits still or is far away
/// does not move enough pixels: on real camera-trap videos a third of the animals were in "quiet"
/// clips (docs/methods.md). Hens by day are the exception.
pub fn looks_at_quiet(role: &str, night: bool) -> bool {
    wild_role(role) && (role != "coop" || night)
}

/// Hash a detect row must carry to count as current for an epoch.
pub fn hash_for(model_id: &str, p: &DParams, motion_hash: &str) -> String {
    db::fnv_hex(&[model_id.as_bytes(), p.text().as_bytes(), motion_hash.as_bytes()])
}

// ---------------------------------------------------------------- frames

#[cfg(windows)]
fn hide_window(cmd: &mut Command) {
    use std::os::windows::process::CommandExt;
    cmd.creation_flags(0x0800_0000);
}
#[cfg(not(windows))]
fn hide_window(_cmd: &mut Command) {}

/// What to cut out of a clip.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Cut {
    /// `n` frames, one per second, from `start`.
    Window { start: f64, n: usize },
    /// `n` frames spread over a quiet clip, `step` seconds apart, from `start`.
    Spread { start: f64, step: f64, n: usize },
}

impl Cut {
    pub fn around_peak(peak: f64, dur: f64, p: &DParams) -> Cut {
        let n = p.frames.max(1);
        let latest = (dur - n as f64).max(0.0);
        Cut::Window { start: (peak - p.before).clamp(0.0, latest), n }
    }

    pub fn spread(dur: f64) -> Cut {
        // From the very first frame: whoever started the recording is often gone two seconds later.
        Cut::Spread { start: 0.0, step: (dur / 3.0).floor().max(2.0), n: 3 }
    }

    pub fn times(&self) -> Vec<f64> {
        match *self {
            Cut::Window { start, n } => (0..n).map(|i| start + i as f64).collect(),
            Cut::Spread { start, step, n } => (0..n).map(|i| start + i as f64 * step).collect(),
        }
    }
}

/// Decodes the frames of `cut` as RGB 640x360. Fewer than asked is fine (short or damaged clip).
pub fn grab_frames(ffmpeg: &str, clip: &Path, cut: Cut, cancel: &dyn Fn() -> bool) -> Result<Vec<Vec<u8>>, AnErr> {
    // Frames spread over a clip come from its key frames: eight times faster than decoding all of it.
    // A clip with too few of them is decoded in full.
    if let Cut::Spread { n, .. } = cut {
        let quick = grab_with(ffmpeg, clip, cut, true, cancel);
        match &quick {
            Ok(f) if f.len() < n.min(2) => {}
            Err(AnErr::Failed(_)) => {}
            _ => return quick,
        }
    }
    grab_with(ffmpeg, clip, cut, false, cancel)
}

fn grab_with(ffmpeg: &str, clip: &Path, cut: Cut, key_frames: bool, cancel: &dyn Fn() -> bool) -> Result<Vec<Vec<u8>>, AnErr> {
    let (start, fps, n) = match cut {
        Cut::Window { start, n } => (start, "1".to_string(), n),
        Cut::Spread { start, step, n } => (start, format!("1/{step:.0}"), n),
    };
    let mut cmd = Command::new(ffmpeg);
    cmd.args(["-nostdin", "-nostats", "-v", "error"]);
    if key_frames {
        cmd.args(["-skip_frame", "nokey"]);
    }
    // `round=up` below: the frame of second N is the one shown at N, so the very first one is not lost.
    if start > 0.0 {
        cmd.args(["-ss", &format!("{start:.1}")]);
    }
    cmd.arg("-i").arg(clip);
    cmd.args(["-an", "-sn", "-vf", &format!("fps={fps}:round=up,scale={}:{}:flags=area", yolo::FW, yolo::FH)]);
    cmd.args(["-frames:v", &n.to_string(), "-f", "rawvideo", "-pix_fmt", "rgb24", "pipe:1"]);
    cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    hide_window(&mut cmd);
    let mut child = cmd.spawn().map_err(|e| AnErr::Failed(format!("ffmpeg не запускается: {e}")))?;
    let mut out = child.stdout.take().expect("piped");
    let mut err = child.stderr.take().expect("piped");
    let out_reader = std::thread::spawn(move || {
        let mut v = Vec::new();
        let _ = out.read_to_end(&mut v);
        v
    });
    let err_reader = std::thread::spawn(move || {
        let mut s = String::new();
        let _ = err.read_to_string(&mut s);
        s
    });
    let t0 = Instant::now();
    let (mut cancelled, mut timed_out) = (false, false);
    let status = loop {
        match child.try_wait() {
            Ok(Some(s)) => break Some(s),
            Ok(None) => {
                if cancel() {
                    cancelled = true;
                } else if t0.elapsed() > GRAB_TIMEOUT {
                    timed_out = true;
                }
                if cancelled || timed_out {
                    let _ = child.kill();
                    let _ = child.wait();
                    break None;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(_) => break None,
        }
    };
    let bytes = out_reader.join().unwrap_or_default();
    let stderr = err_reader.join().unwrap_or_default();
    if cancelled {
        return Err(AnErr::Cancelled);
    }
    if timed_out {
        return Err(AnErr::Failed("ffmpeg завис (шара не отвечает?), остановлен через 120 с".into()));
    }
    let size = yolo::FW * yolo::FH * 3;
    let frames: Vec<Vec<u8>> = bytes.chunks_exact(size).map(|c| c.to_vec()).collect();
    if frames.is_empty() && !status.map(|s| s.success()).unwrap_or(false) {
        let tail: String = stderr.trim().lines().last().unwrap_or("").chars().take(200).collect();
        return Err(AnErr::Failed(if tail.is_empty() { "ffmpeg не вернул кадров".into() } else { tail }));
    }
    Ok(frames)
}

// ---------------------------------------------------------------- movement of boxes

/// 640x360 RGB -> 320x180 RGB by 2x2 averaging (the grid the motion stage works on).
fn halve(rgb: &[u8]) -> Vec<u8> {
    let mut out = vec![0u8; HW * HH * 3];
    for y in 0..HH {
        for x in 0..HW {
            for c in 0..3 {
                let at = |dx: usize, dy: usize| rgb[((2 * y + dy) * yolo::FW + 2 * x + dx) * 3 + c] as u32;
                out[(y * HW + x) * 3 + c] = ((at(0, 0) + at(1, 0) + at(0, 1) + at(1, 1) + 2) / 4) as u8;
            }
        }
    }
    out
}

/// Changed-pixel masks (320x180, 0/1) between neighbouring frames: entry `i` is the pair
/// (frame i, frame i+1); `None` for a flash (infrared switch, headlights) that says nothing.
pub fn change_masks(frames: &[Vec<u8>], night: bool, mp: &MParams) -> Vec<Option<Vec<u8>>> {
    let thr = if night { mp.thr_night } else { mp.thr_day };
    let mut gray = vec![0u8; HW * HH];
    let mut tmp = vec![0u16; HW * HH];
    let mut blurred: Vec<(Vec<u8>, f32)> = Vec::new();
    for f in frames {
        let small = halve(f);
        let (mean, _) = motion::gray_stats(&small, &mut gray);
        let mut b = vec![0u8; HW * HH];
        motion::box3(&gray, &mut b, &mut tmp);
        blurred.push((b, mean));
    }
    let mut out = Vec::new();
    for w in blurred.windows(2) {
        let ((a, ma), (b, mb)) = (&w[0], &w[1]);
        let shift = (ma - mb).round() as i32;
        let mut mask = vec![0u8; HW * HH];
        let mut changed = 0usize;
        for i in 0..HW * HH {
            if (b[i] as i32 - a[i] as i32 + shift).abs() > thr {
                mask[i] = 1;
                changed += 1;
            }
        }
        let flash = changed as f32 / (HW * HH) as f32 > mp.flash_frac || (ma - mb).abs() > mp.flash_bright;
        out.push(if flash { None } else { Some(mask) });
    }
    out
}

/// One box seen in one frame, with what the neighbourhood says about it.
#[derive(Clone, Debug)]
pub struct Cand {
    pub t: f64,
    pub det: Det,
    /// Share of the box's unmasked pixels that changed (best of the neighbouring pairs); `None` = not measurable.
    pub moving: Option<f32>,
    pub changed: usize,
    pub in_zone: bool,
    /// Share of the box outside the noise mask.
    pub outside: f32,
    pub counted: bool,
}

fn pixel_box(d: &Det) -> (usize, usize, usize, usize) {
    let x0 = ((d.x0 * HW as f32).floor() as usize).min(HW - 1);
    let y0 = ((d.y0 * HH as f32).floor() as usize).min(HH - 1);
    let x1 = ((d.x1 * HW as f32).ceil() as usize).clamp(x0 + 1, HW);
    let y1 = ((d.y1 * HH as f32).ceil() as usize).clamp(y0 + 1, HH);
    (x0, y0, x1, y1)
}

pub(crate) fn group_conf(cls: &str, p: &DParams) -> f32 {
    match cls {
        "person" => p.person_conf,
        "bird" => p.bird_conf,
        _ => p.animal_conf,
    }
}

/// Measures a box: motion inside it (frame `f` of `pairs`+1 frames), outside-mask share, zone.
pub fn measure(d: &Det, f: usize, pairs: &[Option<Vec<u8>>], sel: &Selected, p: &DParams) -> (Option<f32>, usize, bool, f32) {
    let (x0, y0, x1, y1) = pixel_box(d);
    let area = ((x1 - x0) * (y1 - y0)) as f32;
    let (mut outside, mut plaus) = (0usize, 0usize);
    for y in y0..y1 {
        for x in x0..x1 {
            outside += sel.outside[y * HW + x] as usize;
            if !sel.plaus.is_empty() {
                plaus += sel.plaus[y * HW + x] as usize;
            }
        }
    }
    let in_zone = if sel.plaus.is_empty() {
        true
    } else {
        let foot = sel.plaus[(y1 - 1) * HW + (x0 + x1) / 2] != 0;
        plaus as f32 / area >= p.zone_overlap || foot
    };
    let mut best: Option<(f32, usize)> = None;
    for pi in [f.checked_sub(1), Some(f)].into_iter().flatten() {
        let Some(Some(mask)) = pairs.get(pi) else { continue };
        let mut changed = 0usize;
        for y in y0..y1 {
            for x in x0..x1 {
                if sel.outside[y * HW + x] != 0 && mask[y * HW + x] != 0 {
                    changed += 1;
                }
            }
        }
        let ratio = changed as f32 / outside.max(1) as f32;
        if best.is_none_or(|b| ratio > b.0) {
            best = Some((ratio, changed));
        }
    }
    (best.map(|b| b.0), best.map(|b| b.1).unwrap_or(0), in_zone, outside as f32 / area)
}

/// Everything but the confidence: the box moves, lies in a plausible area, mostly outside the mask.
pub fn geo_ok(c: &Cand, p: &DParams) -> bool {
    c.moving.is_some_and(|m| m >= p.move_frac) && c.changed >= p.move_px && c.in_zone && c.outside >= p.min_outside
}

pub fn is_counted(c: &Cand, p: &DParams) -> bool {
    c.det.conf >= group_conf(c.det.cls, p) && geo_ok(c, p)
}

// ---------------------------------------------------------------- the verdict of a clip

#[derive(Clone, Debug, PartialEq)]
pub struct Judged {
    pub verdict: &'static str,
    pub best: Option<Cand2>,
    pub prio: i64,
    pub person_seen: bool,
    pub flags: Vec<&'static str>,
}

/// The best object of a clip (what the gallery shows).
#[derive(Clone, Debug, PartialEq)]
pub struct Cand2 {
    pub t: f64,
    pub cls: &'static str,
    pub conf: f32,
    pub b: [f32; 4],
}

impl From<&Cand> for Cand2 {
    fn from(c: &Cand) -> Self {
        Cand2 { t: c.t, cls: c.det.cls, conf: c.det.conf, b: [c.det.x0, c.det.y0, c.det.x1, c.det.y1] }
    }
}

pub(crate) fn group_of(cls: &str) -> usize {
    match cls {
        "person" => 0,
        "bird" => 1,
        _ => 2,
    }
}

/// Is a nameless animal of MegaDetector really a bird? It takes hens and crows for animals (98 %),
/// YOLO names about 60 % of them. A bird is boring, a fox is not, so YOLO's word must be fairly
/// strong. In a coop by day everything that moves is a hen unless YOLO names a mammal; at night hens
/// sleep, so a moving animal is a visitor.
fn settle(role: &str, night: bool, cands: &mut Vec<Cand>) {
    if role == "coop" && !night {
        cands.retain(|c| c.det.cls != yolo::BEAST);
        return;
    }
    let at = |c: &Cand| (c.t * 10.0).round() as i64;
    // A name that counts by itself makes the nameless box needless. A named animal that does not move
    // is not enough on its own (YOLO calls stumps dogs), so there the word of MegaDetector stays.
    let names = |c: &&Cand| match c.det.cls {
        "bird" => c.det.conf >= BIRD_NAME,
        "person" | yolo::BEAST => false,
        _ => c.counted,
    };
    let named: Vec<(i64, Det)> = cands.iter().filter(names).map(|c| (at(c), c.det.clone())).collect();
    cands.retain(|c| c.det.cls != yolo::BEAST || !named.iter().any(|(t, b)| *t == at(c) && b.iou(&c.det) > yolo::SAME_IOU));
}

/// YOLO's confidence in "bird" that outweighs MegaDetector's "animal".
const BIRD_NAME: f32 = 0.40;

/// Pure: candidates of all frames of one clip -> verdict. `blob` = the largest moving region in the
/// animals' zone (night rule), `night` = the clip is infrared.
pub fn judge(role: &str, night: bool, blob: f32, cands: &[Cand], p: &DParams) -> Judged {
    let pred = predator_role(role);
    let counted: Vec<&Cand> = cands.iter().filter(|c| c.counted).collect();
    let frames_with = |g: usize| counted.iter().filter(|c| group_of(c.det.cls) == g).map(|c| (c.t * 10.0).round() as i64).collect::<HashSet<_>>().len();
    let best_of = |g: usize| counted.iter().filter(|c| group_of(c.det.cls) == g).max_by(|a, b| a.det.conf.partial_cmp(&b.det.conf).unwrap_or(std::cmp::Ordering::Equal)).copied();
    let confirmed = |g: usize| best_of(g).is_some_and(|b| frames_with(g) >= 2 || b.det.conf >= p.strong_conf);
    // Moving, in a plausible place, but not confident enough to count: "weak".
    let weak = |g: usize| {
        cands.iter().filter(|c| !c.counted && group_of(c.det.cls) == g && c.det.conf >= p.min_conf && c.moving.is_some_and(|m| m >= p.move_frac) && c.changed >= p.move_px && c.in_zone && c.outside >= p.min_outside).max_by(|a, b| a.det.conf.partial_cmp(&b.det.conf).unwrap_or(std::cmp::Ordering::Equal))
    };
    let person_seen = cands.iter().any(|c| c.det.cls == "person" && c.det.conf >= p.person_seen_conf);
    let animal_prio = if pred { 1 } else { 3 };
    let mut j = Judged { verdict: "none", best: None, prio: 9, person_seen, flags: Vec::new() };
    if confirmed(0) {
        j.verdict = "person";
        j.best = best_of(0).map(Cand2::from);
        j.prio = 2;
    } else if confirmed(2) {
        let b = best_of(2).unwrap();
        j.best = Some(Cand2::from(b));
        if matches!(b.det.cls, "cat" | "dog") && b.det.conf >= p.pet_conf {
            j.verdict = "animal";
        } else {
            j.verdict = "unsure";
            j.flags.push("species");
        }
        j.prio = animal_prio;
    } else if let Some(b) = best_of(0).or_else(|| weak(0)) {
        j.verdict = "unsure";
        j.flags.push("weak");
        j.best = Some(Cand2::from(b));
        j.prio = 2;
    } else if let Some(b) = best_of(2).or_else(|| weak(2)) {
        j.verdict = "unsure";
        j.flags.push("weak");
        j.best = Some(Cand2::from(b));
        j.prio = animal_prio;
    } else if let Some(b) = still_beast(role, cands, p) {
        j.verdict = "unsure";
        j.flags.push("still");
        j.best = Some(Cand2::from(b));
        j.prio = animal_prio;
    } else if confirmed(1) {
        j.verdict = "bird";
        j.best = best_of(1).map(Cand2::from);
        j.prio = 4;
    } else if night && blob >= p.night_blob && !matches!(role, "nursery" | "room" | "blocked" | "test") {
        j.verdict = "unsure";
        j.flags.push("night_blob");
        j.prio = animal_prio;
    }
    j
}

/// The best animal of MegaDetector that nobody saw move, outdoors.
fn still_beast<'a>(role: &str, cands: &'a [Cand], p: &DParams) -> Option<&'a Cand> {
    let fits = |c: &&Cand| c.det.cls == yolo::BEAST && c.det.conf >= p.still_conf && c.in_zone;
    cands.iter().filter(|_| wild_role(role)).filter(fits).max_by(|a, b| a.det.conf.total_cmp(&b.det.conf))
}

/// A stump or a garden gnome that looks like an animal is there every day, in the very same box.
/// Still animals seen in the same place in at least so many clips on so many days are things.
const THING_CLIPS: usize = 8;
const THING_DAYS: usize = 4;

/// Which of the still boxes `(day, box)` are things. The usual "repeat detection elimination" of
/// camera traps, done on a coarse grid of box centres and sizes.
fn things(boxes: &[(i64, [f32; 4])]) -> Vec<bool> {
    let key = |b: &[f32; 4]| [(b[0] + b[2]) * 25.0, (b[1] + b[3]) * 25.0, (b[2] - b[0]) * 25.0, (b[3] - b[1]) * 25.0].map(|v| v.round() as i32);
    let mut at: HashMap<[i32; 4], (usize, HashSet<i64>)> = HashMap::new();
    for (day, b) in boxes {
        let e = at.entry(key(b)).or_default();
        e.0 += 1;
        e.1.insert(*day);
    }
    let around = |k: [i32; 4]| {
        let (mut n, mut days) = (0usize, HashSet::<i64>::new());
        for i in 0..81 {
            let d = [i % 3 - 1, i / 3 % 3 - 1, i / 9 % 3 - 1, i / 27 - 1];
            if let Some((c, ds)) = at.get(&[k[0] + d[0], k[1] + d[1], k[2] + d[2], k[3] + d[3]]) {
                n += c;
                days.extend(ds);
            }
        }
        n >= THING_CLIPS && days.len() >= THING_DAYS
    };
    let known: HashMap<[i32; 4], bool> = at.keys().map(|k| (*k, around(*k))).collect();
    boxes.iter().map(|(_, b)| known[&key(b)]).collect()
}

/// Takes the things out of the doubtful clips of one epoch; returns how many clips that freed.
pub fn drop_things(conn: &Connection, e: &EpochInfo) -> rusqlite::Result<usize> {
    let (t0, t1) = e.ts_range();
    let rows: Vec<(i64, String, i64, [f32; 4])> = conn
        .prepare("SELECT id,flags,ts/86400,x0,y0,x1,y1 FROM detect WHERE camera_id=?1 AND ts>=?2 AND ts<?3 AND state=1 AND x0 IS NOT NULL AND flags IN ('still','thing')")?
        .query_map(params![e.camera_id, t0, t1], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, [r.get::<_, f64>(3)? as f32, r.get::<_, f64>(4)? as f32, r.get::<_, f64>(5)? as f32, r.get::<_, f64>(6)? as f32])))?
        .collect::<Result<_, _>>()?;
    let boxes: Vec<(i64, [f32; 4])> = rows.iter().map(|r| (r.2, r.3)).collect();
    let mut n = 0;
    for (r, thing) in rows.iter().zip(things(&boxes)) {
        if thing && r.1 == "still" {
            n += conn.execute("UPDATE detect SET verdict='none', flags='thing', prio=9 WHERE id=?1 AND verdict='unsure'", [r.0])?;
        }
    }
    Ok(n)
}

// ---------------------------------------------------------------- analysing one clip

pub struct ClipOut {
    pub frames: usize,
    pub judged: Judged,
    pub rows: Vec<Cand>,
}

impl ClipOut {
    /// Adds a second look at other frames of the same clip; its verdict counts when it found somebody.
    fn absorb(&mut self, more: ClipOut) {
        self.frames += more.frames;
        self.rows.extend(more.rows);
        let person_seen = self.judged.person_seen || more.judged.person_seen;
        if self.judged.verdict == "none" {
            self.judged = more.judged;
        }
        self.judged.person_seen = person_seen;
    }
}

/// Order in which frames are shown to YOLO: the peak first, then outwards.
fn frame_order(n: usize, centre: usize) -> Vec<usize> {
    let mut v: Vec<usize> = (0..n).collect();
    v.sort_by_key(|&i| ((i as i64 - centre as i64).abs(), i));
    v
}

#[allow(clippy::too_many_arguments)]
pub fn analyse_frames(model: &mut yolo::Model, frames: &[Vec<u8>], times: &[f64], centre: usize, measurable: bool, sel: &Selected, night: bool, role: &str, blob: f32, mp: &MParams, p: &DParams) -> Result<ClipOut, String> {
    let pairs = if measurable { change_masks(frames, night, mp) } else { Vec::new() };
    let mut cands: Vec<Cand> = Vec::new();
    let mut shown = 0usize;
    for fi in frame_order(frames.len(), centre) {
        let dets = model.detect(&frames[fi], p.person_seen_conf.min(p.min_conf))?;
        shown += 1;
        for d in dets {
            if d.cls != "person" && d.conf < p.min_conf {
                continue;
            }
            let (moving, changed, in_zone, outside) = if measurable { measure(&d, fi, &pairs, sel, p) } else { (None, 0, true, 1.0) };
            let mut c = Cand { t: times.get(fi).copied().unwrap_or(0.0), det: d, moving, changed, in_zone, outside, counted: false };
            c.counted = measurable && is_counted(&c, p);
            cands.push(c);
        }
        // Nothing worth a second look in the first frames: stop (saves most of the time on quiet clips).
        if shown >= p.min_frames && !cands.iter().any(|c| c.det.conf >= p.min_conf) {
            break;
        }
    }
    settle(role, night, &mut cands);
    let judged = judge(role, night, blob, &cands, p);
    // Keep the table small: counted, confident or person boxes only.
    let mut rows: Vec<Cand> = cands.into_iter().filter(|c| c.counted || c.det.conf >= 0.30 || c.det.cls == "person").collect();
    rows.sort_by(|a, b| b.det.conf.partial_cmp(&a.det.conf).unwrap_or(std::cmp::Ordering::Equal));
    rows.truncate(40);
    Ok(ClipOut { frames: shown, judged, rows })
}

// ---------------------------------------------------------------- tasks and storage

#[derive(Clone, Debug)]
pub struct Task {
    pub path: String,
    pub ts: i64,
    pub size: i64,
    pub dur: f64,
    pub peak: f64,
    pub night: bool,
    pub blob: f32,
    /// 0 = around the motion peak, 1 = spread over a quiet clip (empty-room sample).
    pub mode: u8,
}

/// Clips of the epoch whose motion result is current and that have no current detector result:
/// gated ones (mode 0), every quiet one outdoors, and, for the nursery, one quiet clip per
/// `sample_step` seconds (mode 1).
pub fn pending(conn: &Connection, e: &EpochInfo, motion_hash: &str, hash: &str, samples: bool, p: &DParams) -> rusqlite::Result<Vec<Task>> {
    let (t0, t1) = e.ts_range();
    let mut st = conn.prepare(
        "SELECT m.path,m.ts,m.size,m.dur,m.peak,m.phase,m.m_out_max,m.blob_max,m.zblob_max FROM motion m
         JOIN files f ON f.camera_id=m.camera_id AND f.path=m.path AND f.missing=0
         WHERE m.camera_id=?1 AND m.ts>=?2 AND m.ts<?3 AND m.hash=?4 AND m.state=1
           AND NOT EXISTS (SELECT 1 FROM detect d WHERE d.camera_id=m.camera_id AND d.path=m.path AND d.hash=?5)
         ORDER BY m.ts",
    )?;
    let rows = st.query_map(params![e.camera_id, t0, t1, motion_hash, hash], |r| {
        let blob: f64 = r.get(7)?;
        let zblob: Option<f64> = r.get(8)?;
        Ok((
            Task {
                path: r.get(0)?,
                ts: r.get(1)?,
                size: r.get(2)?,
                dur: r.get::<_, Option<f64>>(3)?.unwrap_or(60.0),
                peak: r.get::<_, Option<f64>>(4)?.unwrap_or(0.0),
                night: r.get::<_, Option<i64>>(5)?.unwrap_or(0) == 1,
                blob: zblob.unwrap_or(blob) as f32,
                mode: 0,
            },
            r.get::<_, Option<f64>>(6)?.unwrap_or(0.0) as f32,
        ))
    })?;
    let all: Vec<(Task, f32)> = rows.collect::<Result<_, _>>()?;
    let covered: HashSet<i64> = if samples {
        let mut q = conn.prepare("SELECT DISTINCT ts/?4 FROM detect WHERE camera_id=?1 AND ts>=?2 AND ts<?3 AND hash=?5 AND state=1")?;
        let v = q.query_map(params![e.camera_id, t0, t1, p.sample_step, hash], |r| r.get::<_, i64>(0))?.collect::<Result<_, _>>()?;
        v
    } else {
        HashSet::new()
    };
    let mut out = Vec::new();
    let mut taken: HashSet<i64> = HashSet::new();
    for (mut t, m) in all {
        if m >= p.gate {
            out.push(t);
        } else if looks_at_quiet(&e.role, t.night) {
            t.mode = 1;
            out.push(t);
        } else if samples && e.role == "nursery" {
            let b = t.ts / p.sample_step;
            if !covered.contains(&b) && taken.insert(b) {
                t.mode = 1;
                out.push(t);
            }
        }
    }
    Ok(out)
}

/// `k` consecutive tasks (by time) with the largest total size: a trial run that can form a block.
fn densest(mut v: Vec<Task>, k: usize) -> Vec<Task> {
    let n = v.len();
    if k == 0 || n <= k {
        return v;
    }
    v.sort_by_key(|t| t.ts);
    let mut sum: i64 = v[..k].iter().map(|t| t.size).sum();
    let (mut best, mut at) = (sum, 0usize);
    for i in k..n {
        sum += v[i].size - v[i - k].size;
        if sum > best {
            best = sum;
            at = i - k + 1;
        }
    }
    v[at..at + k].to_vec()
}

#[allow(clippy::too_many_arguments)]
fn save(conn: &Connection, e: &EpochInfo, t: &Task, hash: &str, model: &str, state: i64, ms: i64, out: Option<&ClipOut>, err: &str, dp: &DParams) -> rusqlite::Result<()> {
    conn.execute_batch("BEGIN IMMEDIATE")?;
    let r = (|| {
        conn.execute("DELETE FROM detections WHERE detect_id IN (SELECT id FROM detect WHERE camera_id=?1 AND path=?2)", params![e.camera_id, t.path])?;
        conn.execute("DELETE FROM detect WHERE camera_id=?1 AND path=?2", params![e.camera_id, t.path])?;
        let (frames, j) = match out {
            Some(o) => (Some(o.frames as i64), Some(&o.judged)),
            None => (None, None),
        };
        let best = j.and_then(|j| j.best.as_ref());
        conn.execute(
            "INSERT INTO detect(camera_id,path,ts,epoch_id,hash,model,mode,state,frames,ms,verdict,cls,conf,t,x0,y0,x1,y1,prio,person_seen,flags,err,at)
             VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,?20,?21,?22,?23)",
            params![
                e.camera_id, t.path, t.ts, e.id, hash, model, t.mode as i64, state, frames, ms,
                j.map(|j| j.verdict).unwrap_or("none"), best.map(|b| b.cls), best.map(|b| b.conf as f64), best.map(|b| b.t),
                best.map(|b| b.b[0] as f64), best.map(|b| b.b[1] as f64), best.map(|b| b.b[2] as f64), best.map(|b| b.b[3] as f64),
                j.map(|j| j.prio).unwrap_or(9), j.map(|j| j.person_seen as i64).unwrap_or(0), j.map(|j| j.flags.join(",")).unwrap_or_default(),
                if err.is_empty() { None } else { Some(err.to_string()) }, db::now()
            ],
        )?;
        let id = conn.last_insert_rowid();
        if let Some(o) = out {
            let mut st = conn.prepare_cached("INSERT INTO detections(detect_id,t,cls,conf,x0,y0,x1,y1,moving,in_zone,counted,geo) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12)")?;
            for c in &o.rows {
                let geo = t.mode == 0 && geo_ok(c, dp);
                st.execute(params![id, c.t, c.det.cls, c.det.conf as f64, c.det.x0 as f64, c.det.y0 as f64, c.det.x1 as f64, c.det.y1 as f64, c.moving.map(|m| m as f64), c.in_zone as i64, c.counted as i64, geo as i64])?;
            }
        }
        // A user's verdict (always) or an AI answer about this very result (doubtful clips) is laid over again.
        crate::ai::apply_effective(conn, e.camera_id, &t.path)?;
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

// ---------------------------------------------------------------- new verdicts without video (stage M5)

/// Clips of the epoch whose detector result is stale (another model, masks, zones or thresholds):
/// the re-run after a change of the method looks only at them.
pub fn stale_tasks(conn: &Connection, e: &EpochInfo, motion_hash: &str, hash: &str) -> rusqlite::Result<Vec<Task>> {
    let (t0, t1) = e.ts_range();
    let mut st = conn.prepare(
        "SELECT m.path,m.ts,m.size,m.dur,m.peak,m.phase,m.blob_max,m.zblob_max,d.mode FROM detect d
         JOIN motion m ON m.camera_id=d.camera_id AND m.path=d.path AND m.hash=?4 AND m.state=1
         JOIN files f ON f.camera_id=d.camera_id AND f.path=d.path AND f.missing=0
         WHERE d.camera_id=?1 AND d.ts>=?2 AND d.ts<?3 AND d.hash<>?5 ORDER BY d.ts",
    )?;
    let v = st
        .query_map(params![e.camera_id, t0, t1, motion_hash, hash], |r| {
            let blob: f64 = r.get(6)?;
            let zblob: Option<f64> = r.get(7)?;
            Ok(Task {
                path: r.get(0)?,
                ts: r.get(1)?,
                size: r.get(2)?,
                dur: r.get::<_, Option<f64>>(3)?.unwrap_or(60.0),
                peak: r.get::<_, Option<f64>>(4)?.unwrap_or(0.0),
                night: r.get::<_, Option<i64>>(5)?.unwrap_or(0) == 1,
                blob: zblob.unwrap_or(blob) as f32,
                mode: r.get::<_, i64>(8)? as u8,
            })
        })?
        .collect::<Result<_, _>>();
    v
}

/// One stored box of a detect row.
#[derive(Clone, Debug)]
pub struct StoredBox {
    pub rowid: i64,
    pub t: f64,
    pub cls: String,
    pub conf: f32,
    pub b: [f32; 4],
    pub moving: Option<f32>,
    pub in_zone: bool,
    pub counted: bool,
    pub geo: Option<bool>,
}

/// Everything but the confidence passed for this box? Stored since M5; for older rows it is
/// inferred from what the old thresholds said (exact for counted and for confident uncounted boxes).
pub fn stored_geo(b: &StoredBox, old: &DParams) -> bool {
    if let Some(g) = b.geo {
        return g;
    }
    if b.counted {
        return true;
    }
    if b.conf >= group_conf(&b.cls, old) {
        return false; // confident enough, yet not counted: it failed on movement, zone or mask
    }
    b.moving.is_some_and(|m| m >= old.move_frac) && b.in_zone
}

fn static_cls(c: &str) -> Option<&'static str> {
    yolo::CLASSES.iter().find(|x| x.1 == c).map(|x| x.1)
}

/// Candidates for `judge` rebuilt from stored boxes under new thresholds.
pub fn cands_from_stored(boxes: &[StoredBox], old: &DParams, new: &DParams) -> Vec<Cand> {
    boxes
        .iter()
        .filter_map(|b| {
            let cls = static_cls(&b.cls)?;
            let geo = stored_geo(b, old);
            let det = Det { cls, conf: b.conf, x0: b.b[0], y0: b.b[1], x1: b.b[2], y1: b.b[3] };
            let mut c = Cand { t: b.t, det, moving: if geo { Some(1.0) } else { None }, changed: if geo { usize::MAX / 2 } else { 0 }, in_zone: geo, outside: if geo { 1.0 } else { 0.0 }, counted: false };
            c.counted = geo && c.det.conf >= group_conf(cls, new);
            Some(c)
        })
        .collect()
}

/// A detect row whose result can be converted to the epoch's current thresholds.
struct Convertible {
    id: i64,
    path: String,
    hash: String,
    mode: i64,
    state: i64,
    person_seen: bool,
    night: bool,
    blob: f32,
    old: DParams,
    /// The detector's own verdict stored with the row (before any AI answer).
    base: String,
}

impl Convertible {
    /// The stored boxes reproduce the stored verdict under the thresholds it was computed with.
    /// Rows from before M5 keep no "all but confidence" mark per box and it is inferred; where the
    /// inference does not give the same verdict back, the row is not converted (the video decides).
    fn reproduces(&self, role: &str, boxes: &[StoredBox]) -> bool {
        judge(role, self.night, self.blob, &cands_from_stored(boxes, &self.old, &self.old), &self.old).verdict == self.base
    }
}

/// Detect rows of the epoch computed with the same model and the current motion hash, but with
/// another set of judging thresholds this epoch ever had (`method::known`).
fn convertible(conn: &Connection, e: &EpochInfo, model_id: &str, motion_hash: &str, also_current: bool) -> rusqlite::Result<Vec<Convertible>> {
    let current = hash_for(model_id, &e.method.dp(), motion_hash);
    let mut by_hash: HashMap<String, DParams> = HashMap::new();
    for m in crate::method::known(conn, e.id)? {
        let dp = m.dp();
        by_hash.insert(hash_for(model_id, &dp, motion_hash), dp);
    }
    if !also_current {
        by_hash.remove(&current);
    }
    let (t0, t1) = e.ts_range();
    let mut st = conn.prepare(
        "SELECT d.id, d.path, d.hash, d.mode, d.state, d.person_seen, m.phase, m.blob_max, m.zblob_max, coalesce(json_extract(d.yolo,'$.verdict'), d.verdict) FROM detect d
         LEFT JOIN motion m ON m.camera_id=d.camera_id AND m.path=d.path
         WHERE d.camera_id=?1 AND d.ts>=?2 AND d.ts<?3 AND d.model=?4",
    )?;
    let rows = st.query_map(params![e.camera_id, t0, t1, model_id], |r| {
        let blob: Option<f64> = r.get(7)?;
        let zblob: Option<f64> = r.get(8)?;
        Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?, r.get::<_, i64>(3)?, r.get::<_, i64>(4)?, r.get::<_, i64>(5)? == 1, r.get::<_, Option<i64>>(6)?.unwrap_or(0) == 1, zblob.or(blob).unwrap_or(0.0) as f32, r.get::<_, Option<String>>(9)?.unwrap_or_default()))
    })?;
    let mut out = Vec::new();
    for r in rows {
        let (id, path, hash, mode, state, person_seen, night, blob, base) = r?;
        if let Some(old) = by_hash.get(&hash) {
            out.push(Convertible { id, path, hash, mode, state, person_seen, night, blob, old: old.clone(), base });
        }
    }
    Ok(out)
}

pub(crate) fn stored_boxes(conn: &Connection, detect_id: i64) -> rusqlite::Result<Vec<StoredBox>> {
    let mut st = conn.prepare_cached("SELECT rowid, t, cls, conf, x0, y0, x1, y1, moving, in_zone, counted, geo FROM detections WHERE detect_id=?1")?;
    let v = st
        .query_map([detect_id], |r| {
            Ok(StoredBox {
                rowid: r.get(0)?,
                t: r.get(1)?,
                cls: r.get(2)?,
                conf: r.get::<_, f64>(3)? as f32,
                b: [r.get::<_, f64>(4)? as f32, r.get::<_, f64>(5)? as f32, r.get::<_, f64>(6)? as f32, r.get::<_, f64>(7)? as f32],
                moving: r.get::<_, Option<f64>>(8)?.map(|m| m as f32),
                in_zone: r.get::<_, i64>(9)? == 1,
                counted: r.get::<_, i64>(10)? == 1,
                geo: r.get::<_, Option<i64>>(11)?.map(|g| g == 1),
            })
        })?
        .collect::<Result<_, _>>();
    v
}

/// What the detector would say about every convertible clip of the epoch under `dp`:
/// path -> (verdict, person_seen, hash of the stored result: AI answers refer to it). Reads the database only.
pub fn simulate_verdicts(conn: &Connection, e: &EpochInfo, model_id: &str, motion_hash: &str, dp: &DParams) -> rusqlite::Result<HashMap<String, (String, bool, String)>> {
    let mut out = HashMap::new();
    for c in convertible(conn, e, model_id, motion_hash, true)? {
        if c.state != 1 {
            continue;
        }
        if c.mode != 0 {
            out.insert(c.path, ("none".to_string(), c.person_seen, c.hash));
            continue;
        }
        let boxes = stored_boxes(conn, c.id)?;
        if !c.reproduces(&e.role, &boxes) {
            out.insert(c.path, (c.base, c.person_seen, c.hash)); // the forecast keeps what is stored
            continue;
        }
        let j = judge(&e.role, c.night, c.blob, &cands_from_stored(&boxes, &c.old, dp), dp);
        out.insert(c.path, (j.verdict.to_string(), j.person_seen, c.hash));
    }
    Ok(out)
}

#[derive(Default, Debug)]
pub struct Rejudged {
    /// New verdicts from stored boxes.
    pub rejudged: usize,
    /// Only the hash moved (no boxes to judge: unreadable clip, empty-room sample).
    pub rehashed: usize,
    /// Verdicts that changed.
    pub changed: usize,
    /// Rows whose stored boxes do not reproduce their verdict: left for the detector (video).
    pub kept: usize,
}

/// Brings the epoch's detector results to its current thresholds without video, wherever the
/// model and the motion are the same and only the judging thresholds differ. AI answers about
/// the old result move to the new one (the frames are the same); the user's verdicts stay.
pub fn rejudge_epoch(conn: &Connection, e: &EpochInfo, model_id: &str) -> rusqlite::Result<Rejudged> {
    let mut r = Rejudged::default();
    if model_id.is_empty() || !wants_detect(&e.role) {
        return Ok(r);
    }
    let motion_hash = analysis::current_hash(conn, &e.method.mp(), e)?;
    let dp = e.method.dp();
    let new_hash = hash_for(model_id, &dp, &motion_hash);
    let rows = convertible(conn, e, model_id, &motion_hash, false)?;
    if rows.is_empty() {
        return Ok(r);
    }
    conn.execute_batch("BEGIN IMMEDIATE")?;
    let res = (|| -> rusqlite::Result<()> {
        for c in &rows {
            if c.state != 1 || c.mode != 0 {
                // No boxes to judge (unreadable clip, empty-room sample): only the hash moves.
                conn.execute("UPDATE ai_verdicts SET dhash=?3 WHERE camera_id=?1 AND path=?2 AND dhash=?4", params![e.camera_id, c.path, new_hash, c.hash])?;
                conn.execute("UPDATE detect SET hash=?2 WHERE id=?1", params![c.id, new_hash])?;
                r.rehashed += 1;
                continue;
            }
            let boxes = stored_boxes(conn, c.id)?;
            if !c.reproduces(&e.role, &boxes) {
                r.kept += 1;
                continue;
            }
            // AI answers move with the result (same frames); done here, after the check.
            conn.execute("UPDATE ai_verdicts SET dhash=?3 WHERE camera_id=?1 AND path=?2 AND dhash=?4", params![e.camera_id, c.path, new_hash, c.hash])?;
            let cands = cands_from_stored(&boxes, &c.old, &dp);
            let j = judge(&e.role, c.night, c.blob, &cands, &dp);
            let before: String = conn.query_row("SELECT coalesce(json_extract(yolo,'$.verdict'), verdict) FROM detect WHERE id=?1", [c.id], |x| x.get(0))?;
            let best = j.best.as_ref();
            conn.execute(
                "UPDATE detect SET hash=?2, verdict=?3, cls=?4, conf=?5, t=?6, x0=?7, y0=?8, x1=?9, y1=?10, prio=?11, flags=?12, src='yolo', yolo=NULL, ai_note=NULL WHERE id=?1",
                params![
                    c.id, new_hash, j.verdict, best.map(|b| b.cls), best.map(|b| b.conf as f64), best.map(|b| b.t),
                    best.map(|b| b.b[0] as f64), best.map(|b| b.b[1] as f64), best.map(|b| b.b[2] as f64), best.map(|b| b.b[3] as f64),
                    j.prio, j.flags.join(",")
                ],
            )?;
            // Keep the counted marks of the boxes in step (the block screen draws them).
            let mut up = conn.prepare_cached("UPDATE detections SET counted=?2, geo=coalesce(geo, ?3) WHERE rowid=?1")?;
            for b in &boxes {
                let geo = stored_geo(b, &c.old);
                let counted = static_cls(&b.cls).is_some_and(|cls| geo && b.conf >= group_conf(cls, &dp));
                up.execute(params![b.rowid, counted as i64, geo as i64])?;
            }
            crate::ai::apply_effective(conn, e.camera_id, &c.path)?;
            r.rejudged += 1;
            r.changed += (before != j.verdict) as usize;
        }
        Ok(())
    })();
    match res {
        Ok(()) => conn.execute_batch("COMMIT")?,
        Err(x) => {
            let _ = conn.execute_batch("ROLLBACK");
            return Err(x);
        }
    }
    Ok(r)
}

// ---------------------------------------------------------------- the stage

pub struct DetOpts {
    /// Trial run: at most this many consecutive clips per epoch (the densest stretch).
    pub limit: Option<usize>,
    /// Also look at quiet nursery clips (one per ten minutes) to confirm an empty room.
    pub samples: bool,
    /// Re-run after a change of the method (stage M5): only clips that already had a result,
    /// computed under other masks / zones / thresholds. Clips never looked at are not added.
    pub only_stale: bool,
    /// Monthly mode: only clips from these days on (camera id -> first day).
    pub since: Option<HashMap<i64, i64>>,
}

pub fn model_path(cfg: &Config) -> PathBuf {
    PathBuf::from(&cfg.detect.model)
}

/// MegaDetector beside YOLO, when its file is there.
pub fn second_path(cfg: &Config) -> Option<PathBuf> {
    Some(PathBuf::from(&cfg.detect.second)).filter(|p| !cfg.detect.second.is_empty() && p.is_file())
}

/// Opens the detector as configured: one session of each model.
pub fn open_model(cfg: &Config, threads: usize) -> Result<yolo::Model, String> {
    yolo::Model::load(&model_path(cfg), second_path(cfg).as_deref(), threads)
}

/// (id, error): the id of the configured model files, or what is wrong with them.
pub fn model_status(cfg: &Config) -> Result<String, String> {
    let path = model_path(cfg);
    if !path.exists() {
        return Err(format!("Нет файла модели «{}». Команда: python tools/get_models.py (см. README)", path.display()));
    }
    let id = yolo::model_id(&path)?;
    Ok(match second_path(cfg) {
        Some(p) => format!("{id}+{}", yolo::model_id(&p)?),
        None => id,
    })
}

pub fn start_detect(job: Arc<StageJob>, cfg: Config, db_path: PathBuf, epoch_ids: Option<Vec<i64>>, opts: DetOpts) -> Result<(), String> {
    analysis::check_ready(&cfg)?;
    let model_id = model_status(&cfg)?;
    let conn = db::open(&db_path).map_err(|e| e.to_string())?;
    let mut epochs: Vec<EpochInfo> = Vec::new();
    let mut skipped = Vec::new();
    let mut all = analysis::role_epochs(&conn, epoch_ids.as_deref()).map_err(|e| e.to_string())?;
    if let Some(since) = &opts.since {
        all = analysis::narrow_since(all, since);
    }
    for e in all.into_iter().filter(|e| wants_detect(&e.role)) {
        let ctx = EpochCtx::load(&conn, &e.method.mp(), &e).map_err(|x| x.to_string())?;
        let have: i64 = conn.query_row("SELECT count(*) FROM motion WHERE epoch_id=?1 AND hash=?2 AND state=1", params![e.id, ctx.hash], |r| r.get(0)).map_err(|x| x.to_string())?;
        if have > 0 {
            epochs.push(e);
        } else {
            skipped.push(format!("{}: нет движения — сначала этап «Движение»", e.label()));
        }
    }
    if epochs.is_empty() {
        return Err(if skipped.is_empty() { "Нет эпох с ролью, которым нужен детектор (кроме «Полка» и «Тест»)".into() } else { skipped.join("; ") });
    }
    // The hottest epochs (most bytes in dense hours) go first, like motion.
    let mut heat: HashMap<i64, i64> = HashMap::new();
    for e in &epochs {
        let b: i64 = conn
            .query_row("SELECT coalesce(sum(bytes),0) FROM rollup WHERE camera_id=?1 AND day BETWEEN ?2 AND ?3 AND clips>=?4", params![e.camera_id, e.start, e.end, DENSE_CLIPS], |r| r.get(0))
            .map_err(|x| x.to_string())?;
        heat.insert(e.id, b);
    }
    epochs.sort_by_key(|e| std::cmp::Reverse(heat.get(&e.id).copied().unwrap_or(0)));
    db::kv_set(&conn, "detect_model_id", &model_id).map_err(|e| e.to_string())?;
    let units: Vec<Unit> = epochs.iter().map(|e| Unit { name: e.label(), id: e.id, state: "queued".into(), ..Default::default() }).collect();
    job.begin("detect", cfg.resources.workers.clamp(1, 8), 0, units)?;
    job.state.lock().unwrap().notes = skipped;
    std::thread::spawn(move || {
        if cfg.resources.prevent_sleep {
            sys::keep_awake(true);
        }
        let r = run_detect(&job, &cfg, &db_path, &model_id, epochs, &opts);
        sys::keep_awake(false);
        job.end(r);
    });
    Ok(())
}

pub(crate) fn run_detect(job: &Arc<StageJob>, cfg: &Config, db_path: &Path, model_id: &str, epochs: Vec<EpochInfo>, opts: &DetOpts) -> Result<(), String> {
    let conn = db::open(db_path).map_err(|e| e.to_string())?;
    let e2s = |x: rusqlite::Error| x.to_string();
    conn.execute("INSERT INTO runs(kind,started,state) VALUES('detect',?1,'running')", [db::now()]).map_err(e2s)?;
    let run_id = conn.last_insert_rowid();
    let root = PathBuf::from(&cfg.archive.root);
    let mp = MParams::default();

    // Totals are known before the first clip: forecast, progress and ETA need them.
    let mut ctxs = Vec::new();
    let mut hashes = Vec::new();
    let mut lists: Vec<Vec<Task>> = Vec::new();
    let mut total = 0u64;
    for (ui, e) in epochs.iter().enumerate() {
        let dp = e.method.dp();
        let ctx = Arc::new(EpochCtx::load(&conn, &e.method.mp(), e).map_err(e2s)?);
        let hash = hash_for(model_id, &dp, &ctx.hash);
        // Results that differ only in the judging thresholds get new verdicts from the stored boxes: no video.
        let rj = rejudge_epoch(&conn, e, model_id).map_err(e2s)?;
        if rj.rejudged + rj.rehashed > 0 {
            job.unit(ui, |u| u.message = format!("пересчитано по сохранённым рамкам: {} (без видео)", rj.rejudged + rj.rehashed));
        }
        let mut list = if opts.only_stale { stale_tasks(&conn, e, &ctx.hash, &hash).map_err(e2s)? } else { pending(&conn, e, &ctx.hash, &hash, opts.samples, &dp).map_err(e2s)? };
        if let Some(k) = opts.limit {
            list = densest(list, k);
        }
        total += list.len() as u64;
        let n = list.len() as u64;
        job.unit(ui, |u| {
            u.total = n;
            if n == 0 {
                u.state = "done".into();
                u.message = "всё уже проверено".into();
            }
        });
        ctxs.push(ctx);
        hashes.push(hash);
        lists.push(list);
    }
    job.add_todo(total);

    let ffmpeg = cfg.tools.ffmpeg.clone();
    let workers = job.snapshot().workers.max(1);
    for (ui, e) in epochs.iter().enumerate() {
        if job.cancelled() {
            break;
        }
        let list = &lists[ui];
        if list.is_empty() {
            drop_things(&conn, e).map_err(e2s)?;
            continue;
        }
        let (ctx, hash) = (ctxs[ui].clone(), &hashes[ui]);
        let dp = e.method.dp();
        job.unit(ui, |u| u.state = "working".into());
        let next = AtomicUsize::new(0);
        let fatal: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);
        std::thread::scope(|s| {
            for _ in 0..workers {
                s.spawn(|| {
                    let Ok(conn) = db::open(db_path) else { return };
                    // One session per worker, one ONNX thread each: the worker count is the thread count.
                    let mut model = match open_model(cfg, 1) {
                        Ok(m) => m,
                        Err(msg) => {
                            *fatal.lock().unwrap() = Some(msg);
                            job.stop();
                            return;
                        }
                    };
                    loop {
                        let i = next.fetch_add(1, Ordering::SeqCst);
                        if i >= list.len() || job.cancelled() {
                            return;
                        }
                        let t = &list[i];
                        let clip = root.join(&e.camera).join(&t.path);
                        let t0 = Instant::now();
                        let cut = if t.mode == 1 { Cut::spread(t.dur) } else { Cut::around_peak(t.peak, t.dur, &dp) };
                        let frames = match grab_with_share_wait(job, &root, &ffmpeg, &clip, cut, 3) {
                            Err(AnErr::Cancelled) => return,
                            Err(AnErr::Failed(msg)) => {
                                if !clip.exists() {
                                    job.tick(ui, false, Some(format!("{}: файла нет на шаре", t.path)));
                                    continue;
                                }
                                let r = save(&conn, e, t, hash, model_id, 2, t0.elapsed().as_millis() as i64, None, &msg, &dp);
                                job.tick(ui, false, Some(format!("{}: {msg}", t.path)));
                                if let Err(x) = r {
                                    job.unit(ui, |u| u.message = format!("база данных: {x}"));
                                }
                                continue;
                            }
                            Ok(f) => f,
                        };
                        if frames.is_empty() {
                            let _ = save(&conn, e, t, hash, model_id, 3, t0.elapsed().as_millis() as i64, None, "нет кадров", &dp);
                            job.tick(ui, false, Some(format!("{}: нет кадров", t.path)));
                            continue;
                        }
                        let times = cut.times();
                        let day = t.ts.div_euclid(86400);
                        let sel = ctx.choose(day, t.night as u8);
                        let centre = if t.mode == 1 { frames.len() / 2 } else { (((t.peak - times[0]).round() as i64).max(0) as usize).min(frames.len() - 1) };
                        let mut seen = analyse_frames(&mut model, &frames, &times, centre, t.mode == 0, &sel, t.night, &e.role, t.blob, &mp, &dp);
                        // Nobody at the motion peak: a moth may have made it while a raccoon walked by at the
                        // start. Outdoors three more frames, spread over the clip, are looked at.
                        if t.mode == 0 && looks_at_quiet(&e.role, t.night) && seen.as_ref().is_ok_and(|s| s.judged.verdict == "none") {
                            let wide = Cut::spread(t.dur);
                            match grab_frames(&ffmpeg, &clip, wide, &|| job.cancelled()) {
                                Err(AnErr::Cancelled) => return,
                                Err(AnErr::Failed(_)) => {} // the first look stands
                                Ok(f) if f.is_empty() => {}
                                Ok(f) => match analyse_frames(&mut model, &f, &wide.times(), 0, false, &sel, t.night, &e.role, 0.0, &mp, &dp) {
                                    Ok(more) => {
                                        if let Ok(s) = &mut seen {
                                            s.absorb(more);
                                        }
                                    }
                                    Err(x) => seen = Err(x),
                                },
                            }
                        }
                        match seen {
                            Ok(out) => {
                                let r = save(&conn, e, t, hash, model_id, 1, t0.elapsed().as_millis() as i64, Some(&out), "", &dp);
                                job.timed(t0.elapsed().as_micros() as u64);
                                job.tick(ui, r.is_ok(), r.err().map(|x| format!("база данных: {x}")));
                            }
                            Err(msg) => {
                                *fatal.lock().unwrap() = Some(msg);
                                job.stop();
                                return;
                            }
                        }
                    }
                });
            }
        });
        let err = fatal.lock().unwrap().take();
        if let Some(msg) = err {
            job.unit(ui, |u| {
                u.state = "error".into();
                u.message = msg.clone();
            });
            let _ = conn.execute("UPDATE runs SET finished=?1, state='error', note=?2 WHERE id=?3", params![db::now(), msg, run_id]);
            return Err(msg);
        }
        drop_things(&conn, e).map_err(e2s)?;
        let stopped = job.cancelled();
        job.unit(ui, |u| u.state = if stopped { "stopped".into() } else { "done".into() });
    }
    let snap = job.snapshot();
    if snap.unit_secs > 0.0 && snap.done >= 20 {
        let _ = db::kv_set(&conn, "detect_clip_secs", &format!("{:.3}", snap.unit_secs));
    }
    let stopped = job.cancelled();
    conn.execute("UPDATE runs SET finished=?1, state=?2 WHERE id=?3", params![db::now(), if stopped { "stopped" } else { "done" }, run_id]).map_err(e2s)?;
    Ok(())
}

/// Grabs frames; when ffmpeg fails and the share is gone, waits for it and retries the same clip.
fn grab_with_share_wait(job: &StageJob, root: &Path, ffmpeg: &str, clip: &Path, cut: Cut, attempts: u32) -> Result<Vec<Vec<u8>>, AnErr> {
    let mut failures = 0;
    loop {
        match grab_frames(ffmpeg, clip, cut, &|| job.cancelled()) {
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
                if failures >= attempts || !clip.exists() {
                    return Err(AnErr::Failed(msg));
                }
                std::thread::sleep(Duration::from_secs(2));
            }
        }
    }
}

// ---------------------------------------------------------------- numbers for the screens

/// Adds the detector's numbers to the "Этапы" overview: model, per-epoch progress, forecast.
pub fn annotate(conn: &Connection, cfg: &Config, d: &mut Value) -> rusqlite::Result<()> {
    let dp0 = DParams::default();
    let status = model_status(cfg);
    if let Ok(id) = &status {
        let _ = db::kv_set(conn, "detect_model_id", id);
    }
    let model_id = status.clone().unwrap_or_default();
    let secs = db::kv_get(conn, "detect_clip_secs").and_then(|s| s.parse::<f64>().ok()).filter(|v| *v > 0.0).unwrap_or(DEFAULT_CLIP_SECS);
    let infos: HashMap<i64, EpochInfo> = analysis::role_epochs(conn, None)?.into_iter().map(|e| (e.id, e)).collect();
    if let Some(list) = d.get_mut("epochs").and_then(Value::as_array_mut) {
        for item in list.iter_mut() {
            let Some(e) = item.get("id").and_then(Value::as_i64).and_then(|id| infos.get(&id)) else { continue };
            if !wants_detect(&e.role) {
                item["detect"] = json!({ "needed": false });
                continue;
            }
            let dp = e.method.dp();
            let ctx = EpochCtx::load(conn, &e.method.mp(), e)?;
            let hash = hash_for(&model_id, &dp, &ctx.hash);
            let (t0, t1) = e.ts_range();
            let one = |sql: &str, extra: &[&dyn rusqlite::ToSql]| -> rusqlite::Result<i64> {
                let mut all: Vec<&dyn rusqlite::ToSql> = vec![&e.camera_id, &t0, &t1, &ctx.hash, &hash, &dp.gate];
                all.extend_from_slice(extra);
                conn.query_row(sql, all.as_slice(), |r| r.get(0))
            };
            let gated = one("SELECT count(*) FROM motion m WHERE m.camera_id=?1 AND m.ts>=?2 AND m.ts<?3 AND m.hash=?4 AND m.state=1 AND m.m_out_max>=?6", &[])?;
            let gated_done = one(
                "SELECT count(*) FROM motion m JOIN detect d ON d.camera_id=m.camera_id AND d.path=m.path AND d.hash=?5
                 WHERE m.camera_id=?1 AND m.ts>=?2 AND m.ts<?3 AND m.hash=?4 AND m.state=1 AND m.m_out_max>=?6",
                &[],
            )?;
            let bad = one("SELECT count(*) FROM detect d WHERE d.camera_id=?1 AND d.ts>=?2 AND d.ts<?3 AND d.hash=?5 AND d.state<>1 AND ?4<>'' AND ?6>=0", &[])?;
            let stale = one("SELECT count(*) FROM detect d WHERE d.camera_id=?1 AND d.ts>=?2 AND d.ts<?3 AND d.hash<>?5 AND ?4<>'' AND ?6>=0", &[])?;
            let (samples_total, samples_done) = if e.role == "nursery" {
                let total = one("SELECT count(DISTINCT m.ts/600) FROM motion m WHERE m.camera_id=?1 AND m.ts>=?2 AND m.ts<?3 AND m.hash=?4 AND m.state=1 AND m.m_out_max<?6", &[])?;
                let missing = one(
                    "SELECT count(DISTINCT m.ts/600) FROM motion m WHERE m.camera_id=?1 AND m.ts>=?2 AND m.ts<?3 AND m.hash=?4 AND m.state=1 AND m.m_out_max<?6
                     AND NOT EXISTS (SELECT 1 FROM detect d WHERE d.camera_id=m.camera_id AND d.ts>=(m.ts/600)*600 AND d.ts<(m.ts/600)*600+600 AND d.hash=?5 AND d.state=1)",
                    &[],
                )?;
                (total, total - missing)
            } else {
                (0, 0)
            };
            let verdicts: HashMap<String, i64> = {
                let mut st = conn.prepare("SELECT verdict, count(*) FROM detect WHERE camera_id=?1 AND ts>=?2 AND ts<?3 AND hash=?4 AND state=1 GROUP BY verdict")?;
                let v = st.query_map(params![e.camera_id, t0, t1, hash], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))?.collect::<Result<_, _>>()?;
                v
            };
            item["detect"] = json!({
                "needed": true, "gated": gated, "done": gated_done, "pending": (gated - gated_done).max(0), "bad": bad, "stale": stale,
                "samples_total": samples_total, "samples_pending": (samples_total - samples_done).max(0),
                "verdicts": verdicts,
            });
        }
    }
    d["detect"] = json!({
        "method": METHOD,
        "model": match &status { Ok(id) => json!({ "ok": true, "id": id, "path": cfg.detect.model }), Err(e) => json!({ "ok": false, "error": e, "path": cfg.detect.model }) },
        "secs": secs,
        "gate": dp0.gate,
        "sample_step": dp0.sample_step,
    });
    Ok(())
}

// ---------------------------------------------------------------- CLI

pub fn run_blocking(cfg: &Config, db_path: &Path, limit: Option<usize>) -> Result<(), String> {
    let job = Arc::new(StageJob::default());
    start_detect(job.clone(), cfg.clone(), db_path.to_path_buf(), None, DetOpts { limit, samples: true, only_stale: false, since: None })?;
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
    use crate::motion::{Zones, MH, MW};

    #[test]
    fn a_lower_person_threshold_turns_a_weak_person_into_a_person_without_video() {
        let conn = crate::db::open(std::path::Path::new(":memory:")).unwrap();
        conn.execute_batch("INSERT INTO cameras(id,name) VALUES (1,'camA'); INSERT INTO epochs(id,camera_id,start_day,role,created,updated) VALUES (5,1,0,'garden',1,1);").unwrap();
        let mut e = EpochInfo { id: 5, camera_id: 1, camera: "camA".into(), name: String::new(), role: "garden".into(), zones: "[]".into(), start: 0, end: 10, method: Default::default(), mver: 0, pend: 10, from_day: 0 };
        let mh = analysis::current_hash(&conn, &e.method.mp(), &e).unwrap();
        let old = hash_for("m1", &DParams::default(), &mh);
        conn.execute(
            "INSERT INTO detect(id,camera_id,path,ts,epoch_id,hash,model,mode,state,verdict,flags,prio,at) VALUES (1,1,'a.mp4',100,5,?1,'m1',0,1,'unsure','weak',2,1)",
            [&old],
        )
        .unwrap();
        // The same weak person in two frames: below 0.35, above 0.25; moves, in place (stored since M5).
        conn.execute_batch(
            "INSERT INTO detections(detect_id,t,cls,conf,x0,y0,x1,y1,moving,in_zone,counted,geo) VALUES
               (1,1.0,'person',0.28,0.1,0.1,0.2,0.4,0.5,1,0,1),(1,2.0,'person',0.27,0.1,0.1,0.2,0.4,0.5,1,0,1);
             INSERT INTO ai_verdicts(camera_id,path,ts,epoch_id,provider,model,pver,dhash,cls,conf,resolved,cost_eur,req_hash,at)
               VALUES (1,'a.mp4',100,5,'ollama','q','q2','OLD','nothing',0.5,0,0,'',1);",
        )
        .unwrap();
        conn.execute("UPDATE ai_verdicts SET dhash=?1", [&old]).unwrap();
        // Nothing to do while the thresholds are the stored ones.
        assert_eq!(rejudge_epoch(&conn, &e, "m1").unwrap().rejudged, 0);
        let m = e.method.with("person_conf", &serde_json::json!(0.25)).unwrap();
        crate::method::commit(&conn, 5, &m, None, "manual", "", &serde_json::json!({}), 0.6).unwrap();
        e.method = m;
        let sim = simulate_verdicts(&conn, &e, "m1", &mh, &e.method.dp()).unwrap();
        assert_eq!(sim["a.mp4"].0, "person", "the forecast sees it before anything is written");
        let r = rejudge_epoch(&conn, &e, "m1").unwrap();
        assert_eq!((r.rejudged, r.changed, r.kept), (1, 1, 0));
        let (v, h): (String, String) = conn.query_row("SELECT verdict, hash FROM detect WHERE id=1", [], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        assert_eq!(v, "person");
        assert_eq!(h, hash_for("m1", &e.method.dp(), &mh));
        let moved: String = conn.query_row("SELECT dhash FROM ai_verdicts", [], |r| r.get(0)).unwrap();
        assert_eq!(moved, h, "the AI answer follows the result");
        let counted: i64 = conn.query_row("SELECT sum(counted) FROM detections", [], |r| r.get(0)).unwrap();
        assert_eq!(counted, 2);
    }

    fn det(cls: &'static str, conf: f32, x0: f32, y0: f32, x1: f32, y1: f32) -> Det {
        Det { cls, conf, x0, y0, x1, y1 }
    }

    fn cand(t: f64, cls: &'static str, conf: f32, moving: Option<f32>, in_zone: bool) -> Cand {
        let p = DParams::default();
        let mut c = Cand { t, det: det(cls, conf, 0.4, 0.4, 0.5, 0.7), moving, changed: 200, in_zone, outside: 1.0, counted: false };
        c.counted = is_counted(&c, &p);
        c
    }

    fn open_sel() -> Selected {
        Selected::build(None, &Zones { noise: vec![false; MW * MH], plaus: vec![false; MW * MH], ..Default::default() })
    }

    #[test]
    fn a_moving_person_in_two_frames_is_a_person() {
        let p = DParams::default();
        let cands = vec![cand(10.0, "person", 0.45, Some(0.2), true), cand(11.0, "person", 0.5, Some(0.15), true)];
        let j = judge("garden", false, 0.0, &cands, &p);
        assert_eq!(j.verdict, "person");
        assert_eq!(j.prio, 2);
        assert!((j.best.unwrap().conf - 0.5).abs() < 1e-6);
    }

    #[test]
    fn a_motionless_chair_taken_for_a_person_does_not_count_but_is_seen() {
        let p = DParams::default();
        let cands = vec![cand(10.0, "person", 0.54, Some(0.0), true), cand(11.0, "person", 0.54, Some(0.001), true)];
        let j = judge("garden", false, 0.0, &cands, &p);
        assert_eq!(j.verdict, "none");
        assert!(j.person_seen, "the empty-room check still sees a person-like box");
    }

    #[test]
    fn one_frame_needs_a_strong_confidence() {
        let p = DParams::default();
        assert_eq!(judge("garden", false, 0.0, &[cand(10.0, "person", 0.45, Some(0.2), true)], &p).verdict, "unsure", "one moving frame of 0.45 is weak");
        assert_eq!(judge("garden", false, 0.0, &[cand(10.0, "person", 0.7, Some(0.2), true)], &p).verdict, "person");
    }

    #[test]
    fn a_person_outside_the_plausible_zone_does_not_count() {
        let p = DParams::default();
        let cands = vec![cand(10.0, "person", 0.8, Some(0.3), false), cand(11.0, "person", 0.8, Some(0.3), false)];
        assert_eq!(judge("garden", false, 0.0, &cands, &p).verdict, "none");
    }

    #[test]
    fn a_confident_cat_is_an_animal_and_a_zebra_or_a_weak_dog_is_unsure_about_the_species() {
        let p = DParams::default();
        let cat = vec![cand(10.0, "cat", 0.7, Some(0.2), true)];
        let j = judge("coop", true, 0.0, &cat, &p);
        assert_eq!((j.verdict, j.prio), ("animal", 1), "a cat at the coop at night is the top level");
        let zebra = vec![cand(10.0, "zebra", 0.65, Some(0.2), true)];
        let j = judge("garden", false, 0.0, &zebra, &p);
        assert_eq!((j.verdict, j.prio), ("unsure", 3));
        assert_eq!(j.flags, vec!["species"]);
        let dog = vec![cand(10.0, "dog", 0.4, Some(0.2), true), cand(11.0, "dog", 0.4, Some(0.2), true)];
        assert_eq!(judge("garden", false, 0.0, &dog, &p).verdict, "unsure");
    }

    #[test]
    fn a_nameless_animal_is_for_the_ai_and_a_hen_is_not_an_animal() {
        let p = DParams::default();
        let see = |role: &str, night: bool, mut v: Vec<Cand>| {
            settle(role, night, &mut v);
            let j = judge(role, night, 0.0, &v, &p);
            (j.verdict, j.best.map(|b| b.cls))
        };
        let beast = || vec![cand(10.0, yolo::BEAST, 0.9, Some(0.2), true), cand(11.0, yolo::BEAST, 0.9, Some(0.2), true)];
        assert_eq!(see("garden", false, beast()), ("unsure", Some(yolo::BEAST)), "somebody is there: who, the AI will say");
        assert_eq!(see("coop", false, beast()).0, "none", "hens by day");
        assert_eq!(see("coop", true, beast()).0, "unsure", "hens sleep at night: a visitor");
        let with_bird = |conf| {
            let mut v = beast();
            v.extend([cand(10.0, "bird", conf, Some(0.2), true), cand(11.0, "bird", conf, Some(0.2), true)]);
            v
        };
        assert_eq!(see("garden", false, with_bird(0.7)).0, "bird");
        let raccoon_called_a_dog = |moving, on| vec![cand(0.0, yolo::BEAST, 0.9, moving, on), cand(0.0, "dog", 0.79, moving, on)];
        assert_eq!(see("garden", false, raccoon_called_a_dog(Some(0.3), true)), ("animal", Some("dog")));
        assert_eq!(see("garden", false, raccoon_called_a_dog(None, true)), ("unsure", Some(yolo::BEAST)), "it sits still: MegaDetector's word counts");
        assert_eq!(see("garden", false, with_bird(0.36)).0, "unsure", "a weak bird may be a fox");
    }

    #[test]
    fn an_animal_that_sits_still_counts_outdoors_and_a_stump_does_not() {
        let p = DParams::default();
        let still = |conf| vec![Cand { in_zone: true, ..cand(3.0, yolo::BEAST, conf, None, false) }];
        let j = judge("garden", false, 0.0, &still(0.5), &p);
        assert_eq!((j.verdict, j.flags.clone()), ("unsure", vec!["still"]));
        assert_eq!(judge("garden", false, 0.0, &still(0.3), &p).verdict, "none");
        assert_eq!(judge("nursery", false, 0.0, &still(0.9), &p).verdict, "none", "toys look like animals");

        // The same box on five days, two clips a day; another one twice; an animal that slept there one night.
        let mut v: Vec<(i64, [f32; 4])> = (0..10).map(|i| (i / 2, [0.50 + i as f32 * 0.0005, 0.6, 0.6, 0.7])).collect();
        v.extend([(1, [0.1, 0.1, 0.2, 0.2]), (2, [0.1, 0.1, 0.2, 0.2])]);
        v.extend((0..20).map(|_| (3, [0.8, 0.8, 0.9, 0.95])));
        let t = things(&v);
        assert!(t[..10].iter().all(|x| *x) && !t[10..].iter().any(|x| *x), "{t:?}");
    }

    #[test]
    fn hens_are_birds_and_no_reason_to_keep_a_clip() {
        let p = DParams::default();
        let cands = vec![cand(10.0, "bird", 0.6, Some(0.2), true), cand(11.0, "bird", 0.6, Some(0.2), true)];
        let j = judge("coop", false, 0.0, &cands, &p);
        assert_eq!((j.verdict, j.prio), ("bird", 4));
    }

    #[test]
    fn a_night_blob_on_the_ground_is_unsure_only_where_animals_are_expected() {
        let p = DParams::default();
        assert_eq!(judge("trap", true, 0.02, &[], &p).verdict, "unsure");
        assert_eq!(judge("trap", true, 0.02, &[], &p).flags, vec!["night_blob"]);
        assert_eq!(judge("trap", false, 0.02, &[], &p).verdict, "none", "daylight: no");
        assert_eq!(judge("nursery", true, 0.02, &[], &p).verdict, "none", "a child's room: no");
        assert_eq!(judge("garden", true, 0.001, &[], &p).verdict, "none", "a small blob is nothing");
    }

    #[test]
    fn a_person_beats_an_animal_in_the_verdict() {
        let p = DParams::default();
        let cands = vec![cand(10.0, "dog", 0.8, Some(0.2), true), cand(10.0, "person", 0.8, Some(0.2), true)];
        assert_eq!(judge("garden", false, 0.0, &cands, &p).verdict, "person");
    }

    #[test]
    fn frames_are_visited_from_the_peak_outwards() {
        assert_eq!(frame_order(5, 2), vec![2, 1, 3, 0, 4]);
        assert_eq!(frame_order(3, 0), vec![0, 1, 2]);
    }

    #[test]
    fn the_window_stays_inside_the_clip() {
        let p = DParams::default();
        assert_eq!(Cut::around_peak(0.0, 60.0, &p), Cut::Window { start: 0.0, n: 5 });
        assert_eq!(Cut::around_peak(30.0, 60.0, &p), Cut::Window { start: 28.0, n: 5 });
        assert_eq!(Cut::around_peak(59.0, 60.0, &p), Cut::Window { start: 55.0, n: 5 });
        assert_eq!(Cut::around_peak(3.0, 4.0, &p), Cut::Window { start: 0.0, n: 5 }, "a clip shorter than the window");
        assert_eq!(Cut::spread(60.0).times(), vec![0.0, 20.0, 40.0]);
    }

    fn grey(v: u8) -> Vec<u8> {
        vec![v; yolo::FW * yolo::FH * 3]
    }

    /// Paints a bright square into a flat frame.
    fn with_square(mut f: Vec<u8>, x: usize, y: usize, s: usize) -> Vec<u8> {
        for yy in y..y + s {
            for xx in x..x + s {
                let i = (yy * yolo::FW + xx) * 3;
                f[i..i + 3].copy_from_slice(&[235, 235, 235]);
            }
        }
        f
    }

    #[test]
    fn a_box_around_something_that_moved_is_moving_and_one_around_a_wall_is_not() {
        let mp = MParams::default();
        let frames = vec![with_square(grey(80), 100, 100, 80), with_square(grey(80), 160, 100, 80), with_square(grey(80), 220, 100, 80)];
        let pairs = change_masks(&frames, false, &mp);
        assert_eq!(pairs.len(), 2);
        assert!(pairs.iter().all(|p| p.is_some()), "a square walking is not a flash");
        let sel = open_sel();
        let p = DParams::default();
        // box around the square's middle position (640x360 -> shares)
        let walking = det("person", 0.8, 160.0 / 640.0, 100.0 / 360.0, 240.0 / 640.0, 180.0 / 360.0);
        let (m, px, zone, outside) = measure(&walking, 1, &pairs, &sel, &p);
        assert!(m.unwrap() > 0.2 && px > 100 && zone && outside > 0.99, "{m:?} {px}");
        // a box in the empty bottom-right corner
        let wall = det("person", 0.8, 0.8, 0.8, 0.95, 0.98);
        let (m, px, _, _) = measure(&wall, 1, &pairs, &sel, &p);
        assert!(m.unwrap() < 0.01 && px < p.move_px, "{m:?} {px}");
    }

    #[test]
    fn an_infrared_switch_is_a_flash_and_moves_nothing() {
        let mp = MParams::default();
        let pairs = change_masks(&[grey(40), grey(160)], false, &mp);
        assert_eq!(pairs.len(), 1);
        assert!(pairs[0].is_none());
        let sel = open_sel();
        let (m, ..) = measure(&det("person", 0.9, 0.2, 0.2, 0.4, 0.6), 0, &pairs, &sel, &DParams::default());
        assert!(m.is_none(), "nothing measurable");
    }

    #[test]
    fn zones_decide_where_a_box_may_be() {
        let zones = motion::rasterize_zones(r#"[{"kind":"plausible","points":[[0,0.5],[1,0.5],[1,1],[0,1]]}]"#);
        let sel = Selected::build(None, &zones);
        let p = DParams::default();
        let (_, _, low, _) = measure(&det("person", 0.8, 0.4, 0.6, 0.5, 0.9), 0, &[], &sel, &p);
        let (_, _, high, _) = measure(&det("person", 0.8, 0.4, 0.05, 0.5, 0.3), 0, &[], &sel, &p);
        assert!(low && !high);
    }

    #[test]
    fn the_trial_run_is_the_densest_consecutive_stretch() {
        let tasks: Vec<Task> = (0..100).map(|i| Task { path: format!("c{i}"), ts: i * 60, size: if (40..50).contains(&i) { 1000 } else { 10 }, dur: 60.0, peak: 1.0, night: false, blob: 0.0, mode: 0 }).collect();
        let t = densest(tasks, 10);
        assert_eq!((t[0].path.as_str(), t[9].path.as_str()), ("c40", "c49"));
    }

    #[test]
    fn the_hash_depends_on_model_parameters_and_motion() {
        let p = DParams::default();
        let a = hash_for("m1", &p, "x");
        assert_ne!(a, hash_for("m2", &p, "x"));
        assert_ne!(a, hash_for("m1", &p, "y"));
        assert_ne!(a, hash_for("m1", &DParams { person_conf: 0.5, ..p.clone() }, "x"));
        assert_eq!(a, hash_for("m1", &p, "x"));
    }
}
