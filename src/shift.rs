//! Shift between two frames of one camera: "was the camera moved, by how much, and is it the same scene?".
//!
//! Frames come from the epoch cache (480 px wide). Each is reduced to a gradient (edge) map 240 px wide and two
//! coarser copies (120 and 60 px). Two frames are compared by weighted normalized correlation of those maps:
//! a coarse search over +-25 % of the width, then a refinement on the finer maps, a small rotation brute force
//! (+-3 deg, step 0.5) for the best candidates, and a parabola through the neighbouring scores for sub-pixel
//! accuracy. The corners of the frame (the time stamp, a logo) are masked out and the middle of the frame (where
//! people walk and things stand) counts less, as in `scene.rs`. No OpenCV: plain loops.
//!
//! Only frames that are **neighbours in time** can be compared reliably (`chain`): the first frame of an epoch and
//! the last one, years later, differ by foliage, light and furniture even when the camera never moved.
//!
//! Sign convention: `dx, dy` say how far the picture content moved from the first frame to the second (positive:
//! right / down), `rot_deg` the turn of the content about the centre (positive: clockwise on the screen).

use crate::config::Config;
use crate::{db, epochs, grid, profiles};
use rusqlite::{params, Connection};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::rc::Rc;

/// Width of the working maps, pixels.
pub const W: usize = 240;
/// Below this share of the frame width (percent) a shift is indistinguishable from noise.
pub const SAME_PCT: f32 = 0.3;
/// From this share of the width (percent) the view is different: zones have to be drawn again.
pub const MOVED_PCT: f32 = 3.0;
/// Turn (degrees) that already counts as a nudge / as a changed view.
pub const NUDGE_ROT_DEG: f32 = 0.5;
pub const MOVED_ROT_DEG: f32 = 2.0;
/// A match needs this correlation, this ratio of the best peak to the best other place, and this much overlap.
pub const MIN_SCORE: f32 = 0.30;
pub const MIN_PEAK_RATIO: f32 = 1.10;
pub const MIN_OVERLAP: f32 = 0.45;
/// How far the coarse search looks (percent of the width, each way).
pub const SEARCH_PCT: f32 = 25.0;
pub const ROT_MAX_DEG: f32 = 3.0;
pub const ROT_STEP_DEG: f32 = 0.5;
/// A chain has at most this many frames per epoch (even sampling).
pub const CHAIN_MAX: usize = 150;
/// Corners masked out: share of the height and of the width taken by each corner.
pub const CORNER_H: f32 = 0.16;
pub const CORNER_W: f32 = 0.34;
/// Weight of the middle of the frame.
const CENTRE_WEIGHT: f32 = 0.15;
/// A gradient map this flat has nothing to match (black frame, covered lens).
const FLAT_MEAN: f32 = 1.0;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// Shift below 0.3 % and no turn: the camera stands where it stood.
    Same,
    /// 0.3 .. 3 %: nudged, the scene is the same.
    Nudge,
    /// From 3 %: the view has changed, the scene is the same.
    Moved,
    /// No confident peak: another scene or nothing to compare.
    Unmatched,
}

impl Kind {
    pub fn as_str(self) -> &'static str {
        match self {
            Kind::Same => "same",
            Kind::Nudge => "nudge",
            Kind::Moved => "moved",
            Kind::Unmatched => "unmatched",
        }
    }
    pub fn parse(s: &str) -> Option<Kind> {
        Some(match s {
            "same" => Kind::Same,
            "nudge" => Kind::Nudge,
            "moved" => Kind::Moved,
            "unmatched" => Kind::Unmatched,
            _ => return None,
        })
    }
}

#[derive(Clone, Copy, Debug)]
pub struct ShiftEstimate {
    /// Percent of the frame width.
    pub dx: f32,
    pub dy: f32,
    pub rot_deg: f32,
    /// Weighted correlation of the maps at the best place, -1..1.
    pub score: f32,
    /// Best peak / best place away from it (coarse search): how unique the answer is.
    pub peak_ratio: f32,
    /// Share of the frame area the two frames share at this shift, 0..1.
    pub overlap: f32,
    pub kind: Kind,
}

impl ShiftEstimate {
    /// Length of the shift in percent of the width.
    pub fn pct(&self) -> f32 {
        self.dx.hypot(self.dy)
    }
    fn unmatched(score: f32, peak_ratio: f32, overlap: f32) -> ShiftEstimate {
        ShiftEstimate { dx: 0.0, dy: 0.0, rot_deg: 0.0, score, peak_ratio, overlap, kind: Kind::Unmatched }
    }
}

/// The verdict for a confident match.
pub fn kind_of(pct: f32, rot_deg: f32) -> Kind {
    if pct >= MOVED_PCT || rot_deg.abs() >= MOVED_ROT_DEG {
        Kind::Moved
    } else if pct >= SAME_PCT || rot_deg.abs() >= NUDGE_ROT_DEG {
        Kind::Nudge
    } else {
        Kind::Same
    }
}

/// A grey picture, `W` pixels wide.
pub struct Gray {
    pub w: usize,
    pub h: usize,
    pub px: Vec<u8>,
}

impl Gray {
    pub fn from_rgb(rgb: &[u8], w: usize, h: usize) -> Option<Gray> {
        if rgb.len() != w * h * 3 {
            return None;
        }
        let px = rgb.chunks_exact(3).map(|p| (0.299 * p[0] as f32 + 0.587 * p[1] as f32 + 0.114 * p[2] as f32) as u8).collect();
        Some(Gray { w, h, px })
    }
}

#[derive(Clone)]
struct Level {
    w: usize,
    h: usize,
    /// Gradient magnitude relative to the picture's own mean (clipped).
    m: Vec<f32>,
    /// 0 in the masked corners, `CENTRE_WEIGHT` in the middle, 1 near the edges.
    wt: Vec<f32>,
}

/// A frame ready for matching.
pub struct Prepared {
    levels: [Level; 3],
    flat: bool,
}

fn pool2(l: &Level) -> Level {
    let (w, h) = (l.w / 2, l.h / 2);
    let mut m = vec![0f32; w * h];
    let mut wt = vec![0f32; w * h];
    for y in 0..h {
        for x in 0..w {
            let i = [(2 * y) * l.w + 2 * x, (2 * y) * l.w + 2 * x + 1, (2 * y + 1) * l.w + 2 * x, (2 * y + 1) * l.w + 2 * x + 1];
            m[y * w + x] = i.iter().map(|&k| l.m[k]).sum::<f32>() / 4.0;
            wt[y * w + x] = i.iter().map(|&k| l.wt[k]).sum::<f32>() / 4.0;
        }
    }
    Level { w, h, m, wt }
}

fn box3(a: &[f32], w: usize, h: usize) -> Vec<f32> {
    let mut out = vec![0f32; a.len()];
    for y in 0..h {
        for x in 0..w {
            let (mut s, mut c) = (0f32, 0f32);
            for yy in y.saturating_sub(1)..=(y + 1).min(h - 1) {
                for xx in x.saturating_sub(1)..=(x + 1).min(w - 1) {
                    s += a[yy * w + xx];
                    c += 1.0;
                }
            }
            out[y * w + x] = s / c;
        }
    }
    out
}

/// Weight of the pixel (x, y): 0 in a masked corner, `CENTRE_WEIGHT` in the middle, a smooth ramp between.
fn pixel_weight(x: usize, y: usize, w: usize, h: usize) -> f32 {
    let (fx, fy) = ((x as f32 + 0.5) / w as f32, (y as f32 + 0.5) / h as f32);
    if (fx < CORNER_W || fx > 1.0 - CORNER_W) && (fy < CORNER_H || fy > 1.0 - CORNER_H) {
        return 0.0;
    }
    let (dx, dy) = ((fx - 0.5).abs() * 2.0, (fy - 0.5).abs() * 2.0);
    let t = ((dx.max(dy) - 0.45) / 0.35).clamp(0.0, 1.0);
    CENTRE_WEIGHT + (1.0 - CENTRE_WEIGHT) * t * t * (3.0 - 2.0 * t)
}

/// Gradient maps of a frame. `None` when the picture has the wrong size.
pub fn prepare(g: &Gray) -> Option<Prepared> {
    let (w, h) = (g.w, g.h);
    if w != W || !(32..=400).contains(&h) || g.px.len() != w * h {
        return None;
    }
    let f: Vec<f32> = g.px.iter().map(|&v| v as f32).collect();
    let mut mag = vec![0f32; w * h];
    for y in 1..h - 1 {
        for x in 1..w - 1 {
            let p = |dx: usize, dy: usize| f[(y + dy - 1) * w + (x + dx - 1)];
            let gx = -p(0, 0) + p(2, 0) - 2.0 * p(0, 1) + 2.0 * p(2, 1) - p(0, 2) + p(2, 2);
            let gy = -p(0, 0) - 2.0 * p(1, 0) - p(2, 0) + p(0, 2) + 2.0 * p(1, 2) + p(2, 2);
            mag[y * w + x] = (gx * gx + gy * gy).sqrt();
        }
    }
    let mag = box3(&mag, w, h);
    let wt: Vec<f32> = (0..w * h).map(|i| pixel_weight(i % w, i / w, w, h)).collect();
    let (mut s, mut sw) = (0f64, 0f64);
    for i in 0..w * h {
        s += (mag[i] * wt[i]) as f64;
        sw += wt[i] as f64;
    }
    let mean = if sw > 0.0 { (s / sw) as f32 } else { 0.0 };
    let flat = mean < FLAT_MEAN;
    let m: Vec<f32> = if flat { vec![0.0; w * h] } else { mag.iter().map(|v| (v / mean).min(5.0)).collect() };
    let l0 = Level { w, h, m, wt };
    let l1 = pool2(&l0);
    let l2 = pool2(&l1);
    Some(Prepared { levels: [l0, l1, l2], flat })
}

/// Weighted correlation of `a` moved by (dx, dy) onto `b`, and the geometric overlap (share of the area).
fn corr(a: &Level, b: &Level, dx: i32, dy: i32) -> (f32, f32) {
    let (w, h) = (a.w as i32, a.h as i32);
    let (x0, x1) = ((-dx).max(0), (w - dx).min(w));
    let (y0, y1) = ((-dy).max(0), (h - dy).min(h));
    if x1 <= x0 || y1 <= y0 {
        return (-1.0, 0.0);
    }
    let overlap = ((x1 - x0) * (y1 - y0)) as f32 / (w * h) as f32;
    let (mut sw, mut sa, mut sb, mut saa, mut sbb, mut sab) = (0f64, 0f64, 0f64, 0f64, 0f64, 0f64);
    for y in y0..y1 {
        let ra = (y * w) as usize;
        let rb = ((y + dy) * w + dx) as usize;
        for x in x0..x1 {
            let (ia, ib) = (ra + x as usize, (rb as i64 + x as i64) as usize);
            let k = (a.wt[ia] * b.wt[ib]) as f64;
            if k == 0.0 {
                continue;
            }
            let (va, vb) = (a.m[ia] as f64, b.m[ib] as f64);
            sw += k;
            sa += k * va;
            sb += k * vb;
            saa += k * va * va;
            sbb += k * vb * vb;
            sab += k * va * vb;
        }
    }
    if sw < 1e-6 {
        return (-1.0, overlap);
    }
    let (ma, mb) = (sa / sw, sb / sw);
    let (va, vb, cov) = (saa / sw - ma * ma, sbb / sw - mb * mb, sab / sw - ma * mb);
    if va < 1e-9 || vb < 1e-9 {
        return (-1.0, overlap);
    }
    (((cov / (va * vb).sqrt()) as f32).clamp(-1.0, 1.0), overlap)
}

/// `l` turned by `deg` (positive = clockwise on the screen) about its centre; what falls outside has weight 0.
fn rotate(l: &Level, deg: f32) -> Level {
    let (w, h) = (l.w, l.h);
    let (s, c) = deg.to_radians().sin_cos();
    let (cx, cy) = ((w as f32 - 1.0) / 2.0, (h as f32 - 1.0) / 2.0);
    let mut m = vec![0f32; w * h];
    let mut wt = vec![0f32; w * h];
    for y in 0..h {
        for x in 0..w {
            let (qx, qy) = (x as f32 - cx, y as f32 - cy);
            let (sx, sy) = (c * qx + s * qy + cx, -s * qx + c * qy + cy);
            if sx < 0.0 || sy < 0.0 || sx > (w - 1) as f32 || sy > (h - 1) as f32 {
                continue;
            }
            let (x0, y0) = (sx.floor() as usize, sy.floor() as usize);
            let (x1, y1) = ((x0 + 1).min(w - 1), (y0 + 1).min(h - 1));
            let (fx, fy) = (sx - x0 as f32, sy - y0 as f32);
            let at = |v: &[f32], xx: usize, yy: usize| v[yy * w + xx];
            let bil = |v: &[f32]| (1.0 - fy) * ((1.0 - fx) * at(v, x0, y0) + fx * at(v, x1, y0)) + fy * ((1.0 - fx) * at(v, x0, y1) + fx * at(v, x1, y1));
            m[y * w + x] = bil(&l.m);
            wt[y * w + x] = bil(&l.wt);
        }
    }
    Level { w, h, m, wt }
}

/// Best integer shift inside the square of radius `r` around (cx, cy).
fn search(a: &Level, b: &Level, cx: i32, cy: i32, r: i32) -> (i32, i32, f32) {
    let mut best = (cx, cy, -2.0f32);
    for dy in cy - r..=cy + r {
        for dx in cx - r..=cx + r {
            let (s, _) = corr(a, b, dx, dy);
            if s > best.2 {
                best = (dx, dy, s);
            }
        }
    }
    best
}

/// Peak position of a parabola through three scores at -1, 0, +1 (the offset from the middle, -0.5..0.5).
fn parabola(sm: f32, s0: f32, sp: f32) -> f32 {
    let den = sm - 2.0 * s0 + sp;
    if den >= -1e-6 {
        return 0.0;
    }
    (0.5 * (sm - sp) / den).clamp(-0.5, 0.5)
}

struct Refined {
    /// Pixels of the full-size map.
    tx: f32,
    ty: f32,
    rot: f32,
    score: f32,
    overlap: f32,
}

fn refine(a: &Prepared, b: &Prepared, c2: (i32, i32)) -> Refined {
    let (a0, b0, a1, b1) = (&a.levels[0], &b.levels[0], &a.levels[1], &b.levels[1]);
    // the 120 px level: integer place without a turn, then the best turn with the place re-searched near it
    let (mut tx, mut ty, s0) = search(a1, b1, 2 * c2.0, 2 * c2.1, 2);
    let mut best_rot = 0.0f32;
    let mut best_s = s0;
    let steps = (ROT_MAX_DEG / ROT_STEP_DEG).round() as i32;
    for k in -steps..=steps {
        if k == 0 {
            continue;
        }
        let deg = k as f32 * ROT_STEP_DEG;
        let (x, y, s) = search(&rotate(a1, deg), b1, tx, ty, 2);
        if s > best_s + 0.003 {
            best_s = s;
            best_rot = deg;
            (tx, ty) = (x, y);
        }
    }
    // the full-size level
    let rotated = |deg: f32| if deg == 0.0 { a0.clone() } else { rotate(a0, deg) };
    let (mut ra, mut rot) = (rotated(best_rot), best_rot);
    let (mut x, mut y, mut s) = search(&ra, b0, 2 * tx, 2 * ty, 2);
    for d in [-ROT_STEP_DEG / 2.0, ROT_STEP_DEG / 2.0] {
        let cand = rotated(best_rot + d);
        let (cx, cy, cs) = search(&cand, b0, x, y, 1);
        if cs > s + 0.002 {
            (ra, rot, x, y, s) = (cand, best_rot + d, cx, cy, cs);
        }
    }
    // sub-pixel: a parabola through the neighbouring scores on each axis
    let sc = |dx: i32, dy: i32| corr(&ra, b0, x + dx, y + dy).0;
    let fx = parabola(sc(-1, 0), s, sc(1, 0));
    let fy = parabola(sc(0, -1), s, sc(0, 1));
    let (_, overlap) = corr(&ra, b0, x, y);
    Refined { tx: x as f32 + fx, ty: y as f32 + fy, rot, score: s, overlap }
}

/// How `b` is placed against `a`. Flat or too different frames give `Kind::Unmatched`.
pub fn estimate(a: &Prepared, b: &Prepared) -> ShiftEstimate {
    // a flat picture has nothing to match; frames of different formats (the camera was reconfigured) cannot be laid over each other
    if a.flat || b.flat || a.levels[0].h != b.levels[0].h {
        return ShiftEstimate::unmatched(0.0, 0.0, 0.0);
    }
    let (a2, b2) = (&a.levels[2], &b.levels[2]);
    let r = ((SEARCH_PCT / 100.0 * a2.w as f32).round() as i32).max(2);
    let n = (2 * r + 1) as usize;
    let mut surface = vec![-1.0f32; n * n];
    for dy in -r..=r {
        for dx in -r..=r {
            let (s, ov) = corr(a2, b2, dx, dy);
            if ov >= 0.3 {
                surface[(dy + r) as usize * n + (dx + r) as usize] = s;
            }
        }
    }
    let cell = |i: usize| ((i % n) as i32 - r, (i / n) as i32 - r);
    let best_i = (0..surface.len()).max_by(|&i, &j| surface[i].partial_cmp(&surface[j]).unwrap_or(std::cmp::Ordering::Equal)).unwrap_or(0);
    let best = cell(best_i);
    let best_s = surface[best_i];
    if best_s <= 0.0 {
        return ShiftEstimate::unmatched(best_s.max(-1.0), 0.0, 0.0);
    }
    // the best place away from the peak (a repeating texture has several equal ones)
    let second_i = (0..surface.len())
        .filter(|&i| {
            let c = cell(i);
            (c.0 - best.0).abs().max((c.1 - best.1).abs()) > 3
        })
        .max_by(|&i, &j| surface[i].partial_cmp(&surface[j]).unwrap_or(std::cmp::Ordering::Equal));
    let second_s = second_i.map(|i| surface[i]).unwrap_or(0.0);
    let mut cands = vec![best];
    if let Some(i) = second_i.filter(|&i| surface[i] > 0.2 && surface[i] > 0.6 * best_s) {
        cands.push(cell(i));
    }
    let top = cands.into_iter().map(|c| refine(a, b, c)).max_by(|p, q| p.score.partial_cmp(&q.score).unwrap_or(std::cmp::Ordering::Equal)).expect("one candidate at least");
    let peak_ratio = (best_s / second_s.max(0.02)).min(50.0);
    let width = a.levels[0].w as f32;
    let (dx, dy) = (top.tx / width * 100.0, top.ty / width * 100.0);
    let confident = top.score >= MIN_SCORE && peak_ratio >= MIN_PEAK_RATIO && top.overlap >= MIN_OVERLAP;
    if !confident {
        return ShiftEstimate::unmatched(top.score, peak_ratio, top.overlap);
    }
    ShiftEstimate { dx, dy, rot_deg: top.rot, score: top.score, peak_ratio, overlap: top.overlap, kind: kind_of(dx.hypot(dy), top.rot) }
}

// ---------------------------------------------------------------- chains

/// One step of a chain: the frame of `day_a` against the next frame `day_b`, and where the camera is by now
/// compared with the first frame of the chain (the sum of the steps since the last loss).
#[derive(Clone, Debug)]
pub struct Step {
    pub day_a: i64,
    pub day_b: i64,
    pub est: ShiftEstimate,
    pub cum_dx: f32,
    pub cum_dy: f32,
    pub cum_rot: f32,
    /// No match: the sum starts again from this frame.
    pub lost: bool,
}

/// At most `max` days, evenly spread, the last one always kept.
pub fn sample_days(days: &[i64], max: usize) -> Vec<i64> {
    if days.len() <= max || max < 2 {
        return days.to_vec();
    }
    let mut out: Vec<i64> = (0..max).map(|k| days[k * (days.len() - 1) / (max - 1)]).collect();
    out.dedup();
    out
}

/// The running sum of a chain: restarts when a step is lost.
#[derive(Default)]
struct Sum {
    dx: f32,
    dy: f32,
    rot: f32,
}

impl Sum {
    fn step(&mut self, day_a: i64, day_b: i64, est: ShiftEstimate) -> Step {
        let lost = est.kind == Kind::Unmatched;
        if lost {
            *self = Sum::default();
        } else {
            self.dx += est.dx;
            self.dy += est.dy;
            self.rot += est.rot_deg;
        }
        Step { day_a, day_b, est, cum_dx: self.dx, cum_dy: self.dy, cum_rot: self.rot, lost }
    }
}

/// Compares every frame with the one before it. A frame that cannot be loaded is skipped. When a step is lost
/// the next frame is compared with the frame that was lost (the scene may have changed for good) and the sum restarts.
pub fn chain(days: &[i64], load: &mut dyn FnMut(i64) -> Option<Prepared>) -> Vec<Step> {
    let mut steps = Vec::new();
    let mut prev: Option<(i64, Prepared)> = None;
    let mut sum = Sum::default();
    for &d in days {
        let Some(cur) = load(d) else { continue };
        if let Some((pd, p)) = &prev {
            steps.push(sum.step(*pd, d, estimate(p, &cur)));
        }
        prev = Some((d, cur));
    }
    steps
}

// ---------------------------------------------------------------- frames from the cache

/// The epoch cache picture of a day as matching maps (`None`: no picture or ffmpeg failed).
pub fn load_prepared(cfg: &Config, camera_id: i64, day: i64) -> Option<Prepared> {
    let path = epochs::frame_path(cfg, camera_id, day);
    if !path.exists() {
        return None;
    }
    let (rgb, h) = grid::decode_jpeg(&cfg.tools.ffmpeg, &path, W).ok()?;
    prepare(&Gray::from_rgb(&rgb, W, h)?)
}

/// Keeps the maps of the frames used a moment ago (a pair of neighbours shares frames with the next pair).
pub struct Loader<'a> {
    cfg: &'a Config,
    camera_id: i64,
    cache: HashMap<i64, Option<Rc<Prepared>>>,
}

impl<'a> Loader<'a> {
    pub fn new(cfg: &'a Config, camera_id: i64) -> Loader<'a> {
        Loader { cfg, camera_id, cache: HashMap::new() }
    }
    fn get(&mut self, day: i64) -> Option<Rc<Prepared>> {
        if self.cache.len() > 24 && !self.cache.contains_key(&day) {
            self.cache.clear();
        }
        let (cfg, cam) = (self.cfg, self.camera_id);
        self.cache.entry(day).or_insert_with(|| load_prepared(cfg, cam, day).map(Rc::new)).clone()
    }
}

// ---------------------------------------------------------------- the database

/// A stored pair.
#[derive(Clone, Debug)]
pub struct Stored {
    pub day_a: i64,
    pub day_b: i64,
    pub est: ShiftEstimate,
}

fn read_row(r: &rusqlite::Row) -> rusqlite::Result<Stored> {
    let kind: String = r.get(8)?;
    Ok(Stored {
        day_a: r.get(0)?,
        day_b: r.get(1)?,
        est: ShiftEstimate {
            dx: r.get::<_, f64>(2)? as f32,
            dy: r.get::<_, f64>(3)? as f32,
            rot_deg: r.get::<_, f64>(4)? as f32,
            score: r.get::<_, f64>(5)? as f32,
            peak_ratio: r.get::<_, f64>(6)? as f32,
            overlap: r.get::<_, f64>(7)? as f32,
            kind: Kind::parse(&kind).unwrap_or(Kind::Unmatched),
        },
    })
}

const COLS: &str = "day_a,day_b,dx,dy,rot,score,peak,overlap,kind";

pub fn get(conn: &Connection, camera_id: i64, a: i64, b: i64) -> Option<Stored> {
    conn.query_row(&format!("SELECT {COLS} FROM epoch_shift WHERE camera_id=?1 AND day_a=?2 AND day_b=?3"), params![camera_id, a, b], read_row).ok()
}

fn put(conn: &Connection, camera_id: i64, s: &Stored) -> rusqlite::Result<()> {
    let e = &s.est;
    conn.execute(
        "INSERT OR REPLACE INTO epoch_shift(camera_id,day_a,day_b,dx,dy,rot,score,peak,overlap,kind,at) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11)",
        params![camera_id, s.day_a, s.day_b, e.dx as f64, e.dy as f64, e.rot_deg as f64, e.score as f64, e.peak_ratio as f64, e.overlap as f64, e.kind.as_str(), db::now()],
    )?;
    Ok(())
}

/// The better of several stored answers: a confident one with the highest score, else the highest score.
fn better(a: Stored, b: Stored) -> Stored {
    let key = |s: &Stored| (s.est.kind != Kind::Unmatched, s.est.score);
    if key(&b) > key(&a) {
        b
    } else {
        a
    }
}

/// The pairs compared across a boundary: the last two frames before it with the first two after it.
fn boundary_pairs(before: &[i64], after: &[i64]) -> Vec<(i64, i64)> {
    let b: Vec<i64> = before.iter().rev().take(2).copied().collect();
    let a: Vec<i64> = after.iter().take(2).copied().collect();
    b.iter().flat_map(|&x| a.iter().map(move |&y| (x, y))).collect()
}

/// What is stored about a boundary (nothing is computed). `before` / `after` = the compared days around it.
pub fn boundary_pick(conn: &Connection, camera_id: i64, before: &[i64], after: &[i64]) -> Option<Stored> {
    boundary_pairs(before, after).into_iter().filter_map(|(a, b)| get(conn, camera_id, a, b)).reduce(better)
}

/// Computes (and stores) the missing pairs of one boundary; returns how many were new.
pub fn boundary_compute(conn: &Connection, camera_id: i64, before: &[i64], after: &[i64], loader: &mut Loader) -> Result<usize, String> {
    let mut n = 0;
    for (a, b) in boundary_pairs(before, after) {
        if get(conn, camera_id, a, b).is_some() {
            continue;
        }
        // a frame that cannot be read: nothing is stored, a later run tries again
        let (Some(pa), Some(pb)) = (loader.get(a), loader.get(b)) else { continue };
        put(conn, camera_id, &Stored { day_a: a, day_b: b, est: estimate(&pa, &pb) }).map_err(|e| e.to_string())?;
        n += 1;
    }
    Ok(n)
}

/// The compared days (no infrared / black ones when avoidable) and the first compared day of each epoch after the first.
fn camera_boundaries(conn: &Connection, camera_id: i64) -> rusqlite::Result<Vec<(i64, Vec<i64>, Vec<i64>)>> {
    let (days, _) = profiles::comparable(profiles::load_days(conn, camera_id)?);
    let nums: Vec<i64> = days.iter().map(|d| d.day).collect();
    let mut out = Vec::new();
    for e in profiles::load_epochs(conn, camera_id)?.iter().skip(1) {
        let r = nums.partition_point(|&d| d < e.start_day);
        if r >= 1 && r < nums.len() {
            out.push((e.start_day, nums[r.saturating_sub(2)..r].to_vec(), nums[r..(r + 2).min(nums.len())].to_vec()));
        }
    }
    Ok(out)
}

/// Computes the shift across every boundary of a camera that has none yet. Resumable: every pair is stored
/// right away. Returns the number of new pairs.
pub fn compute_camera(conn: &Connection, cfg: &Config, camera_id: i64, cancel: &dyn Fn() -> bool) -> Result<usize, String> {
    let mut loader = Loader::new(cfg, camera_id);
    let mut n = 0;
    for (_, before, after) in camera_boundaries(conn, camera_id).map_err(|e| e.to_string())? {
        if cancel() {
            break;
        }
        n += boundary_compute(conn, camera_id, &before, &after, &mut loader)?;
    }
    Ok(n)
}

/// The chain over the days of one epoch (at most `CHAIN_MAX` frames, evenly spread): did the view change inside it?
/// Pairs already stored are not computed again, every new pair is stored at once (resumable).
pub fn epoch_chain(conn: &Connection, cfg: &Config, camera_id: i64, from: i64, to: i64, cancel: &dyn Fn() -> bool) -> Result<Vec<Step>, String> {
    let (days, _) = profiles::comparable(profiles::load_days(conn, camera_id).map_err(|e| e.to_string())?);
    let days: Vec<i64> = days.iter().map(|d| d.day).filter(|d| (from..=to).contains(d)).collect();
    let mut loader = Loader::new(cfg, camera_id);
    let mut steps = Vec::new();
    let mut sum = Sum::default();
    let mut prev: Option<i64> = None;
    for d in sample_days(&days, CHAIN_MAX) {
        if cancel() {
            break;
        }
        let Some(p) = prev else {
            if loader.get(d).is_some() {
                prev = Some(d);
            }
            continue;
        };
        let est = match get(conn, camera_id, p, d) {
            Some(s) => s.est,
            None => {
                let (Some(pa), Some(pb)) = (loader.get(p), loader.get(d)) else { continue };
                let est = estimate(&pa, &pb);
                put(conn, camera_id, &Stored { day_a: p, day_b: d, est }).map_err(|e| e.to_string())?;
                est
            }
        };
        steps.push(sum.step(p, d, est));
        prev = Some(d);
    }
    Ok(steps)
}

/// What a chain says in numbers and the biggest steps (for the epoch screen).
pub fn chain_json(steps: &[Step]) -> Value {
    let count = |k: Kind| steps.iter().filter(|s| s.est.kind == k).count();
    let mut big: Vec<&Step> = steps.iter().filter(|s| matches!(s.est.kind, Kind::Moved | Kind::Nudge)).collect();
    big.sort_by(|a, b| b.est.pct().partial_cmp(&a.est.pct()).unwrap_or(std::cmp::Ordering::Equal));
    json!({
        "steps": steps.len(), "same": count(Kind::Same), "nudge": count(Kind::Nudge), "moved": count(Kind::Moved), "lost": steps.iter().filter(|s| s.lost).count(),
        // where the view is by the end of the last unbroken run of steps, against its first frame
        "end_pct": steps.last().map(|s| ((s.cum_dx.hypot(s.cum_dy)) * 100.0).round() / 100.0), "end_rot": steps.last().map(|s| (s.cum_rot * 100.0).round() / 100.0),
        "biggest": big.iter().take(5).map(|s| json!({ "day_a": s.day_a, "day_b": s.day_b, "kind": s.est.kind.as_str(), "pct": (s.est.pct() * 100.0).round() / 100.0, "rot": (s.est.rot_deg * 100.0).round() / 100.0 })).collect::<Vec<_>>(),
    })
}

/// A label of the boundary for the screens and for the package: what the shift says about the cause.
/// `moved`: the camera was moved; `nudge`: slightly; `same`: it stands where it stood, so the change is a thing,
/// light or the season; `unmatched`: another scene or nothing to compare.
pub fn json_of(s: &Stored, weak_frames: bool) -> Value {
    let e = &s.est;
    let r = |v: f32, k: f32| ((v * k).round() / k) as f64;
    json!({
        "day_a": s.day_a, "day_b": s.day_b, "kind": e.kind.as_str(), "dx": r(e.dx, 100.0), "dy": r(e.dy, 100.0), "pct": r(e.pct(), 100.0),
        "rot": r(e.rot_deg, 100.0), "score": r(e.score, 1000.0), "peak": r(e.peak_ratio, 100.0), "overlap": r(e.overlap, 100.0),
        // the camera stands in the same place on comparable frames: a thing, the light or the season changed, not the view
        "temporary": e.kind == Kind::Same && !weak_frames,
    })
}

// ---------------------------------------------------------------- comparison with the reference (local only)

/// `camclean shift-bench <camera> [reference.json]`: runs the chain over the frames of the reference scan
/// (`local/research/shift-scan/shift.json`, made with SIFT + RANSAC in Python) and prints how often the verdicts
/// agree. Only steps where the reference is confident (>= 20 inliers, correlation >= 0.5) count. Reads the frame cache
/// only; nothing is written.
pub fn bench(cfg: &Config, camera: &str, reference: &std::path::Path) -> Result<(), String> {
    let text = std::fs::read_to_string(reference).map_err(|e| format!("эталон {}: {e}", reference.display()))?;
    let recs: Vec<Value> = serde_json::from_str(&text).map_err(|e| format!("эталон не разобран: {e}"))?;
    let recs: Vec<&Value> = recs.iter().filter(|r| r["camera"].as_str() == Some(camera) && r["timeline"].is_array()).collect();
    if recs.is_empty() {
        return Err(format!("в эталоне нет эпох камеры «{camera}»"));
    }
    // the reference measured 480 px wide frames and drew its own lines at 1.5 px (a shift below is noise) and 15 px
    // (a changed view): about 0.3 % and 3 % of the width
    let ref_kind = |px: f64| if px < 1.5 { Kind::Same } else if px < 15.0 { Kind::Nudge } else { Kind::Moved };
    let names = [Kind::Same, Kind::Nudge, Kind::Moved, Kind::Unmatched];
    let idx = |k: Kind| names.iter().position(|n| *n == k).unwrap_or(3);
    let mut matrix = [[0u32; 4]; 4]; // [reference][mine]
    let (mut lost_total, mut lost_agree) = (0u32, 0u32);
    let mut diffs: Vec<f64> = Vec::new();
    let mut worst: Vec<(f64, String)> = Vec::new();
    for rec in &recs {
        let cam_id = rec["camera_id"].as_i64().ok_or("в эталоне нет camera_id")?;
        let tl = rec["timeline"].as_array().cloned().unwrap_or_default();
        let days: Vec<i64> = tl.iter().filter_map(|t| t["day"].as_i64()).collect();
        let steps = chain(&days, &mut |d| load_prepared(cfg, cam_id, d));
        let by_day: HashMap<i64, &Value> = tl.iter().filter_map(|t| t["day"].as_i64().map(|d| (d, t))).collect();
        let (mut n, mut agree) = (0u32, 0u32);
        for st in &steps {
            let Some(t) = by_day.get(&st.day_b) else { continue };
            if t["prev"].as_i64() != Some(st.day_a) {
                continue;
            }
            if t["lost"].as_bool() == Some(true) {
                lost_total += 1;
                lost_agree += (st.est.kind == Kind::Unmatched) as u32;
                continue;
            }
            let (inl, ncc, px) = (t["inl"].as_i64().unwrap_or(0), t["ncc"].as_f64().unwrap_or(0.0), t["step"].as_f64());
            let Some(px) = px else { continue };
            if inl < 20 || ncc < 0.5 {
                continue;
            }
            let rk = ref_kind(px);
            matrix[idx(rk)][idx(st.est.kind)] += 1;
            n += 1;
            agree += (rk == st.est.kind) as u32;
            if st.est.kind != Kind::Unmatched {
                diffs.push((st.est.pct() as f64 * 4.8 - px).abs());
            }
            if rk != st.est.kind {
                worst.push((px, format!("{}: эталон {} ({px:.1} px), у нас {} ({:.2} %, поворот {:.1}°, сходство {:.2}, пик ×{:.2})", t["date"].as_str().unwrap_or("?"), rk.as_str(), st.est.kind.as_str(), st.est.pct(), st.est.rot_deg, st.est.score, st.est.peak_ratio)));
            }
        }
        println!("эпоха {} ({} – {}): шагов с уверенным эталоном {n}, совпало {agree}", rec["epoch"], rec["start"].as_str().unwrap_or("?"), rec["end"].as_str().unwrap_or("?"));
    }
    let total: u32 = matrix.iter().flatten().sum();
    let agree: u32 = (0..4).map(|i| matrix[i][i]).sum();
    println!("\nэталон ↓ / у нас →    same  nudge  moved  unmatched");
    for (i, k) in names.iter().enumerate() {
        println!("{:<20} {:>5} {:>6} {:>6} {:>10}", k.as_str(), matrix[i][0], matrix[i][1], matrix[i][2], matrix[i][3]);
    }
    println!("\nсовпало вердиктов: {agree} из {total} ({:.1} %)", 100.0 * agree as f64 / total.max(1) as f64);
    if !diffs.is_empty() {
        diffs.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        println!("разница длины сдвига с эталоном (px кадра 480): медиана {:.2}, 90-й процентиль {:.2}", diffs[diffs.len() / 2], diffs[diffs.len() * 9 / 10]);
    }
    if lost_total > 0 {
        println!("эталон «не сопоставил»: {lost_total}, мы тоже не сопоставили: {lost_agree}");
    }
    worst.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));
    for (_, line) in worst.iter().take(12) {
        println!("  ✗ {line}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> f32 {
            self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            ((self.0 >> 33) as f32) / (1u64 << 31) as f32
        }
    }

    /// An analytic scene: soft blobs of different size plus bars with soft edges, drawn at any shift and turn.
    struct Scene {
        blobs: Vec<(f32, f32, f32, f32)>, // x, y, sigma, amplitude
        bars: Vec<(f32, f32, f32, f32, f32)>, // x, y, half w, half h, amplitude
    }

    impl Scene {
        fn new(seed: u64) -> Scene {
            let mut r = Rng(seed);
            let blobs = (0..70).map(|_| (r.next() * 300.0 - 30.0, r.next() * 180.0 - 20.0, 2.0 + r.next() * 7.0, (r.next() - 0.5) * 160.0)).collect();
            let bars = (0..14).map(|_| (r.next() * 260.0, r.next() * 150.0, 4.0 + r.next() * 22.0, 3.0 + r.next() * 14.0, (r.next() - 0.5) * 140.0)).collect();
            Scene { blobs, bars }
        }

        fn at(&self, x: f32, y: f32) -> f32 {
            let sstep = |v: f32| 1.0 / (1.0 + (-v * 1.4).exp());
            let mut v = 110.0;
            for &(bx, by, s, a) in &self.blobs {
                let d2 = (x - bx).powi(2) + (y - by).powi(2);
                if d2 < 16.0 * s * s {
                    v += a * (-d2 / (2.0 * s * s)).exp();
                }
            }
            for &(bx, by, hw, hh, a) in &self.bars {
                v += a * sstep(hw - (x - bx).abs()) * sstep(hh - (y - by).abs());
            }
            v
        }

        /// The scene as seen when the camera content moved by (tx, ty) pixels and turned by `deg` about the centre.
        fn render(&self, h: usize, tx: f32, ty: f32, deg: f32, noise: f32, seed: u64) -> Gray {
            let (s, c) = deg.to_radians().sin_cos();
            let (cx, cy) = ((W as f32 - 1.0) / 2.0, (h as f32 - 1.0) / 2.0);
            let mut rng = Rng(seed);
            let mut px = Vec::with_capacity(W * h);
            for y in 0..h {
                for x in 0..W {
                    let (qx, qy) = (x as f32 - cx - tx, y as f32 - cy - ty);
                    let (sx, sy) = (c * qx + s * qy + cx, -s * qx + c * qy + cy);
                    px.push((self.at(sx, sy) + (rng.next() - 0.5) * noise).clamp(0.0, 255.0) as u8);
                }
            }
            Gray { w: W, h, px }
        }
    }

    const H: usize = 135;

    fn est(a: &Gray, b: &Gray) -> ShiftEstimate {
        estimate(&prepare(a).unwrap(), &prepare(b).unwrap())
    }

    #[test]
    fn thresholds_are_the_documented_ones() {
        assert_eq!((SAME_PCT, MOVED_PCT, ROT_MAX_DEG, ROT_STEP_DEG), (0.3, 3.0, 3.0, 0.5));
        assert_eq!(kind_of(0.29, 0.0), Kind::Same);
        assert_eq!(kind_of(0.3, 0.0), Kind::Nudge);
        assert_eq!(kind_of(2.99, 0.0), Kind::Nudge);
        assert_eq!(kind_of(3.0, 0.0), Kind::Moved);
        assert_eq!(kind_of(0.0, 0.5), Kind::Nudge, "a small turn alone is a nudge");
        assert_eq!(kind_of(0.0, -2.0), Kind::Moved, "a big turn alone is a changed view");
        for k in [Kind::Same, Kind::Nudge, Kind::Moved, Kind::Unmatched] {
            assert_eq!(Kind::parse(k.as_str()), Some(k));
        }
    }

    #[test]
    fn the_same_picture_is_the_same() {
        let sc = Scene::new(1);
        let (a, b) = (sc.render(H, 0.0, 0.0, 0.0, 6.0, 1), sc.render(H, 0.0, 0.0, 0.0, 6.0, 2));
        let e = est(&a, &b);
        assert_eq!(e.kind, Kind::Same, "{e:?}");
        assert!(e.pct() < 0.2 && e.rot_deg.abs() < 0.3 && e.score > 0.8, "{e:?}");
        assert!(e.overlap > 0.95 && e.peak_ratio > 1.1, "{e:?}");
    }

    #[test]
    fn a_known_shift_is_found_with_its_sign_and_size() {
        let sc = Scene::new(2);
        let a = sc.render(H, 0.0, 0.0, 0.0, 6.0, 1);
        for &(tx, ty) in &[(6.5f32, -3.2f32), (1.2, 0.0), (0.0, -1.7), (30.0, 10.0), (-22.4, 15.3), (-0.9, 0.5)] {
            let b = sc.render(H, tx, ty, 0.0, 6.0, 3);
            let e = est(&a, &b);
            let want = (tx / W as f32 * 100.0, ty / W as f32 * 100.0);
            assert!((e.dx - want.0).abs() < 0.25 && (e.dy - want.1).abs() < 0.25, "shift ({tx},{ty}) px: wanted {want:?} got ({}, {}) {e:?}", e.dx, e.dy);
            assert_eq!(e.kind, kind_of(want.0.hypot(want.1), 0.0), "({tx},{ty}) {e:?}");
        }
        // classes at the borders of the scale
        assert_eq!(est(&a, &sc.render(H, 0.5, 0.0, 0.0, 6.0, 3)).kind, Kind::Same, "0.2 % is noise");
        assert_eq!(est(&a, &sc.render(H, 2.0, 0.0, 0.0, 6.0, 3)).kind, Kind::Nudge);
        assert_eq!(est(&a, &sc.render(H, 12.0, 0.0, 0.0, 6.0, 3)).kind, Kind::Moved);
    }

    #[test]
    fn a_turn_with_a_shift_is_found() {
        let sc = Scene::new(3);
        let a = sc.render(H, 0.0, 0.0, 0.0, 6.0, 1);
        for &(tx, ty, deg) in &[(4.0f32, 2.0f32, 2.0f32), (-5.0, 1.0, -1.5), (0.0, 0.0, 3.0), (10.0, -4.0, 1.0)] {
            let e = est(&a, &sc.render(H, tx, ty, deg, 6.0, 4));
            assert!((e.rot_deg - deg).abs() <= 0.5, "turn {deg}: {e:?}");
            assert!((e.dx - tx / W as f32 * 100.0).abs() < 0.6 && (e.dy - ty / W as f32 * 100.0).abs() < 0.6, "shift ({tx},{ty}) with turn {deg}: {e:?}");
            assert_ne!(e.kind, Kind::Unmatched);
        }
    }

    #[test]
    fn a_thing_in_the_middle_does_not_hide_the_shift() {
        let sc = Scene::new(4);
        let a = sc.render(H, 0.0, 0.0, 0.0, 6.0, 1);
        let mut b = sc.render(H, 9.0, -2.0, 0.0, 6.0, 5);
        for y in 45..95 {
            for x in 90..150 {
                b.px[y * W + x] = if (x + y) % 6 < 3 { 250 } else { 20 }; // a striped box where the people are
            }
        }
        let e = est(&a, &b);
        assert!((e.dx - 9.0 / W as f32 * 100.0).abs() < 0.5 && (e.dy + 2.0 / W as f32 * 100.0).abs() < 0.5, "{e:?}");
        assert_eq!(e.kind, Kind::Moved);
    }

    #[test]
    fn the_time_stamp_in_the_corner_does_not_pull_the_answer_to_zero() {
        let sc = Scene::new(5);
        let stamp = |g: &mut Gray| {
            for y in 3..16 {
                for x in 4..70 {
                    g.px[y * W + x] = if (x / 3 + y / 2) % 2 == 0 { 255 } else { 0 }; // a busy text-like block, same place in both frames
                }
            }
        };
        let (mut a, mut b) = (sc.render(H, 0.0, 0.0, 0.0, 6.0, 1), sc.render(H, 8.0, 5.0, 0.0, 6.0, 6));
        stamp(&mut a);
        stamp(&mut b);
        let e = est(&a, &b);
        assert!((e.dx - 8.0 / W as f32 * 100.0).abs() < 0.5 && (e.dy - 5.0 / W as f32 * 100.0).abs() < 0.5, "{e:?}");
        assert_eq!(e.kind, Kind::Moved);
    }

    #[test]
    fn another_scene_or_nothing_to_compare_is_unmatched() {
        let a = Scene::new(6).render(H, 0.0, 0.0, 0.0, 6.0, 1);
        let other = Scene::new(7).render(H, 0.0, 0.0, 0.0, 6.0, 2);
        let e = est(&a, &other);
        assert_eq!(e.kind, Kind::Unmatched, "{e:?}");
        let flat = Gray { w: W, h: H, px: vec![128; W * H] };
        assert_eq!(est(&a, &flat).kind, Kind::Unmatched);
        assert_eq!(est(&flat, &flat).kind, Kind::Unmatched);
        assert!(prepare(&Gray { w: 100, h: 50, px: vec![0; 5000] }).is_none(), "a wrong width is refused");
        let wide = Scene::new(6).render(100, 0.0, 0.0, 0.0, 6.0, 1);
        assert_eq!(est(&a, &wide).kind, Kind::Unmatched, "another format of the picture does not panic");
    }

    #[test]
    fn a_chain_adds_the_steps_and_marks_the_loss() {
        let (s1, s2) = (Scene::new(8), Scene::new(9));
        // days 0..=7: the scene of seed 8 drifts 3 px per step; day 6 and 7 are another scene
        let frame = |d: i64| -> Gray {
            if d >= 6 {
                s2.render(H, (d - 6) as f32 * 3.0, 0.0, 0.0, 6.0, d as u64)
            } else {
                s1.render(H, d as f32 * 3.0, d as f32 * -1.0, 0.0, 6.0, d as u64)
            }
        };
        let days: Vec<i64> = (0..=7).collect();
        let mut loaded = 0;
        let steps = chain(&days, &mut |d| {
            loaded += 1;
            prepare(&frame(d))
        });
        assert_eq!(loaded, 8, "every frame is read once");
        assert_eq!(steps.len(), 7);
        let w = W as f32;
        assert!((steps[4].cum_dx - 15.0 / w * 100.0).abs() < 0.6 && (steps[4].cum_dy + 5.0 / w * 100.0).abs() < 0.6, "{:?}", steps[4]);
        assert!(steps[5].lost && steps[5].est.kind == Kind::Unmatched, "the scene changes between day 5 and 6: {:?}", steps[5]);
        assert_eq!((steps[5].cum_dx, steps[5].cum_dy), (0.0, 0.0), "the sum restarts");
        assert!(!steps[6].lost && (steps[6].cum_dx - 3.0 / w * 100.0).abs() < 0.5, "{:?}", steps[6]);
        // a frame that cannot be loaded is skipped
        let steps = chain(&[0, 1, 2], &mut |d| if d == 1 { None } else { prepare(&frame(d)) });
        assert_eq!((steps.len(), steps[0].day_a, steps[0].day_b), (1, 0, 2));
    }

    #[test]
    fn a_long_epoch_is_sampled_evenly() {
        let days: Vec<i64> = (1000..1600).collect();
        let s = sample_days(&days, CHAIN_MAX);
        assert_eq!(s.len(), CHAIN_MAX);
        assert_eq!((s[0], *s.last().unwrap()), (1000, 1599));
        assert!(s.windows(2).all(|w| w[1] > w[0] && w[1] - w[0] <= 5));
        assert_eq!(sample_days(&days[..40], CHAIN_MAX), days[..40].to_vec());
    }

    #[test]
    fn pairs_across_a_boundary_use_two_frames_on_each_side() {
        let p = boundary_pairs(&[1, 2, 3], &[10, 11, 12]);
        assert_eq!(p, vec![(3, 10), (3, 11), (2, 10), (2, 11)]);
        assert_eq!(boundary_pairs(&[5], &[9]), vec![(5, 9)]);
    }

    #[test]
    fn stored_pairs_come_back_and_the_better_one_wins() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("CREATE TABLE epoch_shift (camera_id INTEGER, day_a INTEGER, day_b INTEGER, dx REAL, dy REAL, rot REAL, score REAL, peak REAL, overlap REAL, kind TEXT, at INTEGER, PRIMARY KEY (camera_id, day_a, day_b));").unwrap();
        let e = |kind, score| ShiftEstimate { dx: 1.0, dy: -2.0, rot_deg: 0.5, score, peak_ratio: 2.0, overlap: 0.9, kind };
        put(&conn, 1, &Stored { day_a: 3, day_b: 10, est: e(Kind::Unmatched, 0.9) }).unwrap();
        put(&conn, 1, &Stored { day_a: 2, day_b: 10, est: e(Kind::Moved, 0.5) }).unwrap();
        put(&conn, 1, &Stored { day_a: 2, day_b: 11, est: e(Kind::Moved, 0.4) }).unwrap();
        let got = get(&conn, 1, 2, 10).unwrap();
        assert_eq!((got.est.kind, got.est.dx, got.est.dy), (Kind::Moved, 1.0, -2.0));
        assert!(get(&conn, 2, 2, 10).is_none());
        let pick = boundary_pick(&conn, 1, &[1, 2, 3], &[10, 11]).unwrap();
        assert_eq!((pick.day_a, pick.day_b), (2, 10), "a confident answer beats an unmatched one with a higher score");
        let j = json_of(&pick, false);
        assert_eq!((j["kind"].as_str(), j["temporary"].as_bool()), (Some("moved"), Some(false)));
        assert_eq!(json_of(&Stored { day_a: 1, day_b: 2, est: e(Kind::Same, 0.8) }, false)["temporary"], true);
        assert_eq!(json_of(&Stored { day_a: 1, day_b: 2, est: e(Kind::Same, 0.8) }, true)["temporary"], false, "infrared frames prove nothing");
    }
}
