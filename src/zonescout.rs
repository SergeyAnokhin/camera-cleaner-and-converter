//! "Разведка зон" (zone scouting): evidence for drawing zones, collected from many clips of an epoch instead of one frame.
//!
//! For every epoch (by default the ones without zones) the stage takes up to 18 daytime clips (8..17 h, over 60 KiB):
//! 12 at random, one from each of 12 equal slices of the epoch's time (a fixed seed, so a stopped run continues with the
//! same clips), and the 6 biggest ones. Each clip is decoded by ffmpeg (the first 20 s, 3 frames a second, 320x180 grey).
//! Movement is the difference of neighbouring frames after a high-pass filter (blur 1.2 minus blur 7: slow light, shadows
//! and exposure drift go away, moving edges stay), threshold 9; a pair in which more than half of the frame changed is a
//! flash or an infrared switch and is skipped.
//!
//! * `P`: the share of the pairs in which a pixel moved. A pixel with `P >= 0.15` "moved a lot in this clip"; the share of
//!   the clips where it did, smoothed (sigma 2.5), `>= 0.22` is **permanent noise** (leaves, glare, a time stamp).
//! * blocks: the moving pixels, opened (3x3), grown (9x9) and cut into components of 0.6 .. 50 % of the frame; the share
//!   of the clips in which a pixel lay in a block, smoothed, `>= 0.14` is **where something walks**; the footprints (bottom
//!   centre of the boxes) of moving people and animals the detector found in the epoch's time add to it (when there are
//!   at least 12). Noise is taken out, specks under 0.3 % of the frame are dropped. The corners (time stamp, logo) are
//!   noise always.
//! * the background: the median of up to 15 day frames of the epoch, people disappear from it.
//!
//! What is stored (resumable: after every clip): `scout_clips` (the map "where it moved" of each clip, for `alarm.rs`, and
//! the bit masks the evidence is built from) and `zone_evidence` (noise and walk masks 160x90); the pictures (background,
//! heat of noise, heat of walking, overlay) go to `cache/zones/<epoch id>/`. The share is read only; nothing is deleted.

use crate::config::Config;
use crate::motion::{AnErr, GH, GW};
use crate::stage::{share_alive, wait_for_share, StageJob, Unit};
use crate::{alarm, analysis, db, epochs, exchange, grid, mp4fix, sys, zones_api};
use rusqlite::{params, Connection};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

pub const FW: usize = 320;
pub const FH: usize = 180;
pub const NP: usize = FW * FH;
const CLIP_SECS: &str = "20";
const FPS: usize = 3;
/// Clips per epoch: random ones (one from each slice of the epoch's time) and the biggest ones.
pub const N_RANDOM: usize = 12;
pub const N_BIG: usize = 6;
const MIN_SIZE: i64 = 60 * 1024;
const DAY_FROM_HOUR: i64 = 8;
const DAY_TO_HOUR: i64 = 17;
const HP_SMALL: f32 = 1.2;
const HP_BIG: f32 = 7.0;
const DIFF_THR: f32 = 9.0;
const FLASH_FRAC: f32 = 0.5;
const MIN_PAIRS: u32 = 3;
const PC_MIN: f32 = 0.15;
const BLOCK_MIN: f32 = 0.006;
const BLOCK_MAX: f32 = 0.5;
const CELL: usize = FW / GW;
/// A 10x10 cell "moved" in a pair when this share of its pixels did.
const CELL_HIT: f32 = 0.2;
const NOISE_SIGMA: f32 = 2.5;
const NOISE_THR: f32 = 0.22;
const WALK_SIGMA: f32 = 2.5;
const WALK_THR: f32 = 0.14;
const YOLO_MIN_POINTS: usize = 12;
const YOLO_SIGMA: f32 = 6.0;
const YOLO_REL: f32 = 0.2;
const SPECK: f32 = 0.003;
/// Fewer clips than this give no evidence.
pub const MIN_CLIPS_USED: usize = 3;
/// A forecast before the first run: seconds per epoch with two workers.
pub const DEFAULT_EPOCH_SECS: f64 = 20.0;
const ATTEMPTS: u32 = 3;

// ---------------------------------------------------------------- small image maths

fn kernel(sigma: f32) -> Vec<f32> {
    let r = (3.0 * sigma).ceil() as i32;
    let mut k: Vec<f32> = (-r..=r).map(|i| (-((i * i) as f32) / (2.0 * sigma * sigma)).exp()).collect();
    let s: f32 = k.iter().sum();
    k.iter_mut().for_each(|v| *v /= s);
    k
}

/// Gaussian blur (separable, edges replicated).
pub fn blur(src: &[f32], w: usize, h: usize, sigma: f32) -> Vec<f32> {
    let k = kernel(sigma);
    let r = k.len() / 2;
    let mut tmp = vec![0f32; w * h];
    let mut pad = vec![0f32; w + 2 * r];
    for y in 0..h {
        let row = &src[y * w..(y + 1) * w];
        pad[..r].fill(row[0]);
        pad[r..r + w].copy_from_slice(row);
        pad[r + w..].fill(row[w - 1]);
        let t = &mut tmp[y * w..(y + 1) * w];
        for (x, o) in t.iter_mut().enumerate() {
            *o = pad[x..x + k.len()].iter().zip(&k).map(|(a, b)| a * b).sum();
        }
    }
    let mut out = vec![0f32; w * h];
    for y in 0..h {
        let o = &mut out[y * w..(y + 1) * w];
        for (j, &kv) in k.iter().enumerate() {
            let yy = (y as isize + j as isize - r as isize).clamp(0, h as isize - 1) as usize;
            let t = &tmp[yy * w..(yy + 1) * w];
            for x in 0..w {
                o[x] += kv * t[x];
            }
        }
    }
    out
}

fn highpass(gray: &[u8]) -> Vec<f32> {
    let f: Vec<f32> = gray.iter().map(|&v| v as f32).collect();
    let (a, b) = (blur(&f, FW, FH, HP_SMALL), blur(&f, FW, FH, HP_BIG));
    a.iter().zip(&b).map(|(x, y)| x - y).collect()
}

/// 3x3 box minimum (pixels outside the picture are ignored) then maximum: removes specks smaller than 3x3.
fn open3(m: &[bool], w: usize, h: usize) -> Vec<bool> {
    let pass = |src: &[bool], and: bool| -> Vec<bool> {
        let mut t = vec![false; w * h];
        for y in 0..h {
            for x in 0..w {
                let (x0, x1) = (x.saturating_sub(1), (x + 1).min(w - 1));
                t[y * w + x] = if and { (x0..=x1).all(|xx| src[y * w + xx]) } else { (x0..=x1).any(|xx| src[y * w + xx]) };
            }
        }
        let mut o = vec![false; w * h];
        for y in 0..h {
            let (y0, y1) = (y.saturating_sub(1), (y + 1).min(h - 1));
            for x in 0..w {
                o[y * w + x] = if and { (y0..=y1).all(|yy| t[yy * w + x]) } else { (y0..=y1).any(|yy| t[yy * w + x]) };
            }
        }
        o
    };
    pass(&pass(m, true), false)
}

/// Grows every set pixel into a disc of radius `r` (roughly the ellipse structuring element of the same size).
fn dilate_disk(m: &[bool], w: usize, h: usize, r: i32) -> Vec<bool> {
    let mut out = vec![false; w * h];
    let offs: Vec<(i32, i32)> = (-r..=r).flat_map(|dy| (-r..=r).map(move |dx| (dx, dy))).filter(|(dx, dy)| dx * dx + dy * dy <= r * r + r).collect();
    for (i, _) in m.iter().enumerate().filter(|(_, &v)| v) {
        let (x, y) = ((i % w) as i32, (i / w) as i32);
        for &(dx, dy) in &offs {
            let (xx, yy) = (x + dx, y + dy);
            if xx >= 0 && yy >= 0 && (xx as usize) < w && (yy as usize) < h {
                out[yy as usize * w + xx as usize] = true;
            }
        }
    }
    out
}

/// 8-connected components of the set pixels; `f(pixels)` is called for each.
fn components(m: &[bool], w: usize, h: usize, mut f: impl FnMut(&[usize])) {
    let mut seen = vec![false; w * h];
    let (mut stack, mut comp) = (Vec::new(), Vec::new());
    for s in 0..w * h {
        if !m[s] || seen[s] {
            continue;
        }
        seen[s] = true;
        stack.push(s);
        comp.clear();
        while let Some(c) = stack.pop() {
            comp.push(c);
            let (x, y) = ((c % w) as isize, (c / w) as isize);
            for dy in -1..=1isize {
                for dx in -1..=1isize {
                    let (xx, yy) = (x + dx, y + dy);
                    if xx < 0 || yy < 0 || xx >= w as isize || yy >= h as isize {
                        continue;
                    }
                    let n = yy as usize * w + xx as usize;
                    if m[n] && !seen[n] {
                        seen[n] = true;
                        stack.push(n);
                    }
                }
            }
        }
        f(&comp);
    }
}

/// The corners of the frame (a time stamp, a logo): noise always.
pub fn corners() -> Vec<bool> {
    (0..NP)
        .map(|i| {
            let (fx, fy) = (((i % FW) as f64 + 0.5) / FW as f64, ((i / FW) as f64 + 0.5) / FH as f64);
            alarm::in_corner(fx, fy)
        })
        .collect()
}

// ---------------------------------------------------------------- one clip

/// What one clip leaves behind.
#[derive(Clone, Debug)]
pub struct ClipMaps {
    /// Pairs of frames that counted (flashes left out).
    pub pairs: u32,
    /// The pixel moved in at least 15 % of the pairs (320x180).
    pub pc: Vec<bool>,
    /// The pixel lay in a moving block at some moment (320x180).
    pub bb: Vec<bool>,
    /// 32x18: how often a cell moved, 0..255 of the pairs.
    pub map: Vec<u8>,
}

/// Movement in a list of grey 320x180 frames. `None` when fewer than three pairs counted.
pub fn analyse(frames: &[Vec<u8>]) -> Option<ClipMaps> {
    if frames.len() < 4 || frames.iter().any(|f| f.len() != NP) {
        return None;
    }
    let hp: Vec<Vec<f32>> = frames.iter().map(|f| highpass(f)).collect();
    let mut p = vec![0u16; NP];
    let mut bb = vec![false; NP];
    let mut hits = vec![0u16; GW * GH];
    let mut pairs = 0u32;
    for t in 1..hp.len() {
        let m: Vec<bool> = hp[t].iter().zip(&hp[t - 1]).map(|(a, b)| (a - b).abs() > DIFF_THR).collect();
        let n = m.iter().filter(|&&v| v).count();
        if n as f32 / NP as f32 > FLASH_FRAC {
            continue;
        }
        pairs += 1;
        for (c, &v) in p.iter_mut().zip(&m) {
            *c += v as u16;
        }
        if n < 12 {
            continue;
        }
        let open = open3(&m, FW, FH);
        // cells that moved in this pair
        let need = (CELL_HIT * (CELL * CELL) as f32).ceil() as usize;
        for cy in 0..GH {
            for cx in 0..GW {
                let c = (0..CELL).map(|dy| (0..CELL).filter(|&dx| open[(cy * CELL + dy) * FW + cx * CELL + dx]).count()).sum::<usize>();
                if c >= need {
                    hits[cy * GW + cx] += 1;
                }
            }
        }
        // blocks: grown openings cut into components of a sensible size
        let grown = dilate_disk(&open, FW, FH, 4);
        let (lo, hi) = ((BLOCK_MIN * NP as f32) as usize, (BLOCK_MAX * NP as f32) as usize);
        components(&grown, FW, FH, |c| {
            if c.len() >= lo && c.len() <= hi {
                c.iter().for_each(|&i| bb[i] = true);
            }
        });
    }
    if pairs < MIN_PAIRS {
        return None;
    }
    let pc = p.iter().map(|&c| c as f32 / pairs as f32 >= PC_MIN).collect();
    let map = hits.iter().map(|&h| ((h as u32 * 255) / pairs).min(255) as u8).collect();
    Some(ClipMaps { pairs, pc, bb, map })
}

fn pack(bits: &[bool]) -> Vec<u8> {
    bits.chunks(8).map(|c| c.iter().enumerate().fold(0u8, |a, (i, &b)| a | ((b as u8) << i))).collect()
}

fn unpack(bytes: &[u8], n: usize) -> Option<Vec<bool>> {
    if bytes.len() * 8 < n {
        return None;
    }
    Some((0..n).map(|i| (bytes[i / 8] >> (i % 8)) & 1 == 1).collect())
}

/// The first 20 s of a clip as grey 320x180 frames, 3 a second. A clip with the camera's empty second track is read from
/// a repaired temporary copy (see `mp4fix`).
pub fn decode_clip(ffmpeg: &str, clip: &Path, cancel: &dyn Fn() -> bool) -> Result<Vec<Vec<u8>>, AnErr> {
    mp4fix::with_repair(clip, |c| {
        let mut args: Vec<String> = ["-nostdin", "-nostats", "-v", "error", "-threads", "2", "-t", CLIP_SECS, "-i"].iter().map(|s| s.to_string()).collect();
        args.push(c.display().to_string());
        args.extend(["-an", "-sn", "-vf", &format!("fps={FPS},scale={FW}:{FH}:flags=area,format=gray"), "-f", "rawvideo", "-pix_fmt", "gray", "pipe:1"].iter().map(|s| s.to_string()));
        let (bytes, _ok, tail) = grid::run(ffmpeg, &args, None, Duration::from_secs(120), cancel)?;
        if bytes.len() < NP * 4 {
            return Err(AnErr::Failed(if tail.is_empty() { "ffmpeg не вернул кадров".into() } else { tail }));
        }
        Ok(bytes.chunks_exact(NP).map(<[u8]>::to_vec).collect())
    })
}

// ---------------------------------------------------------------- the evidence of an epoch

pub struct ClipBits {
    pub pc: Vec<bool>,
    pub bb: Vec<bool>,
}

#[derive(Debug)]
pub struct Evidence {
    pub used: usize,
    pub yolo_points: usize,
    /// The footprints were enough (>= 12) and went into the walk map.
    pub yolo_used: bool,
    pub noise: Vec<bool>,
    pub walk: Vec<bool>,
    /// Share of the clips in which a pixel moved a lot.
    pub pcount: Vec<f32>,
    pub bcount: Vec<f32>,
    /// Footprints drawn as discs.
    pub footprints: Vec<f32>,
}

/// Noise and walk maps from the clips' masks and the detector's footprints (bottom centre of the boxes, 0..1).
pub fn build_evidence(clips: &[ClipBits], yolo: &[(f32, f32)]) -> Option<Evidence> {
    let used = clips.len();
    if used < MIN_CLIPS_USED || clips.iter().any(|c| c.pc.len() != NP || c.bb.len() != NP) {
        return None;
    }
    let mut pcount = vec![0f32; NP];
    let mut bcount = vec![0f32; NP];
    for c in clips {
        for i in 0..NP {
            pcount[i] += c.pc[i] as u8 as f32;
            bcount[i] += c.bb[i] as u8 as f32;
        }
    }
    pcount.iter_mut().for_each(|v| *v /= used as f32);
    bcount.iter_mut().for_each(|v| *v /= used as f32);
    let corner = corners();
    let noise0: Vec<bool> = blur(&pcount, FW, FH, NOISE_SIGMA).iter().map(|&v| v >= NOISE_THR).collect();
    let mut noise = open3(&noise0, FW, FH);
    noise.iter_mut().zip(&corner).for_each(|(n, &c)| *n |= c);
    let near_noise = dilate_disk(&noise, FW, FH, 3);
    // footprints of moving people and animals
    let mut foot = vec![0f32; NP];
    for &(x, y) in yolo {
        let (cx, cy) = ((x.clamp(0.0, 1.0) * (FW - 1) as f32) as i32, (y.clamp(0.0, 0.999) * (FH - 1) as f32) as i32);
        for dy in -7..=7i32 {
            for dx in -7..=7i32 {
                let (xx, yy) = (cx + dx, cy + dy);
                if dx * dx + dy * dy <= 49 && xx >= 0 && yy >= 0 && (xx as usize) < FW && (yy as usize) < FH {
                    foot[yy as usize * FW + xx as usize] = 1.0;
                }
            }
        }
    }
    let yolo_used = yolo.len() >= YOLO_MIN_POINTS;
    let ywalk: Vec<bool> = if yolo_used {
        let yd = blur(&foot, FW, FH, YOLO_SIGMA);
        let ymax = yd.iter().copied().fold(0f32, f32::max);
        yd.iter().map(|&v| v >= (YOLO_REL * ymax).max(1e-4)).collect()
    } else {
        vec![false; NP]
    };
    let sb = blur(&bcount, FW, FH, WALK_SIGMA);
    let mut walk0: Vec<bool> = (0..NP).map(|i| (sb[i] >= WALK_THR || ywalk[i]) && !near_noise[i]).collect();
    walk0 = open3(&walk0, FW, FH);
    let mut walk = walk0.clone();
    let speck = (SPECK * NP as f32) as usize;
    components(&walk0, FW, FH, |c| {
        if c.len() < speck {
            c.iter().for_each(|&i| walk[i] = false);
        }
    });
    Some(Evidence { used, yolo_points: yolo.len(), yolo_used, noise, walk, pcount, bcount, footprints: foot })
}

/// 320x180 -> 160x90, a pixel is set when any of its four is.
fn down2(m: &[bool]) -> Vec<u8> {
    let (w, h) = (FW / 2, FH / 2);
    (0..w * h)
        .map(|i| {
            let (x, y) = (i % w, i / w);
            let any = [(0, 0), (1, 0), (0, 1), (1, 1)].iter().any(|&(dx, dy)| m[(y * 2 + dy) * FW + x * 2 + dx]);
            if any {
                255
            } else {
                0
            }
        })
        .collect()
}

fn share_of(m: &[u8]) -> f64 {
    if m.is_empty() {
        0.0
    } else {
        m.iter().filter(|&&v| v > 127).count() as f64 / m.len() as f64
    }
}

/// Share of a 160x90 mask that lies outside the four corners (which are noise by rule and would hide the measured noise).
fn share_outside_corners(m: &[u8]) -> f64 {
    let (w, h) = (FW / 2, FH / 2);
    if m.len() != w * h {
        return 0.0;
    }
    let n = (0..w * h).filter(|&i| m[i] > 127 && !alarm::in_corner(((i % w) as f64 + 0.5) / w as f64, ((i / w) as f64 + 0.5) / h as f64)).count();
    n as f64 / m.len() as f64
}

// ---------------------------------------------------------------- epochs and clips

#[derive(Clone, Debug)]
pub struct ScoutEpoch {
    pub id: i64,
    pub camera_id: i64,
    pub camera: String,
    pub label: String,
    pub role: String,
    /// The days of the epoch: `from` (may be i64::MIN for the first epoch), `to` exclusive (may be i64::MAX).
    pub from: i64,
    pub to: i64,
    pub start_day: i64,
}

impl ScoutEpoch {
    /// The span the evidence is about; a changed boundary makes the evidence stale.
    pub fn window(&self) -> String {
        format!("{}..{}", self.start_day, if self.to == i64::MAX { 0 } else { self.to })
    }
    fn ts_range(&self) -> (i64, i64) {
        (self.from.saturating_mul(86_400), self.to.saturating_mul(86_400))
    }
}

pub fn load_epoch(conn: &Connection, id: i64) -> Result<ScoutEpoch, String> {
    let (cam, camera, name, role, start): (i64, String, String, String, i64) = conn
        .query_row("SELECT e.camera_id, c.name, e.name, e.role, e.start_day FROM epochs e JOIN cameras c ON c.id=e.camera_id WHERE e.id=?1", [id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)))
        .map_err(|_| "эпоха не найдена".to_string())?;
    let (camera_id, from, to) = zones_api::epoch_range(conn, id)?;
    debug_assert_eq!(cam, camera_id);
    let label = format!("{camera} · {}", if name.is_empty() { format!("эпоха {}", exchange::day_iso(start)) } else { name });
    Ok(ScoutEpoch { id, camera_id, camera, label, role, from, to, start_day: start })
}

/// Epochs to scout: the given ones, or (none given) every epoch of a camera with video that has no zones yet and a role
/// that has anything to do with them (not `blocked` / `test`).
pub fn list_epochs(conn: &Connection, only: Option<&[i64]>) -> Result<Vec<ScoutEpoch>, String> {
    let ids: Vec<i64> = match only {
        Some(ids) => ids.to_vec(),
        None => {
            let mut st = conn
                .prepare("SELECT e.id FROM epochs e JOIN cameras c ON c.id=e.camera_id WHERE c.files>0 AND e.zones IN ('[]','') AND e.role NOT IN ('blocked','test') ORDER BY c.name, e.start_day")
                .map_err(|e| e.to_string())?;
            let rows = st.query_map([], |r| r.get(0)).map_err(|e| e.to_string())?;
            rows.flatten().collect()
        }
    };
    ids.into_iter().map(|id| load_epoch(conn, id)).collect()
}

/// A clip chosen for scouting.
#[derive(Clone, Debug, PartialEq)]
pub struct Pick {
    pub path: String,
    pub ts: i64,
    pub size: i64,
}

struct Rng(u64);

impl Rng {
    /// SplitMix64: small, fast, the same on every machine.
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }
}

/// The video files of the camera in the epoch's time, daytime hours, not small, not in the quarantine.
const PRED: &str = "camera_id=?1 AND missing=0 AND ts>=?2 AND ts<?3 AND size>?4 AND (ts/3600)%24 BETWEEN ?5 AND ?6
    AND path NOT LIKE '\\_camclean%' ESCAPE '\\' AND (path LIKE '%.mp4' OR path LIKE '%.mkv' OR path LIKE '%.avi' OR path LIKE '%.mov')";

/// The clips of an epoch: up to 12 random ones (one from each slice of the time) and the 6 biggest. The same epoch gives the same clips.
pub fn pick_clips(conn: &Connection, e: &ScoutEpoch) -> Result<Vec<Pick>, String> {
    let (t0, t1) = e.ts_range();
    let base = [e.camera_id, t0, t1, MIN_SIZE, DAY_FROM_HOUR, DAY_TO_HOUR];
    let (lo, hi): (Option<i64>, Option<i64>) = conn
        .query_row(&format!("SELECT min(ts), max(ts) FROM files WHERE {PRED}"), params![base[0], base[1], base[2], base[3], base[4], base[5]], |r| Ok((r.get(0)?, r.get(1)?)))
        .map_err(|x| x.to_string())?;
    let (Some(lo), Some(hi)) = (lo, hi) else { return Ok(Vec::new()) };
    let mut rng = Rng((e.id as u64).wrapping_mul(0x2545_F491_4F6C_DD1D) ^ 0xC0FF_EE15_5EED);
    let mut out: Vec<Pick> = Vec::new();
    let row = |r: &rusqlite::Row| Ok(Pick { path: r.get(0)?, ts: r.get(1)?, size: r.get(2)? });
    let span = (hi - lo + 1) as i128;
    for k in 0..N_RANDOM as i128 {
        let (a, b) = (lo + (span * k / N_RANDOM as i128) as i64, lo + (span * (k + 1) / N_RANDOM as i128) as i64);
        let (a, b) = (a, if k + 1 == N_RANDOM as i128 { hi + 1 } else { b });
        let n: i64 = conn
            .query_row(&format!("SELECT count(*) FROM files WHERE {PRED} AND ts>=?7 AND ts<?8"), params![base[0], base[1], base[2], base[3], base[4], base[5], a, b], |r| r.get(0))
            .map_err(|x| x.to_string())?;
        if n == 0 {
            continue;
        }
        let off = (rng.next() % n as u64) as i64;
        let p = conn
            .query_row(&format!("SELECT path, ts, size FROM files WHERE {PRED} AND ts>=?7 AND ts<?8 ORDER BY ts, path LIMIT 1 OFFSET ?9"), params![base[0], base[1], base[2], base[3], base[4], base[5], a, b, off], row)
            .map_err(|x| x.to_string())?;
        out.push(p);
    }
    // the biggest: a clip with a lot in it. Sixty of them are shuffled so the choice is not always the same six days.
    let mut st = conn.prepare(&format!("SELECT path, ts, size FROM files WHERE {PRED} ORDER BY size DESC, path LIMIT 60")).map_err(|x| x.to_string())?;
    let mut big: Vec<Pick> = st.query_map(params![base[0], base[1], base[2], base[3], base[4], base[5]], row).map_err(|x| x.to_string())?.flatten().collect();
    for i in (1..big.len()).rev() {
        big.swap(i, (rng.next() % (i as u64 + 1)) as usize);
    }
    let want = out.len().max(N_RANDOM.min(out.len())) + N_BIG;
    for b in big {
        if out.len() >= want.max(N_BIG) && out.len() >= N_RANDOM + N_BIG {
            break;
        }
        if out.len() >= N_RANDOM + N_BIG {
            break;
        }
        if !out.iter().any(|o| o.path == b.path) {
            out.push(b);
        }
    }
    out.truncate(N_RANDOM + N_BIG);
    Ok(out)
}

// ---------------------------------------------------------------- the database

fn save_clip(conn: &Connection, e: &ScoutEpoch, p: &Pick, maps: Option<&ClipMaps>) -> rusqlite::Result<()> {
    match maps {
        Some(m) => conn.execute(
            "INSERT OR REPLACE INTO scout_clips(epoch_id,path,ts,state,pairs,map,pc,bb,at) VALUES(?1,?2,?3,1,?4,?5,?6,?7,?8)",
            params![e.id, p.path, p.ts, m.pairs, m.map, pack(&m.pc), pack(&m.bb), db::now()],
        ),
        None => conn.execute("INSERT OR REPLACE INTO scout_clips(epoch_id,path,ts,state,pairs,at) VALUES(?1,?2,?3,2,0,?4)", params![e.id, p.path, p.ts, db::now()]),
    }
    .map(|_| ())
}

fn done_paths(conn: &Connection, epoch_id: i64) -> std::collections::HashSet<String> {
    conn.prepare("SELECT path FROM scout_clips WHERE epoch_id=?1")
        .and_then(|mut st| st.query_map([epoch_id], |r| r.get::<_, String>(0))?.collect())
        .unwrap_or_default()
}

fn load_bits(conn: &Connection, epoch_id: i64) -> Vec<ClipBits> {
    let Ok(mut st) = conn.prepare("SELECT pc, bb FROM scout_clips WHERE epoch_id=?1 AND state=1 AND pc IS NOT NULL AND bb IS NOT NULL ORDER BY ts") else { return Vec::new() };
    let rows = st.query_map([epoch_id], |r| Ok((r.get::<_, Vec<u8>>(0)?, r.get::<_, Vec<u8>>(1)?)));
    match rows {
        Ok(rows) => rows.flatten().filter_map(|(a, b)| Some(ClipBits { pc: unpack(&a, NP)?, bb: unpack(&b, NP)? })).collect(),
        Err(_) => Vec::new(),
    }
}

/// Footprints (bottom centre) of moving people and animals the detector found in the epoch's time.
fn yolo_footprints(conn: &Connection, e: &ScoutEpoch) -> Vec<(f32, f32)> {
    let (t0, t1) = e.ts_range();
    let Ok(mut st) = conn.prepare(
        "SELECT x.x0, x.x1, x.y1 FROM detections x JOIN detect t ON t.id=x.detect_id
         WHERE t.camera_id=?1 AND t.ts>=?2 AND t.ts<?3 AND x.conf>=0.5 AND (x.counted=1 OR x.moving>=0.15) AND x.cls IN ('person','cat','dog','bird') LIMIT 20000",
    ) else {
        return Vec::new();
    };
    let rows = st.query_map(params![e.camera_id, t0, t1], |r| Ok((((r.get::<_, f64>(0)? + r.get::<_, f64>(1)?) / 2.0) as f32, r.get::<_, f64>(2)? as f32)));
    rows.map(|r| r.flatten().collect()).unwrap_or_default()
}

/// Builds the evidence from the stored clips and writes it (the masks; the pictures are `write_images`).
pub fn rebuild_evidence(conn: &Connection, e: &ScoutEpoch) -> Result<Evidence, String> {
    let bits = load_bits(conn, e.id);
    if bits.len() < MIN_CLIPS_USED {
        return Err(format!("прочитано клипов {} из нужных {MIN_CLIPS_USED}: улик нет", bits.len()));
    }
    let ev = build_evidence(&bits, &yolo_footprints(conn, e)).ok_or("улики не собрались")?;
    conn.execute("DELETE FROM zone_evidence WHERE epoch_id=?1", [e.id]).map_err(|x| x.to_string())?;
    conn.execute(
        "INSERT INTO zone_evidence(epoch_id,window,noise,walk,clips_used,yolo_points,at) VALUES(?1,?2,?3,?4,?5,?6,?7)",
        params![e.id, e.window(), down2(&ev.noise), down2(&ev.walk), ev.used as i64, ev.yolo_points as i64, db::now()],
    )
    .map_err(|x| x.to_string())?;
    Ok(ev)
}

pub fn dir_of(cfg: &Config, epoch_id: i64) -> PathBuf {
    Path::new(&cfg.storage.cache).join("zones").join(epoch_id.to_string())
}

/// The four pictures of the evidence a package and the epoch screen show.
pub const IMAGES: [&str; 4] = ["bg.jpg", "noise.png", "walk.png", "overlay.jpg"];

// ---------------------------------------------------------------- pictures

const HEAT: [[f32; 3]; 5] = [[0.0, 0.0, 4.0], [87.0, 16.0, 110.0], [188.0, 55.0, 84.0], [249.0, 142.0, 9.0], [252.0, 255.0, 164.0]];

fn heat_colour(t: f32) -> [f32; 3] {
    let x = t.clamp(0.0, 1.0) * (HEAT.len() - 1) as f32;
    let i = (x as usize).min(HEAT.len() - 2);
    let f = x - i as f32;
    [0, 1, 2].map(|c| HEAT[i][c] * (1.0 - f) + HEAT[i + 1][c] * f)
}

/// A map (320x180 floats) as a heat picture laid over `base` (RGB, `w` x `h`).
fn heat_picture(v: &[f32], base: &[u8], w: usize, h: usize) -> Vec<u8> {
    let max = v.iter().copied().fold(1e-6f32, f32::max);
    let mut out = vec![0u8; w * h * 3];
    for y in 0..h {
        for x in 0..w {
            let t = v[(y * FH / h) * FW + x * FW / w] / max;
            let c = heat_colour(t);
            for k in 0..3 {
                out[(y * w + x) * 3 + k] = (0.35 * base[(y * w + x) * 3 + k] as f32 + 0.65 * c[k]).min(255.0) as u8;
            }
        }
    }
    out
}

fn overlay_picture(base: &[u8], w: usize, h: usize, noise: &[bool], walk: &[bool]) -> Vec<u8> {
    let at = |m: &[bool], x: usize, y: usize| m[(y.min(h - 1) * FH / h) * FW + x.min(w - 1) * FW / w];
    let mut out = base.to_vec();
    for (m, col) in [(noise, [255.0f32, 60.0, 60.0]), (walk, [80.0, 230.0, 90.0])] {
        for y in 0..h {
            for x in 0..w {
                if !at(m, x, y) {
                    continue;
                }
                let edge = x == 0 || y == 0 || x + 1 == w || y + 1 == h || !at(m, x - 1, y) || !at(m, x + 1, y) || !at(m, x, y - 1) || !at(m, x, y + 1);
                for k in 0..3 {
                    let i = (y * w + x) * 3 + k;
                    out[i] = if edge { col[k] as u8 } else { (0.45 * out[i] as f32 + 0.55 * col[k]) as u8 };
                }
            }
        }
    }
    out
}

/// The median of up to 15 day frames of the epoch: people who walk through the frames disappear. `(rgb, w, h)`.
fn background(conn: &Connection, cfg: &Config, e: &ScoutEpoch) -> Option<(Vec<u8>, usize, usize)> {
    let (days, cam) = zones_api::frame_days(conn, e.id).ok()?;
    if days.is_empty() {
        return None;
    }
    let n = days.len().min(15);
    let picks: Vec<i64> = (0..n).map(|k| days[if n == 1 { 0 } else { k * (days.len() - 1) / (n - 1) }]).collect();
    let mut frames: Vec<Vec<u8>> = Vec::new();
    let mut size: Option<(usize, usize)> = None;
    for d in picks {
        let Ok((rgb, h)) = grid::decode_jpeg(&cfg.tools.ffmpeg, &epochs::frame_path(cfg, cam, d), 480) else { continue };
        if *size.get_or_insert((480, h)) == (480, h) {
            frames.push(rgb);
        }
    }
    let (w, h) = size?;
    if frames.is_empty() {
        return None;
    }
    let mut out = vec![0u8; w * h * 3];
    let mut col = Vec::with_capacity(frames.len());
    for (i, o) in out.iter_mut().enumerate() {
        col.clear();
        col.extend(frames.iter().map(|f| f[i]));
        col.sort_unstable();
        *o = col[col.len() / 2];
    }
    Some((out, w, h))
}

/// Writes `bg.jpg`, `noise.png`, `walk.png`, `overlay.jpg` to `cache/zones/<epoch id>/`. `Err`: why there are no pictures.
pub fn write_images(conn: &Connection, cfg: &Config, e: &ScoutEpoch, ev: &Evidence) -> Result<(), String> {
    let (bg, w, h) = background(conn, cfg, e).ok_or("нет кадров эпохи для фона: запустите этап «Эпохи»")?;
    let dir = dir_of(cfg, e.id);
    std::fs::create_dir_all(&dir).map_err(|x| format!("не создать папку {}: {x}", dir.display()))?;
    let ff = &cfg.tools.ffmpeg;
    let put = |name: &str, bytes: Vec<u8>| std::fs::write(dir.join(name), bytes).map_err(|x| format!("не записать {name}: {x}"));
    put("bg.jpg", grid::encode_jpeg(ff, &bg, w, h)?)?;
    let noise_heat = heat_picture(&blur(&ev.pcount, FW, FH, 1.5), &bg, w, h);
    put("noise.png", grid::encode_png(ff, &noise_heat, w, h)?)?;
    let walk_src: Vec<f32> = blur(&ev.bcount.iter().zip(&ev.footprints).map(|(b, y)| b + if ev.yolo_used { y * 0.5 } else { 0.0 }).collect::<Vec<_>>(), FW, FH, 1.5);
    let walk_heat = heat_picture(&walk_src, &bg, w, h);
    put("walk.png", grid::encode_png(ff, &walk_heat, w, h)?)?;
    put("overlay.jpg", grid::encode_jpeg(ff, &overlay_picture(&bg, w, h, &ev.noise, &ev.walk), w, h)?)?;
    Ok(())
}

// ---------------------------------------------------------------- what the screens and the package read

/// The numbers of the evidence of an epoch (`None` = never scouted). `stale`: the epoch's span changed since.
pub fn evidence_info(conn: &Connection, e: &ScoutEpoch) -> Option<Value> {
    let (window, noise, walk, used, yolo, at): (String, Vec<u8>, Vec<u8>, i64, i64, i64) = conn
        .query_row("SELECT window, noise, walk, clips_used, yolo_points, at FROM zone_evidence WHERE epoch_id=?1", [e.id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)))
        .ok()?;
    let round = |v: f64| (v * 1000.0).round() / 1000.0;
    Some(json!({ "clips_used": used, "yolo_points": yolo, "yolo_used": yolo as usize >= YOLO_MIN_POINTS, "noise_share": round(share_outside_corners(&noise)), "walk_share": round(share_of(&walk)), "at": at, "stale": window != e.window() }))
}

/// The pictures of the epoch, in the order of `IMAGES`, when all four exist.
pub fn evidence_files(cfg: &Config, epoch_id: i64) -> Option<Vec<PathBuf>> {
    let dir = dir_of(cfg, epoch_id);
    let list: Vec<PathBuf> = IMAGES.iter().map(|n| dir.join(n)).collect();
    list.iter().all(|p| p.is_file()).then_some(list)
}

/// The list for the "Этапы" card: per epoch what is done and what the alarms say.
pub fn overview(conn: &Connection, cfg: &Config) -> Result<Value, String> {
    let secs = db::kv_get(conn, "zonescout_epoch_secs").and_then(|s| s.parse::<f64>().ok()).filter(|v| *v > 0.0).unwrap_or(DEFAULT_EPOCH_SECS);
    let mut out = Vec::new();
    let mut st = conn
        .prepare("SELECT e.id FROM epochs e JOIN cameras c ON c.id=e.camera_id WHERE c.files>0 ORDER BY c.name, e.start_day")
        .map_err(|x| x.to_string())?;
    let ids: Vec<i64> = st.query_map([], |r| r.get(0)).map_err(|x| x.to_string())?.flatten().collect();
    for id in ids {
        let Ok(e) = load_epoch(conn, id) else { continue };
        let zones: String = conn.query_row("SELECT zones FROM epochs WHERE id=?1", [id], |r| r.get(0)).unwrap_or_default();
        let zones_n = serde_json::from_str::<Value>(&zones).ok().and_then(|v| v.as_array().map(Vec::len)).unwrap_or(0);
        let clips: i64 = conn.query_row("SELECT count(*) FROM scout_clips WHERE epoch_id=?1 AND state=1", [id], |r| r.get(0)).unwrap_or(0);
        let evidence = evidence_info(conn, &e);
        out.push(json!({
            "id": id, "camera": e.camera, "label": e.label, "role": e.role, "start": e.start_day, "zones": zones_n, "clips": clips,
            "evidence": evidence, "pictures": evidence_files(cfg, id).is_some(), "alarm": alarm::summary(conn, id, None),
            "default": zones_n == 0 && !matches!(e.role.as_str(), "blocked" | "test"),
        }));
    }
    Ok(json!({ "epochs": out, "epoch_secs": secs, "clips_per_epoch": N_RANDOM + N_BIG }))
}

// ---------------------------------------------------------------- the stage

pub fn start_scout(job: Arc<StageJob>, cfg: Config, db_path: PathBuf, epoch_ids: Option<Vec<i64>>) -> Result<(), String> {
    analysis::check_ready(&cfg)?;
    let conn = db::open(&db_path).map_err(|e| e.to_string())?;
    let epochs = list_epochs(&conn, epoch_ids.as_deref())?;
    if epochs.is_empty() {
        return Err("Нет эпох для разведки: у всех уже есть зоны. Выберите эпохи сами, если хотите пересобрать улики".into());
    }
    let units: Vec<Unit> = epochs.iter().map(|e| Unit { name: e.label.clone(), id: e.id, state: "queued".into(), ..Default::default() }).collect();
    job.begin("zonescout", cfg.resources.workers.clamp(1, 8), 0, units)?;
    std::thread::spawn(move || {
        if cfg.resources.prevent_sleep {
            sys::keep_awake(true);
        }
        let r = run_scout(&job, &cfg, &db_path, epochs);
        sys::keep_awake(false);
        job.end(r);
    });
    Ok(())
}

/// One clip: decode (waiting for the share when it is gone), analyse, store. `Err` = the clip is unreadable.
fn scout_clip(job: &StageJob, root: &Path, ffmpeg: &str, clip: &Path) -> Result<Option<ClipMaps>, AnErr> {
    let mut failures = 0;
    loop {
        match decode_clip(ffmpeg, clip, &|| job.cancelled()) {
            Ok(frames) => return Ok(analyse(&frames)),
            Err(AnErr::Cancelled) => return Err(AnErr::Cancelled),
            Err(AnErr::Failed(msg)) => {
                if !share_alive(root) {
                    if !wait_for_share(job, root) {
                        return Err(AnErr::Cancelled);
                    }
                    continue;
                }
                failures += 1;
                if failures >= ATTEMPTS || !clip.exists() {
                    return Err(AnErr::Failed(msg));
                }
                std::thread::sleep(Duration::from_secs(2));
            }
        }
    }
}

pub fn run_scout(job: &Arc<StageJob>, cfg: &Config, db_path: &Path, epochs: Vec<ScoutEpoch>) -> Result<(), String> {
    let conn = db::open(db_path).map_err(|e| e.to_string())?;
    let e2s = |x: rusqlite::Error| x.to_string();
    conn.execute("INSERT INTO runs(kind,started,state) VALUES('zonescout',?1,'running')", [db::now()]).map_err(e2s)?;
    let run_id = conn.last_insert_rowid();
    let root = PathBuf::from(&cfg.archive.root);
    // what there is to do, known before the first clip: the forecast and the bar need the totals
    let mut lists: Vec<Vec<Pick>> = Vec::new();
    let (mut total, mut before) = (0u64, 0u64);
    for (ui, e) in epochs.iter().enumerate() {
        let picks = pick_clips(&conn, e)?;
        let done = done_paths(&conn, e.id);
        let todo: Vec<Pick> = picks.iter().filter(|p| !done.contains(&p.path)).cloned().collect();
        let (n, d) = (todo.len() as u64, (picks.len() - todo.len()) as u64);
        total += n;
        before += d;
        job.unit(ui, |u| {
            u.total = picks.len() as u64;
            u.done = d;
            if picks.is_empty() {
                u.state = "done".into();
                u.message = "нет дневных клипов (8–17 ч, больше 60 КиБ)".into();
            }
        });
        lists.push(todo);
    }
    job.add_todo(total);
    job.add_before(before);
    let ffmpeg = cfg.tools.ffmpeg.clone();
    let workers = job.snapshot().workers.max(1);
    let t_start = Instant::now();
    let mut finished = 0usize;
    for (ui, e) in epochs.iter().enumerate() {
        if job.cancelled() {
            break;
        }
        job.unit(ui, |u| u.state = "working".into());
        let list = &lists[ui];
        let next = AtomicUsize::new(0);
        std::thread::scope(|s| {
            for _ in 0..workers.min(list.len().max(1)) {
                s.spawn(|| {
                    let Ok(wconn) = db::open(db_path) else { return };
                    loop {
                        if !job.wait_while_paused(&|| false) {
                            return;
                        }
                        let i = next.fetch_add(1, Ordering::SeqCst);
                        if i >= list.len() || job.cancelled() {
                            return;
                        }
                        let p = &list[i];
                        let t0 = Instant::now();
                        let clip = root.join(&e.camera).join(&p.path);
                        match scout_clip(job, &root, &ffmpeg, &clip) {
                            Err(AnErr::Cancelled) => return,
                            Err(AnErr::Failed(msg)) => {
                                let r = save_clip(&wconn, e, p, None);
                                job.tick(ui, false, Some(format!("{}: {msg}", p.path)));
                                if let Err(x) = r {
                                    job.unit(ui, |u| u.message = format!("база данных: {x}"));
                                }
                            }
                            Ok(None) => {
                                // too few usable pairs (a still scene all the way through, or flashes only): kept, so it is not read again
                                let r = save_clip(&wconn, e, p, None);
                                job.timed(t0.elapsed().as_micros() as u64);
                                job.tick(ui, r.is_ok(), None);
                                job.live.event("quiet", format!("{} · {} · кадров мало или одни вспышки", e.camera, analysis::clip_tail(&p.path)));
                            }
                            Ok(Some(m)) => {
                                let r = save_clip(&wconn, e, p, Some(&m));
                                let moving = m.map.iter().filter(|&&v| v >= alarm::ACTIVE_MIN).count();
                                job.live.event(if moving >= alarm::min_cells() { "motion" } else { "quiet" }, format!("{} · {} · пар {} · клеток с движением {moving}", e.camera, analysis::clip_tail(&p.path), m.pairs));
                                job.timed(t0.elapsed().as_micros() as u64);
                                job.tick(ui, r.is_ok(), r.err().map(|x| format!("база данных: {x}")));
                            }
                        }
                    }
                });
            }
        });
        if job.cancelled() {
            job.unit(ui, |u| u.state = "stopped".into());
            break;
        }
        // all the clips of the epoch are in: the evidence
        match rebuild_evidence(&conn, e) {
            Ok(ev) => {
                let pics = write_images(&conn, cfg, e, &ev);
                let a = alarm::summary(&conn, e.id, None);
                job.unit(ui, |u| {
                    u.state = "done".into();
                    u.message = format!(
                        "клипов {}, шум {:.0} %, ходят {:.0} %, точек YOLO {}{}{}",
                        ev.used,
                        100.0 * share_outside_corners(&down2(&ev.noise)),
                        100.0 * ev.walk.iter().filter(|&&v| v).count() as f64 / NP as f64,
                        ev.yolo_points,
                        a["share"].as_f64().map(|s| format!(", срабатываний {:.0} %", s * 100.0)).unwrap_or_default(),
                        pics.err().map(|m| format!(" · картинки не собраны: {m}")).unwrap_or_default()
                    );
                });
                finished += 1;
            }
            Err(m) => job.unit(ui, |u| {
                u.state = "error".into();
                u.message = m;
            }),
        }
    }
    if finished > 0 && !job.cancelled() {
        // seconds per epoch with the workers of this run: the forecast of the next one
        let _ = db::kv_set(&conn, "zonescout_epoch_secs", &format!("{:.1}", t_start.elapsed().as_secs_f64() / finished as f64));
    }
    let stopped = job.cancelled();
    conn.execute("UPDATE runs SET finished=?1, state=?2 WHERE id=?3", params![db::now(), if stopped { "stopped" } else { "done" }, run_id]).map_err(e2s)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Lcg(u64);
    impl Lcg {
        fn next(&mut self) -> f32 {
            self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            ((self.0 >> 33) as f32) / (1u64 << 31) as f32
        }
    }

    /// A textured still scene (so moving edges show), light sensor noise.
    fn scene(rng: &mut Lcg, base: f32) -> Vec<u8> {
        (0..NP)
            .map(|i| {
                let (x, y) = (i % FW, i / FW);
                let tex = 30.0 * (((x / 7 + y / 5) % 3) as f32 - 1.0);
                (base + tex + (rng.next() - 0.5) * 4.0).clamp(0.0, 255.0) as u8
            })
            .collect()
    }

    fn square(f: &mut [u8], x0: usize, y0: usize, w: usize, h: usize, v: u8) {
        for y in y0..(y0 + h).min(FH) {
            for x in x0..(x0 + w).min(FW) {
                f[y * FW + x] = v;
            }
        }
    }

    /// A clip: a time stamp that blinks in the top-left corner, a "person" walking along a lane (y 110..150), optional flash frames.
    fn clip(seed: u64, walker: bool, flash_at: &[usize]) -> Vec<Vec<u8>> {
        let mut rng = Lcg(seed);
        (0..60)
            .map(|t| {
                let mut f = scene(&mut rng, 110.0);
                if t % 3 == 0 {
                    square(&mut f, 6, 4, 40, 12, 250); // the time stamp changes
                }
                if walker && (10..35).contains(&t) {
                    // 10 px a frame: a person crosses the 320 px frame in about 8 s
                    square(&mut f, 10 + (t - 10) * 10, 110, 26, 40, 230);
                }
                if flash_at.contains(&t) {
                    // the infrared switches on: the contrast of the whole picture jumps
                    f.iter_mut().for_each(|v| *v = (110.0 + (*v as f32 - 110.0) * 3.0).clamp(0.0, 255.0) as u8);
                }
                f
            })
            .collect()
    }

    fn bits(m: &ClipMaps) -> ClipBits {
        ClipBits { pc: m.pc.clone(), bb: m.bb.clone() }
    }

    #[test]
    fn blur_keeps_the_mean_and_spreads_a_point() {
        let mut v = vec![0f32; 40 * 30];
        v[15 * 40 + 20] = 100.0;
        let b = blur(&v, 40, 30, 2.0);
        assert!((b.iter().sum::<f32>() - 100.0).abs() < 0.5, "the sum is kept");
        assert!(b[15 * 40 + 20] < 100.0 && b[15 * 40 + 20] > b[15 * 40 + 24] && b[15 * 40 + 24] > 0.0);
        let flat = blur(&vec![7.0; 40 * 30], 40, 30, 3.0);
        assert!(flat.iter().all(|&x| (x - 7.0).abs() < 1e-3), "a flat picture stays flat, edges included");
    }

    #[test]
    fn morphology_drops_specks_and_keeps_bodies() {
        let (w, h) = (40usize, 30usize);
        let mut m = vec![false; w * h];
        m[5 * w + 5] = true; // a speck
        for y in 10..16 {
            for x in 20..26 {
                m[y * w + x] = true;
            }
        }
        let o = open3(&m, w, h);
        assert!(!o[5 * w + 5] && o[12 * w + 22], "the speck goes, the 6x6 body stays");
        let d = dilate_disk(&o, w, h, 2);
        assert!(d[12 * w + 18] && !d[12 * w + 14], "grown by two pixels");
        let mut sizes = Vec::new();
        components(&d, w, h, |c| sizes.push(c.len()));
        assert_eq!(sizes.len(), 1);
        let mut diag = vec![false; w * h];
        diag[0] = true;
        diag[w + 1] = true;
        let mut n = 0;
        components(&diag, w, h, |_| n += 1);
        assert_eq!(n, 1, "diagonal neighbours are one component (8-connected)");
    }

    #[test]
    fn bits_pack_and_unpack() {
        let v: Vec<bool> = (0..NP).map(|i| i % 7 == 0 || i % 1013 == 5).collect();
        let p = pack(&v);
        assert_eq!(p.len(), NP / 8);
        assert_eq!(unpack(&p, NP).unwrap(), v);
        assert!(unpack(&p[..10], NP).is_none());
    }

    #[test]
    fn a_walker_leaves_a_trail_and_a_flash_is_skipped() {
        let m = analyse(&clip(1, true, &[20, 41])).expect("a clip with movement");
        assert!(m.pairs <= 57 && m.pairs >= 50, "the flash pairs (two frames, four pairs) are not counted: {}", m.pairs);
        // the lane the walker crossed (y 110..150) lies in blocks, the empty top of the frame does not
        let lane = (115..145).flat_map(|y| (60..250).map(move |x| y * FW + x)).filter(|&i| m.bb[i]).count();
        let sky = (30..60).flat_map(|y| (60..250).map(move |x| y * FW + x)).filter(|&i| m.bb[i]).count();
        assert!(lane > 190 * 30 / 2, "the lane is covered: {lane}");
        assert_eq!(sky, 0, "nothing moves up there");
        // the map of cells: lane cells (rows 11..14) move, the top rows do not
        let lane_cells = (11..14).flat_map(|cy| (3..28).map(move |cx| cy * GW + cx)).filter(|&i| m.map[i] >= alarm::ACTIVE_MIN).count();
        assert!(lane_cells >= 30, "{lane_cells}");
        assert!(m.map[4 * GW + 16] < alarm::ACTIVE_MIN);
        // the blinking time stamp: its pixels moved in a third of the pairs, far above 15 %
        assert!(m.pc[8 * FW + 20], "the time stamp is persistent movement");
    }

    #[test]
    fn a_still_scene_gives_nothing_and_too_few_frames_give_none() {
        let mut rng = Lcg(5);
        let still: Vec<Vec<u8>> = (0..40).map(|_| scene(&mut rng, 100.0)).collect();
        let m = analyse(&still).unwrap();
        assert_eq!(m.bb.iter().filter(|&&v| v).count(), 0, "sensor noise is not a moving block");
        assert!(m.map.iter().all(|&v| v == 0));
        assert!(analyse(&still[..3]).is_none());
        let flashes: Vec<Vec<u8>> = (0..10).map(|i| scene(&mut Lcg(77), 110.0).iter().map(|&v| if i % 2 == 0 { v } else { 255 - v }).collect()).collect();
        assert!(analyse(&flashes).is_none(), "every pair is a flash: nothing counted");
        assert!(analyse(&vec![vec![0u8; 10]; 5]).is_none(), "a wrong frame size is refused");
    }

    #[test]
    fn evidence_separates_the_noise_from_the_walk() {
        // eight clips: the time stamp blinks in all, a walker crosses the lane in six of them, and in all of them a flag
        // flutters (a patch that moves in every clip) at x 250..290, y 20..60
        let mut clips = Vec::new();
        for s in 0..8u64 {
            let frames: Vec<Vec<u8>> = clip(100 + s, s < 6, &[])
                .into_iter()
                .enumerate()
                .map(|(t, mut f)| {
                    square(&mut f, 250 + (t % 2) * 6, 20, 30, 40, if t % 2 == 0 { 240 } else { 20 });
                    f
                })
                .collect();
            clips.push(bits(&analyse(&frames).unwrap()));
        }
        let ev = build_evidence(&clips, &[]).unwrap();
        let at = |m: &[bool], x: usize, y: usize| m[y * FW + x];
        assert!(at(&ev.noise, 20, 8), "the time stamp is noise (it is also a corner)");
        assert!(at(&ev.noise, 265, 40), "the flag that flutters in every clip is noise");
        assert!(!at(&ev.noise, 120, 130), "the lane is not noise");
        assert!(at(&ev.walk, 120, 130) && at(&ev.walk, 200, 130), "the lane is where people walk");
        assert!(!at(&ev.walk, 265, 40) && !at(&ev.walk, 20, 8), "walking is never drawn over the noise");
        assert!(!at(&ev.walk, 120, 40), "nothing walks in the sky");
        assert_eq!((ev.used, ev.yolo_points, ev.yolo_used), (8, 0, false));
        assert!(build_evidence(&clips[..2], &[]).is_none(), "two clips are too few");
    }

    #[test]
    fn footprints_count_only_from_twelve_and_add_to_the_walk() {
        let mut rng = Lcg(9);
        let quiet: Vec<ClipBits> = (0..5).map(|_| bits(&analyse(&(0..30).map(|_| scene(&mut rng, 100.0)).collect::<Vec<_>>()).unwrap())).collect();
        let few: Vec<(f32, f32)> = (0..11).map(|i| (0.5, 0.7 + i as f32 * 0.001)).collect();
        let ev = build_evidence(&quiet, &few).unwrap();
        assert!(!ev.yolo_used && ev.walk.iter().all(|&v| !v), "eleven points do not count");
        let many: Vec<(f32, f32)> = (0..12).map(|i| (0.5 + i as f32 * 0.002, 0.7)).collect();
        let ev = build_evidence(&quiet, &many).unwrap();
        assert!(ev.yolo_used && ev.yolo_points == 12);
        assert!(ev.walk[(0.7 * (FH - 1) as f32) as usize * FW + (0.5 * (FW - 1) as f32) as usize], "twelve footprints draw a place to walk");
        assert!(!ev.walk[10 * FW + 160], "and only there");
    }

    #[test]
    fn the_noise_share_does_not_count_the_corners() {
        let mut m = vec![0u8; 160 * 90];
        for y in 0..10 {
            for x in 0..40 {
                m[y * 160 + x] = 255; // the time stamp corner
            }
        }
        assert_eq!(share_outside_corners(&m), 0.0, "noise in a corner is not measured noise");
        for y in 40..50 {
            for x in 60..80 {
                m[y * 160 + x] = 255;
            }
        }
        assert!((share_outside_corners(&m) - 200.0 / 14_400.0).abs() < 1e-9);
        assert!(share_of(&m) > share_outside_corners(&m));
        assert_eq!(share_outside_corners(&[1, 2]), 0.0);
    }

    fn files_db() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE files (camera_id INTEGER, path TEXT, size INTEGER, ts INTEGER, missing INTEGER NOT NULL DEFAULT 0);
             CREATE TABLE epochs (id INTEGER PRIMARY KEY, camera_id INTEGER, start_day INTEGER, role TEXT NOT NULL DEFAULT '', name TEXT NOT NULL DEFAULT '', zones TEXT NOT NULL DEFAULT '[]');
             CREATE TABLE cameras (id INTEGER PRIMARY KEY, name TEXT, files INTEGER);
             INSERT INTO cameras VALUES (1,'cam',100);
             INSERT INTO epochs(id,camera_id,start_day,role) VALUES (7,1,100,'garden');",
        )
        .unwrap();
        // 40 days of clips, a clip every hour from 0 to 23, sizes growing with the hour; some junk that must never be picked
        for d in 100..140i64 {
            for h in 0..24i64 {
                let size = 100_000 + h * 1000 + d;
                conn.execute("INSERT INTO files(camera_id,path,size,ts) VALUES (1,?1,?2,?3)", params![format!("2026/{d}/{h:02}.mp4"), size, d * 86_400 + h * 3600 + 120]).unwrap();
            }
        }
        conn.execute("INSERT INTO files(camera_id,path,size,ts) VALUES (1,'_camclean_quarantine/x/12.mp4',999999999,?1)", [110 * 86_400 + 12 * 3600]).unwrap();
        conn.execute("INSERT INTO files(camera_id,path,size,ts) VALUES (1,'snap/12.jpg',999999999,?1)", [110 * 86_400 + 12 * 3600]).unwrap();
        conn.execute("INSERT INTO files(camera_id,path,size,ts) VALUES (1,'tiny/12.mp4',1000,?1)", [111 * 86_400 + 12 * 3600]).unwrap();
        conn.execute("INSERT INTO files(camera_id,path,size,ts,missing) VALUES (1,'gone/12.mp4',999999999,?1,1)", [112 * 86_400 + 12 * 3600]).unwrap();
        conn
    }

    fn epoch7() -> ScoutEpoch {
        ScoutEpoch { id: 7, camera_id: 1, camera: "cam".into(), label: "cam · e".into(), role: "garden".into(), from: i64::MIN, to: i64::MAX, start_day: 100 }
    }

    #[test]
    fn the_clips_are_daytime_big_enough_spread_in_time_and_always_the_same() {
        let conn = files_db();
        let e = epoch7();
        let a = pick_clips(&conn, &e).unwrap();
        assert_eq!(a.len(), N_RANDOM + N_BIG, "12 spread + 6 biggest");
        assert_eq!(a, pick_clips(&conn, &e).unwrap(), "the same epoch gives the same clips");
        let names: Vec<&str> = a.iter().map(|p| p.path.as_str()).collect();
        assert!(names.iter().all(|n| n.ends_with(".mp4") && !n.starts_with('_') && !n.contains("tiny") && !n.contains("gone")), "{names:?}");
        assert!(a.iter().all(|p| ((p.ts / 3600) % 24) >= 8 && ((p.ts / 3600) % 24) <= 17 && p.size > MIN_SIZE), "daytime, over 60 KiB");
        let days: std::collections::BTreeSet<i64> = a.iter().take(N_RANDOM).map(|p| p.ts / 86_400).collect();
        assert!(days.len() >= 9, "the twelve are spread over the epoch's time: {days:?}");
        // the six biggest come from the biggest hours (size grows with the hour: 17 h)
        assert!(a.iter().skip(N_RANDOM).all(|p| (p.ts / 3600) % 24 >= 16), "{:?}", a.iter().skip(N_RANDOM).map(|p| p.ts / 3600 % 24).collect::<Vec<_>>());
        let other = pick_clips(&conn, &ScoutEpoch { id: 8, ..epoch7() }).unwrap();
        assert_ne!(a, other, "another epoch id, another random choice");
        // a narrower epoch only gets its own clips
        let narrow = pick_clips(&conn, &ScoutEpoch { from: 120, to: 125, ..epoch7() }).unwrap();
        assert!(!narrow.is_empty() && narrow.iter().all(|p| (120..125).contains(&(p.ts / 86_400))));
        assert!(pick_clips(&conn, &ScoutEpoch { from: 500, to: 600, ..epoch7() }).unwrap().is_empty());
    }

    #[test]
    fn clips_are_stored_one_by_one_and_the_run_continues_where_it_stopped() {
        let conn = files_db();
        conn.execute_batch(&format!("{}", include_str!("zonescout_test_schema.sql"))).unwrap();
        let e = epoch7();
        let picks = pick_clips(&conn, &e).unwrap();
        let m = analyse(&clip(3, true, &[])).unwrap();
        save_clip(&conn, &e, &picks[0], Some(&m)).unwrap();
        save_clip(&conn, &e, &picks[1], None).unwrap();
        let done = done_paths(&conn, e.id);
        assert!(done.contains(&picks[0].path) && done.contains(&picks[1].path) && done.len() == 2, "an unreadable clip is remembered too");
        let rest: Vec<_> = picks.iter().filter(|p| !done.contains(&p.path)).collect();
        assert_eq!(rest.len(), picks.len() - 2);
        let bits = load_bits(&conn, e.id);
        assert_eq!(bits.len(), 1, "only the readable clip gives masks");
        assert_eq!(bits[0].bb, m.bb, "the masks come back as they were stored");
    }

    #[test]
    fn evidence_is_stored_and_goes_stale_when_the_boundary_moves() {
        let conn = files_db();
        conn.execute_batch(include_str!("zonescout_test_schema.sql")).unwrap();
        let e = epoch7();
        let picks = pick_clips(&conn, &e).unwrap();
        for (i, p) in picks.iter().take(8).enumerate() {
            save_clip(&conn, &e, p, Some(&analyse(&clip(10 + i as u64, i < 6, &[])).unwrap())).unwrap();
        }
        let ev = rebuild_evidence(&conn, &e).unwrap();
        assert_eq!(ev.used, 8);
        let info = evidence_info(&conn, &e).unwrap();
        assert_eq!((info["clips_used"].as_i64(), info["stale"].as_bool()), (Some(8), Some(false)));
        assert!(info["walk_share"].as_f64().unwrap() > 0.02 && info["noise_share"].as_f64().unwrap() < 0.1, "the blinking time stamp sits in a corner and is not counted as measured noise: {info}");
        let moved = ScoutEpoch { start_day: 101, ..e.clone() };
        assert_eq!(evidence_info(&conn, &moved).unwrap()["stale"], true);
        // the alarm share is there at once, with the epoch's zones or without
        let a = alarm::full(&conn, 7);
        assert_eq!(a["without_zones"]["clips"], 8, "{a}");
        assert!(a["with_scout_walk"]["share"].is_number(), "the scouted maps can stand in for zones: {a}");
        // too few clips: no evidence, and the old one is left alone
        let conn2 = files_db();
        conn2.execute_batch(include_str!("zonescout_test_schema.sql")).unwrap();
        save_clip(&conn2, &e, &picks[0], Some(&analyse(&clip(1, true, &[])).unwrap())).unwrap();
        assert!(rebuild_evidence(&conn2, &e).unwrap_err().contains("улик нет"));
    }

    fn ffmpeg_ok() -> bool {
        Command_ok("ffmpeg")
    }

    #[allow(non_snake_case)]
    fn Command_ok(name: &str) -> bool {
        std::process::Command::new(name).arg("-version").stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).status().map(|s| s.success()).unwrap_or(false)
    }

    /// A real video made by ffmpeg: a white box crosses a grey frame along a lane, the top left corner blinks.
    #[test]
    fn a_real_clip_goes_through_ffmpeg_and_the_analysis() {
        if !ffmpeg_ok() {
            eprintln!("ffmpeg is not installed: the test is skipped");
            return;
        }
        let dir = std::env::temp_dir().join(format!("camclean-zs-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("walk.mp4");
        let st = std::process::Command::new("ffmpeg")
            .args(["-nostdin", "-v", "error", "-y", "-f", "lavfi", "-i", "color=c=0x606060:s=640x360:r=10:d=12,noise=alls=6:allf=t+u", "-f", "lavfi", "-i", "color=c=white:s=60x80:r=10:d=12", "-filter_complex", "[0][1]overlay=x='mod(t*70\\,560)':y=190", "-c:v", "libx264", "-pix_fmt", "yuv420p"])
            .arg(&file)
            .status()
            .unwrap();
        assert!(st.success(), "ffmpeg could not make the test clip");
        let frames = decode_clip("ffmpeg", &file, &|| false).map_err(|e| match e {
            AnErr::Failed(m) => m,
            AnErr::Cancelled => "cancelled".into(),
        });
        let frames = frames.unwrap();
        assert!(frames.len() >= 30 && frames.iter().all(|f| f.len() == NP), "3 frames a second, 320x180: {}", frames.len());
        let m = analyse(&frames).expect("the box moves");
        let lane = (100..140).flat_map(|y| (20..300).map(move |x| y * FW + x)).filter(|&i| m.bb[i]).count();
        assert!(lane > 280 * 40 / 3, "the box leaves a trail along the lane: {lane}");
        assert_eq!((0..FW).filter(|&x| m.bb[20 * FW + x]).count(), 0, "nothing moves above the lane");
        // a missing file is an error, not a panic
        assert!(decode_clip("ffmpeg", &dir.join("none.mp4"), &|| false).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_pictures_of_the_evidence_are_written() {
        if !ffmpeg_ok() {
            eprintln!("ffmpeg is not installed: the test is skipped");
            return;
        }
        let conn = files_db();
        conn.execute_batch(include_str!("zonescout_test_schema.sql")).unwrap();
        let mut cfg = Config::default();
        let dir = std::env::temp_dir().join(format!("camclean-zs2-{}", std::process::id()));
        cfg.storage.cache = dir.display().to_string();
        cfg.tools.ffmpeg = "ffmpeg".into();
        // three day frames in the epoch cache: 480 x 270 grey pictures made by ffmpeg
        conn.execute_batch("CREATE TABLE epoch_days (camera_id INTEGER, day INTEGER, state INTEGER, bright REAL, sat REAL);").unwrap();
        for d in [101i64, 102, 103] {
            conn.execute("INSERT INTO epoch_days VALUES (1,?1,1,90,30)", [d]).unwrap();
            let p = epochs::frame_path(&cfg, 1, d);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            let rgb: Vec<u8> = (0..480 * 270 * 3).map(|i| ((i / 3 % 480) as u8).wrapping_add(d as u8)).collect();
            std::fs::write(&p, grid::encode_jpeg("ffmpeg", &rgb, 480, 270).unwrap()).unwrap();
        }
        let e = epoch7();
        let picks = pick_clips(&conn, &e).unwrap();
        for (i, p) in picks.iter().take(6).enumerate() {
            save_clip(&conn, &e, p, Some(&analyse(&clip(30 + i as u64, true, &[])).unwrap())).unwrap();
        }
        let ev = rebuild_evidence(&conn, &e).unwrap();
        write_images(&conn, &cfg, &e, &ev).unwrap();
        let files = evidence_files(&cfg, 7).expect("four pictures");
        assert_eq!(files.len(), 4);
        assert!(files.iter().all(|f| std::fs::metadata(f).map(|m| m.len() > 500).unwrap_or(false)));
        assert_eq!(std::fs::read(&files[1]).unwrap()[1..4], *b"PNG", "the heat pictures are PNG");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
