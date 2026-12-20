//! Scene structure of one frame (an edge map) and the math that finds epoch boundaries.
//!
//! One frame per day goes through ffmpeg as a 128x72 RGB picture. From it we keep an
//! edge map at 64x36 ("where the furniture, paths and horizon are"): it ignores light
//! level and colour, so the same place on a sunny and on a cloudy day looks alike.
//! Two days are compared by normalized correlation of blurred edge maps (1 = same
//! scene, 0 = unrelated). A boundary candidate is a place where the days just before
//! it look much less like the days just after it than like each other.

pub const RAW_W: usize = 128;
pub const RAW_H: usize = 72;
pub const EW: usize = 64;
pub const EH: usize = 36;
/// Days on each side of a gap that are compared (smoothing against single odd days:
/// a person in the frame, fog, a dirty lens).
pub const WINDOW: usize = 3;
/// Suggested boundaries closer than this (days) are merged into the strongest one;
/// the stricter the level, the longer an epoch has to be (a camera that is being nudged
/// every few days is one epoch, not ten).
pub fn min_apart_days(level: u8) -> i64 {
    match level {
        0 => 30,
        1 => 14,
        _ => 7,
    }
}

pub struct Features {
    pub edges: Vec<u8>,
    /// Mean brightness 0..255.
    pub bright: f32,
    /// Mean colour spread 0..255; near 0 = infrared (grey) picture.
    pub sat: f32,
}

/// `rgb` = RAW_W*RAW_H*3 bytes.
pub fn features(rgb: &[u8]) -> Option<Features> {
    let n = RAW_W * RAW_H;
    if rgb.len() != n * 3 {
        return None;
    }
    let mut gray = vec![0f32; n];
    let (mut sum, mut spread) = (0f64, 0f64);
    for i in 0..n {
        let (r, g, b) = (rgb[3 * i] as f32, rgb[3 * i + 1] as f32, rgb[3 * i + 2] as f32);
        gray[i] = 0.299 * r + 0.587 * g + 0.114 * b;
        sum += gray[i] as f64;
        spread += (r.max(g).max(b) - r.min(g).min(b)) as f64;
    }
    let mut mag = vec![0f32; n];
    for y in 1..RAW_H - 1 {
        for x in 1..RAW_W - 1 {
            let p = |dx: usize, dy: usize| gray[(y + dy - 1) * RAW_W + (x + dx - 1)];
            let gx = -p(0, 0) + p(2, 0) - 2.0 * p(0, 1) + 2.0 * p(2, 1) - p(0, 2) + p(2, 2);
            let gy = -p(0, 0) - 2.0 * p(1, 0) - p(2, 0) + p(0, 2) + 2.0 * p(1, 2) + p(2, 2);
            mag[y * RAW_W + x] = (gx * gx + gy * gy).sqrt();
        }
    }
    let mut pooled = vec![0f32; EW * EH];
    for y in 0..EH {
        for x in 0..EW {
            let (a, b) = (2 * y * RAW_W + 2 * x, (2 * y + 1) * RAW_W + 2 * x);
            pooled[y * EW + x] = (mag[a] + mag[a + 1] + mag[b] + mag[b + 1]) / 4.0;
        }
    }
    let mean = pooled.iter().sum::<f32>() / pooled.len() as f32;
    let edges = if mean < 1.0 {
        vec![0u8; EW * EH] // featureless picture (black, covered lens)
    } else {
        pooled.iter().map(|v| (v / (mean * 4.0) * 255.0).min(255.0) as u8).collect()
    };
    Some(Features { edges, bright: (sum / n as f64) as f32, sat: (spread / n as f64) as f32 })
}

fn box3(a: &[f32]) -> Vec<f32> {
    let mut out = vec![0f32; a.len()];
    for y in 0..EH {
        for x in 0..EW {
            let (mut s, mut c) = (0f32, 0f32);
            for yy in y.saturating_sub(1)..=(y + 1).min(EH - 1) {
                for xx in x.saturating_sub(1)..=(x + 1).min(EW - 1) {
                    s += a[yy * EW + xx];
                    c += 1.0;
                }
            }
            out[y * EW + x] = s / c;
        }
    }
    out
}

/// Weight of the middle of the frame when two days are compared. People, parked cars and
/// things put on a table show up in the middle; the walls, the horizon and the furniture at
/// the frame edges say where the camera stands. 1.0 would compare all places equally.
pub const CENTER_WEIGHT: f32 = 0.15;

/// Weight of the cell (x, y) of the 64x36 map: `centre` in the middle, 1.0 near the edges,
/// a smooth ramp in between (a rectangle covering ~45 % of each side is "the middle").
fn cell_weight(x: usize, y: usize, centre: f32) -> f32 {
    let dx = ((x as f32 + 0.5) / EW as f32 - 0.5).abs() * 2.0;
    let dy = ((y as f32 + 0.5) / EH as f32 - 0.5).abs() * 2.0;
    let t = ((dx.max(dy) - 0.45) / 0.35).clamp(0.0, 1.0);
    centre + (1.0 - centre) * t * t * (3.0 - 2.0 * t)
}

/// Blurred, edge-weighted, zero-mean, unit-length vector: the dot product of two of them is
/// their (weighted) correlation.
pub fn prepare(edges: &[u8]) -> Vec<f32> {
    prepare_with(edges, CENTER_WEIGHT)
}

pub fn prepare_with(edges: &[u8], centre: f32) -> Vec<f32> {
    if edges.len() != EW * EH {
        return vec![0.0; EW * EH];
    }
    let mut a: Vec<f32> = edges.iter().map(|&v| v as f32).collect();
    a = box3(&box3(&a));
    for (i, v) in a.iter_mut().enumerate() {
        *v *= cell_weight(i % EW, i / EW, centre);
    }
    let mean = a.iter().sum::<f32>() / a.len() as f32;
    a.iter_mut().for_each(|v| *v -= mean);
    let norm = a.iter().map(|v| v * v).sum::<f32>().sqrt();
    if norm < 1e-3 {
        return vec![0.0; a.len()];
    }
    a.iter_mut().for_each(|v| *v /= norm);
    a
}

pub fn sim(a: &[f32], b: &[f32]) -> f32 {
    a.iter().zip(b).map(|(x, y)| x * y).sum::<f32>().clamp(-1.0, 1.0)
}

pub struct DayVec {
    pub day: i64,
    pub v: Vec<f32>,
}

/// Numbers describing the gap in front of `days[idx]` (the first day on the right).
#[derive(Clone, Debug)]
pub struct Gap {
    /// Index of the first day on the right in the day list.
    #[allow(dead_code)]
    pub idx: usize,
    pub day: i64,
    pub prev_day: i64,
    /// Similarity of the two neighbouring days.
    pub adj: f32,
    /// Median similarity between the days before and the days after.
    pub across: f32,
    /// Median similarity inside each side: how alike the days are to each other normally.
    pub within: f32,
}

fn median(v: &mut Vec<f32>) -> Option<f32> {
    if v.is_empty() {
        return None;
    }
    v.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let m = v.len() / 2;
    Some(if v.len() % 2 == 1 { v[m] } else { (v[m - 1] + v[m]) / 2.0 })
}

/// Baseline "within" similarity when a side has a single day.
const WITHIN_DEFAULT: f32 = 0.85;

pub fn gap_at(days: &[DayVec], r: usize) -> Gap {
    let l0 = r.saturating_sub(WINDOW);
    let r1 = (r + WINDOW).min(days.len());
    let (left, right) = (&days[l0..r], &days[r..r1]);
    let mut across = Vec::with_capacity(WINDOW * WINDOW);
    for a in left {
        for b in right {
            across.push(sim(&a.v, &b.v));
        }
    }
    let mut within = Vec::new();
    for side in [left, right] {
        for i in 0..side.len() {
            for j in i + 1..side.len() {
                within.push(sim(&side[i].v, &side[j].v));
            }
        }
    }
    Gap {
        idx: r,
        day: days[r].day,
        prev_day: days[r - 1].day,
        adj: sim(&days[r - 1].v, &days[r].v),
        across: median(&mut across).unwrap_or(0.0),
        within: median(&mut within).unwrap_or(WITHIN_DEFAULT),
    }
}

/// Every gap between consecutive days (len = days - 1).
pub fn gaps(days: &[DayVec]) -> Vec<Gap> {
    (1..days.len()).map(|r| gap_at(days, r)).collect()
}

/// (max across, min within-minus-across) for a sensitivity level 0 (only glaring changes)
/// .. 5 (eager). The across-threshold follows the camera's own noise: how far below its
/// typical similarity a gap must fall (k robust standard deviations), capped by an absolute
/// value. Cameras whose days always differ (people, fog, PTZ) get a lower threshold than
/// steady ones.
pub fn thresholds(gaps: &[Gap], level: u8) -> (f32, f32) {
    let (k, cap, floor, min_drop) = match level.min(5) {
        0 => (6.0, 0.32, 0.08, 0.40),
        1 => (4.5, 0.45, 0.15, 0.30),
        2 => (3.5, 0.55, 0.20, 0.25),
        3 => (3.0, 0.62, 0.25, 0.20),
        4 => (2.5, 0.68, 0.30, 0.15),
        _ => (2.0, 0.75, 0.35, 0.10),
    };
    if gaps.len() < 8 {
        return (cap - 0.1, min_drop); // too few days to know the camera's noise
    }
    let mut across: Vec<f32> = gaps.iter().map(|g| g.across).collect();
    let base = median(&mut across).unwrap_or(0.7);
    let mut dev: Vec<f32> = gaps.iter().map(|g| (g.across - base).abs()).collect();
    let spread = (median(&mut dev).unwrap_or(0.05) * 1.4826).max(0.04);
    // The floor keeps a camera that changes all the time (wide spread) from losing every boundary.
    ((base - k * spread).clamp(floor, cap), min_drop)
}

/// Indices into `gaps` that look like a change of scene. Neighbouring hits are collapsed
/// to the lowest one.
pub fn candidates(gaps: &[Gap], level: u8) -> Vec<usize> {
    let (max_across, min_drop) = thresholds(gaps, level);
    let apart = min_apart_days(level.min(5));
    let mut hits: Vec<usize> = (0..gaps.len()).filter(|&i| gaps[i].across < max_across && gaps[i].within - gaps[i].across > min_drop).collect();
    hits.sort_by(|&a, &b| gaps[a].across.partial_cmp(&gaps[b].across).unwrap_or(std::cmp::Ordering::Equal));
    let mut picked: Vec<usize> = Vec::new();
    for h in hits {
        // Two boundaries within a few days are one change (the camera was being moved).
        if picked.iter().all(|&p| p.abs_diff(h) > WINDOW && (gaps[p].day - gaps[h].day).abs() >= apart) {
            picked.push(h);
        }
    }
    // The window blurs the place by a day or two: take the gap where the two neighbouring
    // days differ most among the nearby gaps that are nearly as low.
    let mut refined: Vec<usize> = picked
        .iter()
        .map(|&p| {
            let (lo, hi) = (p.saturating_sub(WINDOW - 1), (p + WINDOW - 1).min(gaps.len() - 1));
            (lo..=hi)
                .filter(|&j| gaps[j].across <= gaps[p].across + 0.15)
                .min_by(|&a, &b| gaps[a].adj.partial_cmp(&gaps[b].adj).unwrap_or(std::cmp::Ordering::Equal))
                .unwrap_or(p)
        })
        .collect();
    refined.sort_unstable();
    refined.dedup();
    refined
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

    /// A made-up scene: a few rectangles of different brightness; `shift` moves them.
    fn picture(seed: u64, shift: usize, noise: f32) -> Vec<u8> {
        let mut rng = Rng(seed);
        let mut img = vec![60f32; RAW_W * RAW_H];
        for _ in 0..8 {
            let (x0, y0) = ((rng.next() * 90.0) as usize, (rng.next() * 45.0) as usize);
            let (w, h, v) = (12 + (rng.next() * 25.0) as usize, 8 + (rng.next() * 18.0) as usize, 20.0 + rng.next() * 200.0);
            for y in y0..(y0 + h).min(RAW_H) {
                for x in (x0 + shift)..(x0 + shift + w).min(RAW_W) {
                    img[y * RAW_W + x] = v;
                }
            }
        }
        let mut noise_rng = Rng(seed ^ 0x9e3779b97f4a7c15 ^ shift as u64);
        let mut rgb = Vec::with_capacity(img.len() * 3);
        for v in img {
            let v = (v + (noise_rng.next() - 0.5) * noise).clamp(0.0, 255.0) as u8;
            rgb.extend_from_slice(&[v, v, v]);
        }
        rgb
    }

    fn vec_of(seed: u64, shift: usize, noise: f32) -> Vec<f32> {
        prepare(&features(&picture(seed, shift, noise)).unwrap().edges)
    }

    #[test]
    fn same_scene_is_similar_other_scene_is_not() {
        let a = vec_of(1, 0, 6.0);
        assert!(sim(&a, &a) > 0.999);
        assert!(sim(&a, &vec_of(1, 0, 14.0)) > 0.8, "noise only");
        assert!(sim(&a, &vec_of(1, 1, 6.0)) > 0.7, "shifted by one pixel");
        assert!(sim(&a, &vec_of(2, 0, 6.0)) < 0.4, "different scene");
    }

    /// The same scene with a bright rectangle (a person, a thing on the table) at (x0, y0).
    fn with_blob(seed: u64, x0: usize, y0: usize) -> Vec<u8> {
        let mut rgb = picture(seed, 0, 6.0);
        for y in y0..y0 + 18 {
            for x in x0..x0 + 12 {
                let i = (y * RAW_W + x) * 3;
                rgb[i..i + 3].copy_from_slice(&[250, 20, 20]);
            }
        }
        features(&rgb).unwrap().edges
    }

    #[test]
    fn a_person_in_the_middle_matters_less_than_a_change_at_the_edges() {
        let base = features(&picture(1, 0, 6.0)).unwrap().edges;
        let centre = with_blob(1, 58, 27); // middle of the 128x72 frame
        let edge = with_blob(1, 2, 2); // top-left corner
        let weighted = |a: &[u8], b: &[u8]| sim(&prepare(a), &prepare(b));
        let plain = |a: &[u8], b: &[u8]| sim(&prepare_with(a, 1.0), &prepare_with(b, 1.0));
        assert!(weighted(&base, &centre) > plain(&base, &centre), "centre weighting must forgive a person in the middle");
        assert!(weighted(&base, &centre) > 0.8, "{}", weighted(&base, &centre));
        assert!(weighted(&base, &edge) < weighted(&base, &centre), "a change at the edge counts more than the same one in the middle");
    }

    #[test]
    fn lower_sensitivity_never_finds_more_boundaries() {
        let mut days = Vec::new();
        for i in 0..90usize {
            let seed = 1 + (i / 15) as u64 % 3; // a new scene every 15 days
            days.push(DayVec { day: 2000 + i as i64, v: vec_of(seed, i % 2, 8.0) });
        }
        let g = gaps(&days);
        let n = |level| candidates(&g, level).len();
        assert!(n(0) <= n(1) && n(1) <= n(2) && n(2) <= n(3) && n(3) <= n(5), "{} {} {} {} {}", n(0), n(1), n(2), n(3), n(5));
        // level 0 keeps boundaries at least a month apart
        let d0: Vec<i64> = candidates(&g, 0).iter().map(|&i| g[i].day).collect();
        assert!(d0.windows(2).all(|w| (w[1] - w[0]).abs() >= 30), "{d0:?}");
    }

    #[test]
    fn flat_picture_has_no_features() {
        let f = features(&vec![128u8; RAW_W * RAW_H * 3]).unwrap();
        assert!(f.edges.iter().all(|&e| e == 0));
        assert!(prepare(&f.edges).iter().all(|&v| v == 0.0));
        assert!(f.sat < 0.5, "grey picture has no colour spread");
    }

    #[test]
    fn finds_changes_of_scene_and_ignores_a_single_odd_day() {
        // 12 days of scene 1, 12 of scene 2, 12 of scene 1 again; day 5 is an odd one (other scene)
        let mut days = Vec::new();
        for i in 0..36usize {
            let seed = if (12..24).contains(&i) { 2 } else { 1 };
            let seed = if i == 5 { 3 } else { seed };
            days.push(DayVec { day: 1000 + i as i64, v: vec_of(seed, i % 2, 8.0) });
        }
        let g = gaps(&days);
        assert_eq!(g.len(), 35);
        let found: Vec<i64> = candidates(&g, 3).iter().map(|&i| g[i].day).collect();
        assert_eq!(found, vec![1012, 1024], "boundaries at the scene changes only: {found:?}");
        // the odd day is not a boundary at any sensitivity but the most eager one
        assert!(!candidates(&g, 2).iter().any(|&i| g[i].day == 1005 || g[i].day == 1006));
    }
}
