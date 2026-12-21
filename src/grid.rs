//! The picture an AI model is shown: up to nine clips in a 3x3 grid, each cell a crop around
//! the object the detector saw (or around the motion blob, or the whole frame), with a big
//! number in its corner. One frame per clip: the second of the detector's best box, else the
//! motion peak. Frames are read at 1280x720 so a small animal keeps its detail after cropping.

use crate::motion::AnErr;
use std::io::{Read, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

pub const SW: usize = 1280;
pub const SH: usize = 720;
pub const CW: usize = 256;
pub const CH: usize = 192;
const GAP: usize = 4;
pub const GW: usize = 3 * CW + 4 * GAP;
pub const GH: usize = 3 * CH + 4 * GAP;

#[cfg(windows)]
fn hide_window(cmd: &mut Command) {
    use std::os::windows::process::CommandExt;
    cmd.creation_flags(0x0800_0000);
}
#[cfg(not(windows))]
fn hide_window(_cmd: &mut Command) {}

/// Runs ffmpeg with optional stdin, collects stdout; time limit and cancel.
pub(crate) fn run(ffmpeg: &str, args: &[String], input: Option<Vec<u8>>, limit: Duration, cancel: &dyn Fn() -> bool) -> Result<(Vec<u8>, bool, String), AnErr> {
    let mut cmd = Command::new(ffmpeg);
    cmd.args(args).stdin(if input.is_some() { Stdio::piped() } else { Stdio::null() }).stdout(Stdio::piped()).stderr(Stdio::piped());
    hide_window(&mut cmd);
    let mut child = cmd.spawn().map_err(|e| AnErr::Failed(format!("ffmpeg не запускается: {e}")))?;
    if let (Some(data), Some(mut sin)) = (input, child.stdin.take()) {
        std::thread::spawn(move || {
            let _ = sin.write_all(&data);
        });
    }
    let mut out = child.stdout.take().expect("piped");
    let mut err = child.stderr.take().expect("piped");
    let ro = std::thread::spawn(move || {
        let mut v = Vec::new();
        let _ = out.read_to_end(&mut v);
        v
    });
    let re = std::thread::spawn(move || {
        let mut s = String::new();
        let _ = err.read_to_string(&mut s);
        s
    });
    let t0 = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(s)) => break Some(s),
            Ok(None) => {
                let c = cancel();
                if c || t0.elapsed() > limit {
                    let _ = child.kill();
                    let _ = child.wait();
                    let _ = ro.join();
                    let _ = re.join();
                    return Err(if c { AnErr::Cancelled } else { AnErr::Failed("ffmpeg завис (шара не отвечает?)".into()) });
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(_) => break None,
        }
    };
    let bytes = ro.join().unwrap_or_default();
    let stderr = re.join().unwrap_or_default();
    let tail: String = stderr.trim().lines().last().unwrap_or("").chars().take(200).collect();
    Ok((bytes, status.map(|s| s.success()).unwrap_or(false), tail))
}

/// One RGB frame 1280x720 at second `t` (falls back to the first frame of the clip).
/// A clip with the camera's empty second track is read from a repaired temporary copy (see `mp4fix`).
pub fn grab_one(ffmpeg: &str, clip: &Path, t: f64, cancel: &dyn Fn() -> bool) -> Result<Vec<u8>, AnErr> {
    crate::mp4fix::with_repair(clip, |c| grab_one_at(ffmpeg, c, t, cancel))
}

fn grab_one_at(ffmpeg: &str, clip: &Path, t: f64, cancel: &dyn Fn() -> bool) -> Result<Vec<u8>, AnErr> {
    let mut last = String::new();
    for seek in [t.max(0.0), 0.0] {
        let mut args: Vec<String> = ["-nostdin", "-nostats", "-v", "error"].iter().map(|s| s.to_string()).collect();
        if seek > 0.0 {
            args.extend(["-ss".to_string(), format!("{seek:.1}")]);
        }
        args.extend(["-i".to_string(), clip.display().to_string()]);
        args.extend(["-an", "-sn", "-frames:v", "1", "-vf"].iter().map(|s| s.to_string()));
        args.push(format!("scale={SW}:{SH}:flags=area"));
        args.extend(["-f", "rawvideo", "-pix_fmt", "rgb24", "pipe:1"].iter().map(|s| s.to_string()));
        let (bytes, _ok, tail) = run(ffmpeg, &args, None, Duration::from_secs(90), cancel)?;
        if bytes.len() >= SW * SH * 3 {
            return Ok(bytes[..SW * SH * 3].to_vec());
        }
        last = if tail.is_empty() { "ffmpeg не вернул кадр".into() } else { tail };
        if seek == 0.0 {
            break;
        }
    }
    Err(AnErr::Failed(last))
}

/// A JPEG file -> RGB, `w` pixels wide (height keeps the proportions); returns (pixels, height).
pub fn decode_jpeg(ffmpeg: &str, file: &Path, w: usize) -> Result<(Vec<u8>, usize), String> {
    let args: Vec<String> = ["-nostdin", "-nostats", "-v", "error", "-i", &file.display().to_string(), "-frames:v", "1", "-vf", &format!("scale={w}:-2:flags=area"), "-f", "rawvideo", "-pix_fmt", "rgb24", "pipe:1"]
        .iter()
        .map(|s| s.to_string())
        .collect();
    match run(ffmpeg, &args, None, Duration::from_secs(30), &|| false) {
        Ok((b, _, _)) if b.len() >= w * 3 * 16 => {
            let h = b.len() / (w * 3);
            Ok((b[..w * h * 3].to_vec(), h))
        }
        Ok((_, _, tail)) => Err(format!("кадр не прочитан: {tail}")),
        Err(AnErr::Failed(m)) => Err(m),
        Err(AnErr::Cancelled) => Err("остановлено".into()),
    }
}

/// RGB `w`x`h` -> JPEG (quality ≈ 85).
pub fn encode_jpeg(ffmpeg: &str, rgb: &[u8], w: usize, h: usize) -> Result<Vec<u8>, String> {
    let args: Vec<String> = ["-nostdin", "-nostats", "-v", "error", "-f", "rawvideo", "-pix_fmt", "rgb24", "-s", &format!("{w}x{h}"), "-i", "pipe:0", "-frames:v", "1", "-q:v", "3", "-f", "mjpeg", "pipe:1"]
        .iter()
        .map(|s| s.to_string())
        .collect();
    match run(ffmpeg, &args, Some(rgb.to_vec()), Duration::from_secs(30), &|| false) {
        Ok((b, true, _)) if b.len() > 100 => Ok(b),
        Ok((_, _, tail)) => Err(format!("JPEG не получился: {tail}")),
        Err(AnErr::Failed(m)) => Err(m),
        Err(AnErr::Cancelled) => Err("остановлено".into()),
    }
}

/// RGB `w`x`h` -> PNG.
pub fn encode_png(ffmpeg: &str, rgb: &[u8], w: usize, h: usize) -> Result<Vec<u8>, String> {
    let args: Vec<String> = ["-nostdin", "-nostats", "-v", "error", "-f", "rawvideo", "-pix_fmt", "rgb24", "-s", &format!("{w}x{h}"), "-i", "pipe:0", "-frames:v", "1", "-c:v", "png", "-f", "image2pipe", "pipe:1"]
        .iter()
        .map(|s| s.to_string())
        .collect();
    match run(ffmpeg, &args, Some(rgb.to_vec()), Duration::from_secs(30), &|| false) {
        Ok((b, true, _)) if b.len() > 50 => Ok(b),
        Ok((_, _, tail)) => Err(format!("PNG не получился: {tail}")),
        Err(AnErr::Failed(m)) => Err(m),
        Err(AnErr::Cancelled) => Err("остановлено".into()),
    }
}

// ---------------------------------------------------------------- cropping and the grid

/// Area to show, in pixels of the 1280x720 frame: (x, y, w, h).
pub fn crop_rect(bbox: Option<[f32; 4]>, hot: Option<(f32, f32)>) -> (usize, usize, usize, usize) {
    let (fw, fh) = (SW as f32, SH as f32);
    let (cx, cy, h) = if let Some(b) = bbox.filter(|b| b[2] > b[0] && b[3] > b[1]) {
        let (bw, bh) = ((b[2] - b[0]) * fw, (b[3] - b[1]) * fh);
        let h = (bh * 2.2).max(bw * 2.2 * 0.75).max(0.40 * fh).min(fh);
        ((b[0] + b[2]) / 2.0 * fw, (b[1] + b[3]) / 2.0 * fh, h)
    } else if let Some((x, y)) = hot {
        (x * fw, y * fh, 0.6 * fh)
    } else {
        return (0, 0, SW, SH);
    };
    let mut w = h * 4.0 / 3.0;
    let mut h = h;
    if w > fw {
        w = fw;
        h = w * 0.75;
    }
    let x = (cx - w / 2.0).clamp(0.0, fw - w);
    let y = (cy - h / 2.0).clamp(0.0, fh - h);
    (x as usize, y as usize, (w as usize).max(1), (h as usize).max(1))
}

/// Centre of the hottest 3x3 cells of a 32x18 motion map (shares of the frame).
pub fn hot_spot(map: &[u8]) -> Option<(f32, f32)> {
    if map.len() < 32 * 18 {
        return None;
    }
    let mut best = (0u32, 0usize, 0usize);
    for y in 0..16 {
        for x in 0..30 {
            let s: u32 = (0..3).flat_map(|dy| (0..3).map(move |dx| (dx, dy))).map(|(dx, dy)| map[(y + dy) * 32 + x + dx] as u32).sum();
            if s > best.0 {
                best = (s, x, y);
            }
        }
    }
    (best.0 > 0).then(|| ((best.1 as f32 + 1.5) / 32.0, (best.2 as f32 + 1.5) / 18.0))
}

/// Area-average resize of `rect` of an RGB `sw`-wide picture into `dw`x`dh`.
pub fn resize_area(src: &[u8], sw: usize, rect: (usize, usize, usize, usize), dw: usize, dh: usize) -> Vec<u8> {
    let (rx, ry, rw, rh) = rect;
    let mut out = vec![0u8; dw * dh * 3];
    for y in 0..dh {
        let y0 = ry + y * rh / dh;
        let y1 = (ry + (y + 1) * rh / dh).max(y0 + 1);
        for x in 0..dw {
            let x0 = rx + x * rw / dw;
            let x1 = (rx + (x + 1) * rw / dw).max(x0 + 1);
            let mut acc = [0u32; 3];
            let mut n = 0u32;
            for yy in y0..y1 {
                for xx in x0..x1 {
                    let i = (yy * sw + xx) * 3;
                    if i + 2 < src.len() {
                        acc[0] += src[i] as u32;
                        acc[1] += src[i + 1] as u32;
                        acc[2] += src[i + 2] as u32;
                        n += 1;
                    }
                }
            }
            let o = (y * dw + x) * 3;
            for c in 0..3 {
                out[o + c] = (acc[c] / n.max(1)) as u8;
            }
        }
    }
    out
}

/// A cell (256x192): the crop fitted inside, keeping its proportions (black bars when needed).
pub fn cell(frame: &[u8], rect: (usize, usize, usize, usize)) -> Vec<u8> {
    let (_, _, rw, rh) = rect;
    let scale = (CW as f32 / rw as f32).min(CH as f32 / rh as f32);
    let (dw, dh) = (((rw as f32 * scale).round() as usize).clamp(1, CW), ((rh as f32 * scale).round() as usize).clamp(1, CH));
    let small = resize_area(frame, SW, rect, dw, dh);
    let mut out = vec![0u8; CW * CH * 3];
    let (ox, oy) = ((CW - dw) / 2, (CH - dh) / 2);
    for y in 0..dh {
        let d = ((oy + y) * CW + ox) * 3;
        out[d..d + dw * 3].copy_from_slice(&small[y * dw * 3..(y + 1) * dw * 3]);
    }
    out
}

/// 5x7 digits 1..9, one row per byte (low 5 bits, leftmost pixel = bit 4).
const DIGITS: [[u8; 7]; 9] = [
    [0x04, 0x0C, 0x04, 0x04, 0x04, 0x04, 0x0E],
    [0x0E, 0x11, 0x01, 0x02, 0x04, 0x08, 0x1F],
    [0x1F, 0x02, 0x04, 0x02, 0x01, 0x11, 0x0E],
    [0x02, 0x06, 0x0A, 0x12, 0x1F, 0x02, 0x02],
    [0x1F, 0x10, 0x1E, 0x01, 0x01, 0x11, 0x0E],
    [0x06, 0x08, 0x10, 0x1E, 0x11, 0x11, 0x0E],
    [0x1F, 0x01, 0x02, 0x04, 0x08, 0x08, 0x08],
    [0x0E, 0x11, 0x11, 0x0E, 0x11, 0x11, 0x0E],
    [0x0E, 0x11, 0x11, 0x0F, 0x01, 0x02, 0x0C],
];

/// Paints the number `n` (1..9) at (x, y) of an RGB picture `w` wide: white on a black square.
fn label(img: &mut [u8], w: usize, x: usize, y: usize, n: usize) {
    const S: usize = 4;
    let (bw, bh) = (5 * S + 2 * S, 7 * S + 2 * S);
    for yy in 0..bh {
        for xx in 0..bw {
            let i = ((y + yy) * w + x + xx) * 3;
            img[i..i + 3].copy_from_slice(&[0, 0, 0]);
        }
    }
    let g = DIGITS[(n - 1).min(8)];
    for (r, bits) in g.iter().enumerate() {
        for c in 0..5 {
            if bits >> (4 - c) & 1 == 1 {
                for dy in 0..S {
                    for dx in 0..S {
                        let i = ((y + S + r * S + dy) * w + x + S + c * S + dx) * 3;
                        img[i..i + 3].copy_from_slice(&[255, 255, 0]);
                    }
                }
            }
        }
    }
}

/// Lays out up to nine cells (256x192 RGB) as a numbered 3x3 grid (RGB `GW`x`GH`).
pub fn compose(cells: &[Vec<u8>]) -> Vec<u8> {
    let mut img = vec![48u8; GW * GH * 3];
    for i in 0..9 {
        let (cx, cy) = (GAP + (i % 3) * (CW + GAP), GAP + (i / 3) * (CH + GAP));
        for y in 0..CH {
            let d = ((cy + y) * GW + cx) * 3;
            match cells.get(i) {
                Some(c) => img[d..d + CW * 3].copy_from_slice(&c[y * CW * 3..(y + 1) * CW * 3]),
                None => img[d..d + CW * 3].fill(20),
            }
        }
        if i < cells.len() {
            label(&mut img, GW, cx + 2, cy + 2, i + 1);
        }
    }
    img
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_box_gets_a_crop_with_room_around_it_inside_the_frame() {
        let (x, y, w, h) = crop_rect(Some([0.45, 0.45, 0.5, 0.55]), None);
        assert!(h >= (0.40 * SH as f32) as usize - 1 && (w as f32 / h as f32 - 4.0 / 3.0).abs() < 0.02, "{w}x{h}");
        assert!(x <= 608 && x + w >= 640 && y <= 324 && y + h >= 396, "the box is inside: {x},{y},{w},{h}");
        let (x, y, w, h) = crop_rect(Some([0.95, 0.9, 1.0, 1.0]), None);
        assert!(x + w <= SW && y + h <= SH, "a box in the corner keeps the crop in the frame");
        assert_eq!(crop_rect(None, None), (0, 0, SW, SH), "nothing known: the whole frame");
        let (_, _, _, h) = crop_rect(None, Some((0.5, 0.8)));
        assert_eq!(h, (0.6 * SH as f32) as usize);
    }

    #[test]
    fn the_hot_spot_is_where_the_map_is_hottest() {
        let mut m = vec![0u8; 32 * 18];
        for (x, y) in [(20, 10), (21, 10), (21, 11)] {
            m[y * 32 + x] = 200;
        }
        let (x, y) = hot_spot(&m).unwrap();
        assert!((x - 21.0 / 32.0).abs() < 0.05 && (y - 11.0 / 18.0).abs() < 0.08, "{x} {y}");
        assert!(hot_spot(&vec![0u8; 32 * 18]).is_none());
    }

    #[test]
    fn cells_keep_proportions_and_the_grid_has_numbers() {
        let frame = vec![200u8; SW * SH * 3];
        let c = cell(&frame, (0, 0, SW, SH));
        assert_eq!(c.len(), CW * CH * 3);
        assert_eq!(c[0], 0, "a 16:9 frame in a 4:3 cell: black bar on top");
        assert_eq!(c[(CH / 2 * CW + CW / 2) * 3], 200);
        let g = compose(&[c.clone(), c]);
        assert_eq!(g.len(), GW * GH * 3);
        // the label of cell 2 is black with yellow pixels
        let yellow = (0..40).flat_map(|y| (0..30).map(move |x| (x, y))).any(|(x, y)| {
            let i = ((GAP + 2 + y) * GW + GAP + CW + GAP + 2 + x) * 3;
            g[i] == 255 && g[i + 1] == 255 && g[i + 2] == 0
        });
        assert!(yellow);
        let empty = ((GAP + 2 * (CH + GAP) + 50) * GW + GAP + 2 * (CW + GAP) + 50) * 3;
        assert_eq!(g[empty], 20, "unused cells are dark");
    }

    #[test]
    fn the_grid_becomes_a_jpeg_when_ffmpeg_is_there() {
        let g = compose(&[vec![120u8; CW * CH * 3]]);
        match encode_jpeg("ffmpeg", &g, GW, GH) {
            Ok(j) => assert_eq!(&j[..2], &[0xFF, 0xD8]),
            Err(e) if e.contains("не запускается") => eprintln!("ffmpeg not installed: skipped"),
            Err(e) => panic!("{e}"),
        }
    }
}
