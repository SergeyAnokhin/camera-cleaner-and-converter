//! Motion engine of stage M2: what changes between frames of one clip, and where.
//!
//! A clip is decoded by ffmpeg into 320x180 RGB frames (1 per second by default) which
//! stream through [`ClipAcc`]. Colour is only used to tell day from night (infrared
//! pictures are grey); all motion maths runs on slightly blurred grey frames, with the
//! global brightness change subtracted (clouds, auto-exposure).
//!
//! Per pair of frames we count changed pixels: in the whole frame, and *outside the noise
//! mask* (leaves, glare, noisy zones drawn by the user). Pairs where more than 60 % of the
//! frame changes at once are infrared switches or flashes: counted, not measured.
//! The result per clip is a handful of numbers (see [`Metrics`]) plus a 32x18 map of
//! where the motion was. Every threshold lives in [`Params`]; the numbers stored in the
//! database are raw, so tuning the policy later does not need the video again.

use crate::profiles::{DARK_BRIGHT, IR_SAT};
use serde_json::Value;
use std::io::Read;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// Version of the method; changes whenever the maths changes. Stored with every result.
pub const METHOD: &str = "m2.1";

pub const FW: usize = 320;
pub const FH: usize = 180;
pub const NPIX: usize = FW * FH;
/// Noise-mask grid: 2x2 px per cell.
pub const MW: usize = 160;
pub const MH: usize = 90;
/// Motion-map grid stored per clip: 10x10 px per cell.
pub const GW: usize = 32;
pub const GH: usize = 18;
const CELL: usize = FW / GW;

/// A clip that decodes for longer than this is killed (a dead share can hang ffmpeg).
const CLIP_TIMEOUT: Duration = Duration::from_secs(180);

#[derive(Clone, Debug)]
pub struct Params {
    /// Frames per second taken from the clip.
    pub fps: u32,
    /// At most this many frames per clip (the first `max_frames / fps` seconds are analysed).
    pub max_frames: usize,
    /// A pixel changed when its blurred value differs by more than this (0..255): day / night.
    pub thr_day: i32,
    pub thr_night: i32,
    /// More than this share of the frame changing at once = flash (infrared switch, headlights).
    pub flash_frac: f32,
    /// A jump of the mean brightness above this is also a flash.
    pub flash_bright: f32,
    /// A mask cell "moves in a clip" when it changed in at least this share of the frame pairs.
    pub moving_share: f32,
    /// A cell enters the noise mask when it moves in at least this share of the sampled clips.
    pub mask_share: f32,
    /// The mask grows by this many cells (2 px each) around every moving cell.
    pub mask_dilate: usize,
    /// A 10x10 cell is "hit" when this share of its pixels changed.
    pub cell_hit: f32,
    /// Clips sampled per window for the noise mask ("100–200").
    pub sample_clips: usize,
    /// Width of the sampling window (days); windows slide with a step of half of it or more.
    pub win_days: i64,
    /// A phase gets its own mask only when the window sampled at least this many clips of it.
    pub min_phase_clips: usize,
}

impl Default for Params {
    fn default() -> Self {
        Self { fps: 1, max_frames: 300, thr_day: 16, thr_night: 24, flash_frac: 0.60, flash_bright: 25.0, moving_share: 0.15, mask_share: 0.30, mask_dilate: 2, cell_hit: 0.20, sample_clips: 150, win_days: 28, min_phase_clips: 12 }
    }
}

impl Params {
    pub fn text(&self) -> String {
        format!("{METHOD}|{self:?}")
    }

    /// Text of what the noise-mask *samples* depend on: how the mask is cut from them
    /// (`mask_share`, `mask_dilate`) is left out, so tuning it per epoch needs no new samples.
    pub fn profile_text(&self) -> String {
        let d = Params::default();
        Params { mask_share: d.mask_share, mask_dilate: d.mask_dilate, ..self.clone() }.text()
    }
}

/// Night = infrared (grey) or nearly black picture; decided from the picture, not from the clock.
pub fn is_night(sat: f32, bright: f32) -> bool {
    sat < IR_SAT || bright < DARK_BRIGHT
}

// ---------------------------------------------------------------- zones and masks

/// User zones rasterised on the mask grid.
#[derive(Clone, Default)]
pub struct Zones {
    pub noise: Vec<bool>,
    pub plaus: Vec<bool>,
    /// "Here is not noise": cells where the automatic mask is lifted (a noise zone still wins).
    pub clear: Vec<bool>,
    pub has_plaus: bool,
    pub has_noise: bool,
    pub has_clear: bool,
}

pub(crate) fn point_in(poly: &[[f64; 2]], x: f64, y: f64) -> bool {
    let mut inside = false;
    let mut j = poly.len() - 1;
    for i in 0..poly.len() {
        let (a, b) = (poly[i], poly[j]);
        if (a[1] > y) != (b[1] > y) && x < (b[0] - a[0]) * (y - a[1]) / (b[1] - a[1]) + a[0] {
            inside = !inside;
        }
        j = i;
    }
    inside
}

/// `zones_json` is the epochs.zones column: `[{kind, points:[[x,y]..]}]`, coordinates 0..1.
pub fn rasterize_zones(zones_json: &str) -> Zones {
    let mut z = Zones { noise: vec![false; MW * MH], plaus: vec![false; MW * MH], clear: vec![false; MW * MH], ..Default::default() };
    let Ok(Value::Array(list)) = serde_json::from_str::<Value>(zones_json) else { return z };
    for item in list {
        let kind = item.get("kind").and_then(Value::as_str).unwrap_or("");
        let Some(pts) = item.get("points").and_then(Value::as_array) else { continue };
        let poly: Vec<[f64; 2]> = pts.iter().filter_map(|p| Some([p.get(0)?.as_f64()?, p.get(1)?.as_f64()?])).collect();
        if poly.len() < 3 || (kind != "noise" && kind != "plausible" && kind != "clear") {
            continue;
        }
        let target = match kind {
            "noise" => &mut z.noise,
            "clear" => &mut z.clear,
            _ => &mut z.plaus,
        };
        for y in 0..MH {
            for x in 0..MW {
                if point_in(&poly, (x as f64 + 0.5) / MW as f64, (y as f64 + 0.5) / MH as f64) {
                    target[y * MW + x] = true;
                }
            }
        }
        match kind {
            "noise" => z.has_noise = true,
            "clear" => z.has_clear = true,
            _ => z.has_plaus = true,
        }
    }
    z
}

/// Binary noise mask from the stored frequency map: moving often enough, grown by `dilate` cells.
pub fn mask_from_freq(freq: &[u8], p: &Params) -> Vec<bool> {
    let thr = (p.mask_share * 255.0).round() as u8;
    let base: Vec<bool> = freq.iter().map(|&f| f >= thr && f > 0).collect();
    if p.mask_dilate == 0 {
        return base;
    }
    let r = p.mask_dilate;
    let mut tmp = vec![false; MW * MH];
    for y in 0..MH {
        for x in 0..MW {
            tmp[y * MW + x] = (x.saturating_sub(r)..=(x + r).min(MW - 1)).any(|xx| base[y * MW + xx]);
        }
    }
    let mut out = vec![false; MW * MH];
    for y in 0..MH {
        for x in 0..MW {
            out[y * MW + x] = (y.saturating_sub(r)..=(y + r).min(MH - 1)).any(|yy| tmp[yy * MW + x]);
        }
    }
    out
}

/// Which pixels count as motion: everything outside the mask and the noise zones.
pub struct Selected {
    /// 1 = counts (outside the mask).
    pub outside: Vec<u8>,
    /// 1 = counts and lies in a "plausible" zone (empty when the epoch has none).
    pub plaus: Vec<u8>,
    pub out_area: usize,
    pub plaus_area: usize,
    /// Motion-map cells that are mostly plausible and outside the mask.
    pub plaus_cell: Vec<bool>,
    /// Share of the frame hidden by the mask and noise zones.
    pub cover: f32,
}

impl Selected {
    pub fn build(mask: Option<&[bool]>, zones: &Zones) -> Selected {
        let mut outside = vec![0u8; NPIX];
        let mut plaus = if zones.has_plaus { vec![0u8; NPIX] } else { Vec::new() };
        let (mut out_area, mut plaus_area, mut masked_cells) = (0usize, 0usize, 0usize);
        // the automatic mask, minus the cells the user declared "not noise", plus the user's noise zones
        let hidden = |c: usize| (mask.is_some_and(|m| m[c]) && !(zones.has_clear && zones.clear[c])) || (zones.has_noise && zones.noise[c]);
        for c in 0..MW * MH {
            if hidden(c) {
                masked_cells += 1;
            }
        }
        for y in 0..FH {
            for x in 0..FW {
                let c = (y / 2) * MW + x / 2;
                let masked = hidden(c);
                if !masked {
                    outside[y * FW + x] = 1;
                    out_area += 1;
                    if zones.has_plaus && zones.plaus[c] {
                        plaus[y * FW + x] = 1;
                        plaus_area += 1;
                    }
                }
            }
        }
        let mut plaus_cell = Vec::new();
        if zones.has_plaus {
            plaus_cell = vec![false; GW * GH];
            for gy in 0..GH {
                for gx in 0..GW {
                    let mut n = 0;
                    for y in gy * CELL..(gy + 1) * CELL {
                        for x in gx * CELL..(gx + 1) * CELL {
                            n += plaus[y * FW + x] as usize;
                        }
                    }
                    plaus_cell[gy * GW + gx] = n * 2 >= CELL * CELL;
                }
            }
        }
        Selected { outside, plaus, out_area, plaus_area, plaus_cell, cover: masked_cells as f32 / (MW * MH) as f32 }
    }
}

// ---------------------------------------------------------------- per-clip accumulation

/// Raw numbers of one clip. Nothing here depends on a policy threshold.
#[derive(Clone, Debug, Default)]
pub struct Metrics {
    pub phase: u8,
    pub frames: u32,
    pub pairs: u32,
    pub dur: f64,
    pub bright: f32,
    pub sat: f32,
    pub flashes: u32,
    pub m_all: f32,
    pub m_out: f32,
    pub m_out_p90: f32,
    pub m_out_max: f32,
    pub blob_max: f32,
    pub zp_max: Option<f32>,
    pub zblob_max: Option<f32>,
    pub peak: f32,
    pub map: Vec<u8>,
    /// 32x18, the pair at the motion peak only: how much of each cell changed outside the mask (0..255,
    /// a quarter of the cell's pixels = 255). This is what the live view draws: `map` is averaged over the
    /// whole clip and hides a short burst.
    pub peak_map: Vec<u8>,
    /// Frame pairs in which at least one cell counted as moving (1 = a single burst, not a lasting movement).
    pub hit_pairs: u32,
    /// Profile mode only: mask cells (160x90) that kept moving in this clip, 0/1.
    pub moving_cells: Vec<u8>,
    /// The frame at the motion peak (RGB 320x180), only when the live view asked for it; empty otherwise.
    pub shot: Vec<u8>,
    /// The frame just before `shot` (same size): "was" for the live view's zoom on what changed. Empty with `shot`.
    pub shot_prev: Vec<u8>,
}

/// Picks the pixel selection once the first frame has told day from night.
pub type Chooser<'a> = &'a dyn Fn(u8) -> Arc<Selected>;

pub struct ClipAcc<'a> {
    p: &'a Params,
    choose: Chooser<'a>,
    profile: bool,
    sel: Option<Arc<Selected>>,
    phase: u8,
    frames: u32,
    have_prev: bool,
    prev: Vec<u8>,
    prev_mean: f32,
    gray: Vec<u8>,
    cur: Vec<u8>,
    tmp: Vec<u16>,
    bright_sum: f64,
    sat0: f32,
    pairs: u32,
    flashes: u32,
    all_sum: f64,
    outs: Vec<f32>,
    blob_max: f32,
    zp_max: f32,
    zblob_max: f32,
    peak_val: f32,
    peak_idx: u32,
    hits: Vec<u16>,
    peak_map: Vec<u8>,
    hit_pairs: u32,
    cellpairs: Vec<u16>,
    cellcnt: Vec<u8>,
    /// Copy the frame of the motion peak (for the live view); off by default: no cost.
    keep: bool,
    shot: Vec<u8>,
    shot_prev: Vec<u8>,
    /// The previous RGB frame (only while `keep`).
    last: Vec<u8>,
}

impl<'a> ClipAcc<'a> {
    pub fn new(p: &'a Params, choose: Chooser<'a>, profile: bool) -> Self {
        ClipAcc {
            p,
            choose,
            profile,
            sel: None,
            phase: 0,
            frames: 0,
            have_prev: false,
            prev: vec![0; NPIX],
            prev_mean: 0.0,
            gray: vec![0; NPIX],
            cur: vec![0; NPIX],
            tmp: vec![0; NPIX],
            bright_sum: 0.0,
            sat0: 0.0,
            pairs: 0,
            flashes: 0,
            all_sum: 0.0,
            outs: Vec::new(),
            blob_max: 0.0,
            zp_max: 0.0,
            zblob_max: 0.0,
            peak_val: -1.0,
            peak_idx: 0,
            hits: vec![0; GW * GH],
            peak_map: vec![0; GW * GH],
            hit_pairs: 0,
            cellpairs: if profile { vec![0; MW * MH] } else { Vec::new() },
            cellcnt: if profile { vec![0; MW * MH] } else { Vec::new() },
            keep: false,
            shot: Vec::new(),
            shot_prev: Vec::new(),
            last: Vec::new(),
        }
    }

    /// Remember the frame at the motion peak (the first frame when nothing moved).
    pub fn keep_frame(mut self) -> Self {
        self.keep = true;
        self
    }

    /// One RGB24 frame of FW x FH.
    pub fn push(&mut self, rgb: &[u8]) {
        debug_assert_eq!(rgb.len(), NPIX * 3);
        let (mean, sat) = gray_stats(rgb, &mut self.gray);
        box3(&self.gray, &mut self.cur, &mut self.tmp);
        let idx = self.frames;
        self.frames += 1;
        self.bright_sum += mean as f64;
        if idx == 0 {
            self.sat0 = sat;
            self.phase = is_night(sat, mean) as u8;
            self.sel = Some((self.choose)(self.phase));
        }
        if self.have_prev {
            self.pair(mean, idx);
        }
        if self.keep {
            if idx == 0 || (self.peak_idx == idx && self.pairs > 0) {
                self.shot.clear();
                self.shot.extend_from_slice(rgb);
                // the frame before it: what the peak pair changed from (the first frame has no earlier one)
                self.shot_prev.clear();
                if idx == 0 || self.last.len() != rgb.len() {
                    self.shot_prev.extend_from_slice(rgb);
                } else {
                    self.shot_prev.extend_from_slice(&self.last);
                }
            }
            self.last.clear();
            self.last.extend_from_slice(rgb);
        }
        std::mem::swap(&mut self.prev, &mut self.cur);
        self.prev_mean = mean;
        self.have_prev = true;
    }

    fn pair(&mut self, mean: f32, idx: u32) {
        let sel = self.sel.clone().expect("selection is chosen on the first frame");
        let shift = (self.prev_mean - mean).round() as i32;
        let thr = if self.phase == 1 { self.p.thr_night } else { self.p.thr_day };
        let (mut ch_all, mut ch_out, mut ch_pl) = (0usize, 0usize, 0usize);
        let mut cell_cnt = [0u16; GW * GH];
        if self.profile {
            self.cellcnt.iter_mut().for_each(|c| *c = 0);
        }
        let has_plaus = !sel.plaus.is_empty();
        for y in 0..FH {
            let gy = (y / CELL) * GW;
            for x in 0..FW {
                let i = y * FW + x;
                let d = (self.cur[i] as i32 - self.prev[i] as i32 + shift).abs();
                if d > thr {
                    ch_all += 1;
                    if self.profile {
                        let c = (y >> 1) * MW + (x >> 1);
                        self.cellcnt[c] = self.cellcnt[c].saturating_add(1);
                    }
                    if sel.outside[i] != 0 {
                        ch_out += 1;
                        cell_cnt[gy + x / CELL] += 1;
                        if has_plaus && sel.plaus[i] != 0 {
                            ch_pl += 1;
                        }
                    }
                }
            }
        }
        let frac_all = ch_all as f32 / NPIX as f32;
        if frac_all > self.p.flash_frac || (self.prev_mean - mean).abs() > self.p.flash_bright {
            self.flashes += 1;
            return;
        }
        self.pairs += 1;
        self.all_sum += frac_all as f64;
        // Tiny unmasked areas would make the share jump on a handful of pixels.
        let m_out = ch_out as f32 / sel.out_area.max(2000) as f32;
        self.outs.push(m_out);
        if m_out > self.peak_val {
            self.peak_val = m_out;
            self.peak_idx = idx;
            for (o, &c) in self.peak_map.iter_mut().zip(cell_cnt.iter()) {
                *o = (c as usize * 255 * 4 / (CELL * CELL)).min(255) as u8;
            }
        }
        let need = (self.p.cell_hit * (CELL * CELL) as f32).max(3.0) as u16;
        let hit: Vec<bool> = cell_cnt.iter().map(|&c| c >= need).collect();
        for (h, &v) in self.hits.iter_mut().zip(&hit) {
            *h += v as u16;
        }
        self.hit_pairs += hit.iter().any(|&v| v) as u32;
        self.blob_max = self.blob_max.max(largest_component(&hit, None) as f32 / (GW * GH) as f32);
        if has_plaus {
            self.zp_max = self.zp_max.max(ch_pl as f32 / sel.plaus_area.max(500) as f32);
            self.zblob_max = self.zblob_max.max(largest_component(&hit, Some(&sel.plaus_cell)) as f32 / (GW * GH) as f32);
        }
        if self.profile {
            for (c, &n) in self.cellcnt.iter().enumerate() {
                if n >= 2 {
                    self.cellpairs[c] += 1;
                }
            }
        }
    }

    /// `None` when no frame arrived at all.
    pub fn finish(self) -> Option<Metrics> {
        if self.frames == 0 {
            return None;
        }
        let n = self.pairs.max(1) as f32;
        let mut sorted = self.outs.clone();
        sorted.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        let (p90, max) = match sorted.len() {
            0 => (0.0, 0.0),
            l => (sorted[((l - 1) as f32 * 0.9).round() as usize], sorted[l - 1]),
        };
        let has_plaus = self.sel.as_ref().is_some_and(|s| !s.plaus.is_empty());
        let moving_cells = if self.profile && self.pairs >= 2 {
            let need = ((self.p.moving_share * self.pairs as f32).ceil() as u16).max(2);
            self.cellpairs.iter().map(|&c| (c >= need) as u8).collect()
        } else {
            Vec::new()
        };
        Some(Metrics {
            phase: self.phase,
            frames: self.frames,
            pairs: self.pairs,
            dur: self.frames as f64 / self.p.fps.max(1) as f64,
            bright: (self.bright_sum / self.frames as f64) as f32,
            sat: self.sat0,
            flashes: self.flashes,
            m_all: (self.all_sum / n as f64) as f32,
            m_out: if sorted.is_empty() { 0.0 } else { sorted.iter().sum::<f32>() / sorted.len() as f32 },
            m_out_p90: p90,
            m_out_max: max,
            blob_max: self.blob_max,
            zp_max: has_plaus.then_some(self.zp_max),
            zblob_max: has_plaus.then_some(self.zblob_max),
            peak: self.peak_idx as f32 / self.p.fps.max(1) as f32,
            map: self.hits.iter().map(|&h| ((h as f32 / n) * 255.0).round().min(255.0) as u8).collect(),
            peak_map: self.peak_map,
            hit_pairs: self.hit_pairs,
            moving_cells,
            shot: self.shot,
            shot_prev: self.shot_prev,
        })
    }
}

pub(crate) fn gray_stats(rgb: &[u8], gray: &mut [u8]) -> (f32, f32) {
    let (mut sum, mut spread) = (0u64, 0u64);
    for i in 0..NPIX {
        let (r, g, b) = (rgb[3 * i] as u32, rgb[3 * i + 1] as u32, rgb[3 * i + 2] as u32);
        let y = (299 * r + 587 * g + 114 * b) / 1000;
        gray[i] = y as u8;
        sum += y as u64;
        spread += (r.max(g).max(b) - r.min(g).min(b)) as u64;
    }
    (sum as f32 / NPIX as f32, spread as f32 / NPIX as f32)
}

/// 3x3 box blur with replicated edges: takes the edge off sensor noise before differencing.
pub(crate) fn box3(src: &[u8], dst: &mut [u8], tmp: &mut [u16]) {
    for y in 0..FH {
        let row = &src[y * FW..(y + 1) * FW];
        let t = &mut tmp[y * FW..(y + 1) * FW];
        for x in 0..FW {
            t[x] = row[x.saturating_sub(1)] as u16 + row[x] as u16 + row[(x + 1).min(FW - 1)] as u16;
        }
    }
    for y in 0..FH {
        let (y0, y1) = (y.saturating_sub(1), (y + 1).min(FH - 1));
        for x in 0..FW {
            dst[y * FW + x] = ((tmp[y0 * FW + x] + tmp[y * FW + x] + tmp[y1 * FW + x]) / 9) as u8;
        }
    }
}

/// Size (in cells) of the largest 4-connected group of hit cells; `allowed` restricts the cells.
pub fn largest_component(hit: &[bool], allowed: Option<&[bool]>) -> usize {
    let mut seen = [false; GW * GH];
    let mut best = 0;
    let mut stack: Vec<usize> = Vec::new();
    for s in 0..GW * GH {
        if !hit[s] || seen[s] || allowed.is_some_and(|a| !a[s]) {
            continue;
        }
        seen[s] = true;
        stack.push(s);
        let mut n = 0;
        while let Some(c) = stack.pop() {
            n += 1;
            let (x, y) = (c % GW, c / GW);
            let mut push = |nc: usize| {
                if hit[nc] && !seen[nc] && !allowed.is_some_and(|a| !a[nc]) {
                    seen[nc] = true;
                    stack.push(nc);
                }
            };
            if x > 0 {
                push(c - 1);
            }
            if x + 1 < GW {
                push(c + 1);
            }
            if y > 0 {
                push(c - GW);
            }
            if y + 1 < GH {
                push(c + GW);
            }
        }
        best = best.max(n);
    }
    best
}

// ---------------------------------------------------------------- noise mask accumulation

/// Sums "this cell kept moving in this clip" over the sampled clips of one window, per phase.
pub struct MaskAcc {
    pub n: [u32; 2],
    pub freq: [Vec<u32>; 2],
    pub bright: [f64; 2],
    pub durs: [Vec<f32>; 2],
}

impl Default for MaskAcc {
    fn default() -> Self {
        MaskAcc { n: [0; 2], freq: [vec![0; MW * MH], vec![0; MW * MH]], bright: [0.0; 2], durs: [Vec::new(), Vec::new()] }
    }
}

pub struct PhaseMask {
    pub clips: u32,
    pub freq: Vec<u8>,
    pub bright: f64,
    pub dur: f64,
}

impl MaskAcc {
    pub fn add(&mut self, m: &Metrics) {
        if m.moving_cells.len() != MW * MH {
            return; // too few usable frame pairs
        }
        let ph = (m.phase as usize).min(1);
        self.n[ph] += 1;
        for (f, &c) in self.freq[ph].iter_mut().zip(&m.moving_cells) {
            *f += c as u32;
        }
        self.bright[ph] += m.bright as f64;
        self.durs[ph].push(m.dur as f32);
    }

    pub fn finish(&self, phase: usize, min_clips: usize) -> Option<PhaseMask> {
        let n = self.n[phase];
        if (n as usize) < min_clips {
            return None;
        }
        let mut d = self.durs[phase].clone();
        d.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        Some(PhaseMask {
            clips: n,
            freq: self.freq[phase].iter().map(|&c| ((c as f32 / n as f32) * 255.0).round() as u8).collect(),
            bright: self.bright[phase] / n as f64,
            dur: d[d.len() / 2] as f64,
        })
    }
}

// ---------------------------------------------------------------- ffmpeg

pub enum AnErr {
    Cancelled,
    Failed(String),
}

#[cfg(windows)]
fn hide_window(cmd: &mut Command) {
    use std::os::windows::process::CommandExt;
    cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
}
#[cfg(not(windows))]
fn hide_window(_cmd: &mut Command) {}

/// Reads exactly `buf.len()` bytes; `Ok(false)` on EOF (also in the middle of a frame).
fn read_frame(r: &mut impl Read, buf: &mut [u8]) -> std::io::Result<bool> {
    let mut got = 0;
    while got < buf.len() {
        match r.read(&mut buf[got..]) {
            Ok(0) => return Ok(false),
            Ok(n) => got += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(true)
}

/// Decodes `clip` and feeds its frames to the accumulator.
/// A broken tail does not matter as long as at least two frames arrived.
///
/// `keep_frame`: also return the frame at the motion peak in `Metrics::shot` (for the live view).
///
/// A clip whose header ffmpeg rejects because of the camera's empty second track is read from a repaired
/// temporary copy (see `mp4fix`); the original is never changed.
pub fn analyze_file_opts(ffmpeg: &str, clip: &Path, p: &Params, choose: Chooser, profile: bool, keep_frame: bool, cancel: &dyn Fn() -> bool) -> Result<Metrics, AnErr> {
    crate::mp4fix::with_repair(clip, |c| analyze_path(ffmpeg, c, p, choose, profile, keep_frame, cancel))
}

fn analyze_path(ffmpeg: &str, clip: &Path, p: &Params, choose: Chooser, profile: bool, keep_frame: bool, cancel: &dyn Fn() -> bool) -> Result<Metrics, AnErr> {
    let mut cmd = Command::new(ffmpeg);
    cmd.args(["-nostdin", "-nostats", "-v", "error", "-i"]).arg(clip);
    cmd.args(["-an", "-sn", "-vf", &format!("fps={},scale={FW}:{FH}:flags=area", p.fps.max(1))]);
    cmd.args(["-frames:v", &p.max_frames.to_string(), "-f", "rawvideo", "-pix_fmt", "rgb24", "pipe:1"]);
    cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    hide_window(&mut cmd);
    let mut child = cmd.spawn().map_err(|e| AnErr::Failed(format!("ffmpeg не запускается: {e}")))?;
    let mut out = child.stdout.take().expect("piped");
    let mut err = child.stderr.take().expect("piped");
    let err_reader = std::thread::spawn(move || {
        let mut s = String::new();
        let _ = err.read_to_string(&mut s);
        s
    });
    let child = Arc::new(Mutex::new(child));
    let timed_out = Arc::new(AtomicBool::new(false));
    let (tx, rx) = mpsc::channel::<()>();
    let watchdog = {
        let (child, timed_out) = (child.clone(), timed_out.clone());
        std::thread::spawn(move || {
            if let Err(RecvTimeoutError::Timeout) = rx.recv_timeout(CLIP_TIMEOUT) {
                timed_out.store(true, Ordering::SeqCst);
                let _ = child.lock().unwrap().kill();
            }
        })
    };

    let mut acc = ClipAcc::new(p, choose, profile);
    if keep_frame {
        acc = acc.keep_frame();
    }
    let mut buf = vec![0u8; NPIX * 3];
    let mut cancelled = false;
    loop {
        if cancel() {
            cancelled = true;
            let _ = child.lock().unwrap().kill();
            break;
        }
        match read_frame(&mut out, &mut buf) {
            Ok(true) => acc.push(&buf),
            _ => break,
        }
    }
    let _ = tx.send(());
    let _ = watchdog.join();
    let status = child.lock().unwrap().wait();
    let stderr = err_reader.join().unwrap_or_default();
    if cancelled {
        return Err(AnErr::Cancelled);
    }
    if timed_out.load(Ordering::SeqCst) {
        return Err(AnErr::Failed("ffmpeg завис (шара не отвечает?), остановлен через 180 с".into()));
    }
    let ok = status.map(|s| s.success()).unwrap_or(false);
    let m = acc.finish();
    match m {
        Some(m) if m.frames >= 2 || ok => Ok(m),
        _ => {
            let tail: String = stderr.trim().lines().last().unwrap_or("").chars().take(200).collect();
            Err(AnErr::Failed(if tail.is_empty() { "ffmpeg не вернул кадров".into() } else { tail }))
        }
    }
}

/// Size of the sharp zoom pieces the live view shows (RGB24).
pub const ZOOM_HI_W: usize = 320;
pub const ZOOM_HI_H: usize = 180;
const ZOOM_TIMEOUT: Duration = Duration::from_secs(15);

/// The live view's sharp zoom: two consecutive frames (`start` and one frame step later) cut out of the clip at
/// full resolution. The piece is `fw` x `fh` of the frame (shares 0..1) with its corner at (`fx`, `fy`) and is
/// returned as two RGB24 pictures of `ZOOM_HI_W` x `ZOOM_HI_H`: "was" and "became". Nothing is stored.
/// Costs one short ffmpeg run, so the caller asks for it rarely and never in parallel.
#[allow(clippy::too_many_arguments)]
pub fn grab_zoom_pair(ffmpeg: &str, clip: &Path, start: f64, fps: u32, fx: f32, fy: f32, fw: f32, fh: f32, cancel: &dyn Fn() -> bool) -> Result<(Vec<u8>, Vec<u8>), AnErr> {
    crate::mp4fix::with_repair(clip, |c| grab_zoom_at(ffmpeg, c, start, fps, (fx, fy, fw, fh), cancel))
}

fn grab_zoom_at(ffmpeg: &str, clip: &Path, start: f64, fps: u32, (fx, fy, fw, fh): (f32, f32, f32, f32), cancel: &dyn Fn() -> bool) -> Result<(Vec<u8>, Vec<u8>), AnErr> {
    let mut cmd = Command::new(ffmpeg);
    cmd.args(["-nostdin", "-nostats", "-v", "error"]);
    if start > 0.0 {
        cmd.args(["-ss", &format!("{start:.3}")]);
    }
    cmd.arg("-i").arg(clip);
    let vf = format!("fps={},crop=w=iw*{fw:.5}:h=ih*{fh:.5}:x=iw*{fx:.5}:y=ih*{fy:.5},scale={ZOOM_HI_W}:{ZOOM_HI_H}:flags=lanczos", fps.max(1));
    cmd.args(["-an", "-sn", "-vf", &vf, "-frames:v", "2", "-f", "rawvideo", "-pix_fmt", "rgb24", "pipe:1"]);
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
    let t0 = std::time::Instant::now();
    let (mut cancelled, mut timed_out) = (false, false);
    loop {
        match child.try_wait() {
            Ok(Some(_)) | Err(_) => break,
            Ok(None) => {
                if cancel() {
                    cancelled = true;
                } else if t0.elapsed() > ZOOM_TIMEOUT {
                    timed_out = true;
                }
                if cancelled || timed_out {
                    let _ = child.kill();
                    let _ = child.wait();
                    break;
                }
                std::thread::sleep(Duration::from_millis(15));
            }
        }
    }
    let bytes = out_reader.join().unwrap_or_default();
    let stderr = err_reader.join().unwrap_or_default();
    if cancelled {
        return Err(AnErr::Cancelled);
    }
    if timed_out {
        return Err(AnErr::Failed("ffmpeg завис при вырезке куска для зума".into()));
    }
    let size = ZOOM_HI_W * ZOOM_HI_H * 3;
    let mut frames = bytes.chunks_exact(size);
    match (frames.next(), frames.next()) {
        (Some(a), Some(b)) => Ok((a.to_vec(), b.to_vec())),
        _ => {
            let tail: String = stderr.trim().lines().last().unwrap_or("").chars().take(200).collect();
            Err(AnErr::Failed(if tail.is_empty() { "ffmpeg вернул меньше двух кадров".into() } else { tail }))
        }
    }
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

    /// A coloured (day) or grey (night) frame: a gradient background, sensor noise, optional squares.
    fn frame(rng: &mut Rng, night: bool, base: f32, squares: &[(usize, usize, usize)]) -> Vec<u8> {
        let mut rgb = vec![0u8; NPIX * 3];
        for y in 0..FH {
            for x in 0..FW {
                let mut v = base + (x as f32 / FW as f32) * 40.0 + (rng.next() - 0.5) * 6.0;
                for &(sx, sy, s) in squares {
                    if x >= sx && x < sx + s && y >= sy && y < sy + s {
                        v += 90.0;
                    }
                }
                let v = v.clamp(0.0, 255.0);
                let i = (y * FW + x) * 3;
                if night {
                    rgb[i] = v as u8;
                    rgb[i + 1] = v as u8;
                    rgb[i + 2] = v as u8;
                } else {
                    rgb[i] = (v + 12.0).min(255.0) as u8;
                    rgb[i + 1] = v as u8;
                    rgb[i + 2] = (v - 12.0).max(0.0) as u8;
                }
            }
        }
        rgb
    }

    fn open(_phase: u8) -> Arc<Selected> {
        Arc::new(Selected::build(None, &Zones { noise: vec![false; MW * MH], plaus: vec![false; MW * MH], ..Default::default() }))
    }

    fn run(frames: Vec<Vec<u8>>, choose: Chooser, profile: bool) -> Metrics {
        let p = Params::default();
        let mut acc = ClipAcc::new(&p, choose, profile);
        for f in &frames {
            acc.push(f);
        }
        acc.finish().unwrap()
    }

    #[test]
    fn static_scene_has_no_motion_and_is_day() {
        let mut rng = Rng(1);
        let m = run((0..20).map(|_| frame(&mut rng, false, 100.0, &[])).collect(), &open, false);
        assert_eq!(m.phase, 0);
        assert_eq!(m.pairs, 19);
        assert!(m.m_out_max < 0.003, "sensor noise stays under the static threshold: {}", m.m_out_max);
        assert_eq!(m.blob_max, 0.0);
        assert_eq!(m.flashes, 0);
        assert_eq!(m.map.len(), GW * GH);
    }

    #[test]
    fn a_walking_square_is_a_blob_and_leaves_a_trace_on_the_map() {
        let mut rng = Rng(2);
        let frames: Vec<_> = (0..20).map(|i| frame(&mut rng, false, 100.0, &[(20 + i * 8, 60, 40)])).collect();
        let m = run(frames, &open, false);
        assert!(m.m_out_max > 0.01, "{}", m.m_out_max);
        assert!(m.blob_max > 0.01, "{}", m.blob_max);
        assert!(m.map.iter().any(|&v| v > 20), "the path of the square is on the map");
        assert!(m.peak >= 1.0);
    }

    #[test]
    fn a_short_burst_is_visible_on_the_peak_map_though_the_clip_average_hides_it() {
        let mut rng = Rng(11);
        // 40 frames, a bright square in frame 20 only: two pairs of 39 see it
        let mut frames: Vec<_> = (0..40).map(|_| frame(&mut rng, false, 100.0, &[])).collect();
        frames[20] = frame(&mut rng, false, 100.0, &[(100, 60, 40)]);
        let m = run(frames, &open, false);
        let cell = 7 * GW + 11; // the square covers x 100..140, y 60..100 = cells 10..13 x 6..9
        assert!(m.m_out_max > 0.01 && m.blob_max > 0.01);
        assert!(m.map[cell] < 25, "averaged over the clip the burst is faint: {}", m.map[cell]);
        assert!(m.peak_map[cell] >= 200, "at the peak the cell is plainly moving: {}", m.peak_map[cell]);
        assert_eq!(m.peak_map[GW + 1], 0, "a quiet corner stays empty");
        assert_eq!(m.hit_pairs, 2, "the burst lasts two pairs");
    }

    #[test]
    fn the_live_view_gets_the_frame_of_the_peak_and_costs_nothing_otherwise() {
        let mut rng = Rng(9);
        // a quiet clip with one jump of a bright square at frame 7
        let mut frames: Vec<_> = (0..12).map(|_| frame(&mut rng, false, 100.0, &[])).collect();
        frames[7] = frame(&mut rng, false, 100.0, &[(100, 60, 40)]);
        let p = Params::default();
        let mut keep = ClipAcc::new(&p, &open, false).keep_frame();
        let mut plain = ClipAcc::new(&p, &open, false);
        for f in &frames {
            keep.push(f);
            plain.push(f);
        }
        let (k, q) = (keep.finish().unwrap(), plain.finish().unwrap());
        assert!(q.shot.is_empty(), "no copy unless asked");
        assert_eq!(k.shot.len(), NPIX * 3);
        assert_eq!(k.peak, 7.0, "the square appears at second 7");
        assert_eq!(k.shot, frames[7], "the copy is the frame of the peak");
        assert_eq!(k.m_out_max, q.m_out_max, "keeping a frame changes no numbers");
    }

    #[test]
    fn infrared_switch_is_a_flash_and_not_motion() {
        let mut rng = Rng(3);
        let mut frames: Vec<_> = (0..6).map(|_| frame(&mut rng, false, 120.0, &[])).collect();
        frames.extend((0..6).map(|_| frame(&mut rng, true, 40.0, &[])));
        let m = run(frames, &open, false);
        assert_eq!(m.flashes, 1);
        assert!(m.m_out_max < 0.003, "{}", m.m_out_max);
        assert_eq!(m.phase, 0, "phase follows the first frame");
    }

    #[test]
    fn grey_dark_picture_is_night() {
        let mut rng = Rng(4);
        let m = run((0..4).map(|_| frame(&mut rng, true, 60.0, &[])).collect(), &open, false);
        assert_eq!(m.phase, 1);
        assert!(is_night(2.0, 120.0) && is_night(30.0, 10.0) && !is_night(30.0, 120.0));
    }

    #[test]
    fn global_brightness_drift_is_ignored() {
        let mut rng = Rng(5);
        let frames: Vec<_> = (0..20).map(|i| frame(&mut rng, false, 100.0 + i as f32 * 0.7, &[])).collect();
        let m = run(frames, &open, false);
        assert!(m.m_out_max < 0.003, "clouds are not motion: {}", m.m_out_max);
        assert_eq!(m.flashes, 0);
    }

    #[test]
    fn moving_cells_in_the_mask_do_not_count() {
        let mut rng = Rng(6);
        // The square oscillates in place: the "tree".
        let frames: Vec<_> = (0..24).map(|i| frame(&mut rng, false, 100.0, &[(100 + (i % 2) * 12, 40, 30)])).collect();
        let loud = run(frames.clone(), &open, false);
        // Profile mode: which cells keep moving?
        let prof = run(frames.clone(), &open, true);
        assert_eq!(prof.moving_cells.len(), MW * MH);
        let mut acc = MaskAcc::default();
        for _ in 0..20 {
            acc.add(&prof);
        }
        let pm = acc.finish(0, 12).expect("enough clips");
        let p = Params::default();
        let mask = mask_from_freq(&pm.freq, &p);
        assert!(mask.iter().filter(|&&b| b).count() > 100, "the oscillating area is masked");
        let masked = Arc::new(Selected::build(Some(&mask), &Zones { noise: vec![false; MW * MH], plaus: vec![false; MW * MH], ..Default::default() }));
        let m = run(frames, &|_| masked.clone(), false);
        assert!(loud.m_out_max > 0.01 && m.m_out_max < 0.003, "loud {} masked {}", loud.m_out_max, m.m_out_max);
        assert!(m.blob_max < loud.blob_max);
    }

    #[test]
    fn zones_restrict_motion_and_noise_zones_hide_it() {
        let zones = rasterize_zones(r#"[{"kind":"plausible","points":[[0,0.5],[1,0.5],[1,1],[0,1]]},{"kind":"noise","points":[[0,0],[0.3,0],[0.3,0.5],[0,0.5]]}]"#);
        assert!(zones.has_plaus && zones.has_noise);
        let sel = Arc::new(Selected::build(None, &zones));
        assert!(sel.cover > 0.1 && sel.cover < 0.2, "{}", sel.cover);
        assert!(sel.plaus_area > 0 && sel.plaus_area < sel.out_area);
        let mut rng = Rng(7);
        // Square in the plausible lower half, then one in the noise corner.
        let low: Vec<_> = (0..12).map(|i| frame(&mut rng, false, 100.0, &[(100 + i * 6, 120, 30)])).collect();
        let m = run(low, &|_| sel.clone(), false);
        assert!(m.zp_max.unwrap() > 0.01 && m.zblob_max.unwrap() > 0.005, "{:?} {:?}", m.zp_max, m.zblob_max);
        let corner: Vec<_> = (0..12).map(|i| frame(&mut rng, false, 100.0, &[(5 + i * 3, 10, 30)])).collect();
        let m = run(corner, &|_| sel.clone(), false);
        assert!(m.m_out_max < 0.003, "motion in a noise zone is hidden: {}", m.m_out_max);
    }

    /// A "not noise" zone lifts the automatic mask where the user says people walk; outside it the mask stays,
    /// and a noise zone drawn over it still wins.
    #[test]
    fn a_clear_zone_lifts_the_auto_mask_only_inside_itself() {
        let mut mask = vec![false; MW * MH];
        mask.iter_mut().for_each(|b| *b = true); // the profile hid the whole picture
        let none = Zones { noise: vec![false; MW * MH], plaus: vec![false; MW * MH], ..Default::default() };
        let all_hidden = Selected::build(Some(&mask), &none);
        assert_eq!(all_hidden.out_area, 0);
        let zones = rasterize_zones(r#"[{"kind":"clear","points":[[0,0.5],[1,0.5],[1,1],[0,1]]}]"#);
        assert!(zones.has_clear && !zones.has_noise && !zones.has_plaus);
        let sel = Arc::new(Selected::build(Some(&mask), &zones));
        assert!(sel.cover > 0.4 && sel.cover < 0.6, "the upper half stays masked: {}", sel.cover);
        let mut rng = Rng(9);
        let low: Vec<_> = (0..12).map(|i| frame(&mut rng, false, 100.0, &[(100 + i * 6, 120, 30)])).collect();
        let m = run(low, &|_| sel.clone(), false);
        assert!(m.m_out_max > 0.01, "motion in the lifted part counts again: {}", m.m_out_max);
        let high: Vec<_> = (0..12).map(|i| frame(&mut rng, false, 100.0, &[(100 + i * 6, 10, 30)])).collect();
        let m = run(high, &|_| sel.clone(), false);
        assert!(m.m_out_max < 0.003, "the rest is still masked: {}", m.m_out_max);
        // a noise zone over the lifted part hides it again
        let both = rasterize_zones(r#"[{"kind":"clear","points":[[0,0.5],[1,0.5],[1,1],[0,1]]},{"kind":"noise","points":[[0,0.5],[1,0.5],[1,1],[0,1]]}]"#);
        assert_eq!(Selected::build(Some(&mask), &both).out_area, 0, "noise wins over clear");
    }

    #[test]
    fn components_are_four_connected() {
        let mut hit = vec![false; GW * GH];
        for c in [0, 1, GW, GW + 1, 100, 102] {
            hit[c] = true;
        }
        assert_eq!(largest_component(&hit, None), 4);
        let allowed = vec![false; GW * GH];
        assert_eq!(largest_component(&hit, Some(&allowed)), 0);
    }

    #[test]
    fn parameter_text_changes_with_a_threshold() {
        let a = Params::default();
        let b = Params { thr_day: 20, ..Default::default() };
        assert_ne!(crate::db::fnv_hex(&[a.text().as_bytes()]), crate::db::fnv_hex(&[b.text().as_bytes()]));
    }
}
