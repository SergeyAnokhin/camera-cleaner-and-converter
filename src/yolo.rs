//! YOLOv8 on the CPU through ONNX Runtime (`ort`). The weights are not part of the
//! repository (AGPL): the user exports `yolov8s.onnx` once and points `[detect] model` at it.
//!
//! Input: an RGB picture 640x360 (the clip frame, stretched like the motion grid, so
//! coordinates match zones and masks). It is letterboxed into 640x640 (grey padding, as
//! in Ultralytics), the output `[1, 84, 8400]` is decoded and cleaned with per-class NMS.
//! Boxes come back as shares of the frame (0..1).

use ort::environment::Environment;
use ort::session::Session;
use ort::value::TensorRef;
use std::path::Path;
use std::sync::OnceLock;

pub const FW: usize = 640;
pub const FH: usize = 360;
const SIZE: usize = 640;
const PAD_Y: usize = (SIZE - FH) / 2;
const PAD_GREY: f32 = 114.0 / 255.0;
const NMS_IOU: f32 = 0.5;

/// COCO classes the program cares about: (index, id, Russian name).
pub const CLASSES: &[(usize, &str, &str)] = &[
    (0, "person", "человек"),
    (14, "bird", "птица"),
    (15, "cat", "кошка"),
    (16, "dog", "собака"),
    (17, "horse", "лошадь"),
    (18, "sheep", "овца"),
    (19, "cow", "корова"),
    (20, "elephant", "слон"),
    (21, "bear", "медведь"),
    (22, "zebra", "зебра"),
    (23, "giraffe", "жираф"),
];

pub fn class_id(idx: usize) -> Option<&'static str> {
    CLASSES.iter().find(|c| c.0 == idx).map(|c| c.1)
}

pub fn class_ru(id: &str) -> &'static str {
    CLASSES.iter().find(|c| c.1 == id).map(|c| c.2).unwrap_or("объект")
}

#[derive(Clone, Debug, PartialEq)]
pub struct Det {
    pub cls: &'static str,
    pub conf: f32,
    /// Box corners, 0..1 of the frame.
    pub x0: f32,
    pub y0: f32,
    pub x1: f32,
    pub y1: f32,
}

impl Det {
    pub fn area(&self) -> f32 {
        ((self.x1 - self.x0) * (self.y1 - self.y0)).max(0.0)
    }
    pub fn iou(&self, o: &Det) -> f32 {
        let (ix0, iy0, ix1, iy1) = (self.x0.max(o.x0), self.y0.max(o.y0), self.x1.min(o.x1), self.y1.min(o.y1));
        let inter = ((ix1 - ix0).max(0.0)) * ((iy1 - iy0).max(0.0));
        let union = self.area() + o.area() - inter;
        if union <= 0.0 {
            0.0
        } else {
            inter / union
        }
    }
}

fn env() -> Result<&'static Environment, String> {
    static ENV: OnceLock<Result<Environment, String>> = OnceLock::new();
    ENV.get_or_init(|| ort::init().build().map_err(|e| format!("ONNX Runtime не запускается: {e}"))).as_ref().map_err(|e| e.clone())
}

/// Short identifier of a model file: name, size and a fingerprint of its ends.
/// Results are stored under it, so replacing the weights recomputes them.
pub fn model_id(path: &Path) -> Result<String, String> {
    use std::io::{Read, Seek, SeekFrom};
    let mut f = std::fs::File::open(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let len = f.metadata().map_err(|e| e.to_string())?.len();
    let mut head = vec![0u8; len.min(1 << 20) as usize];
    f.read_exact(&mut head).map_err(|e| e.to_string())?;
    let mut tail = vec![0u8; len.min(1 << 20) as usize];
    f.seek(SeekFrom::Start(len - tail.len() as u64)).map_err(|e| e.to_string())?;
    f.read_exact(&mut tail).map_err(|e| e.to_string())?;
    let name = path.file_stem().and_then(|s| s.to_str()).unwrap_or("model");
    Ok(format!("{name}:{len}:{}", crate::db::fnv_hex(&[&head, &tail, &len.to_le_bytes()])))
}

pub struct Model {
    session: Session,
    input: Vec<f32>,
}

impl Model {
    /// One session per worker; `threads` = ONNX Runtime threads of this session.
    pub fn load(path: &Path, threads: usize) -> Result<Model, String> {
        let env = env()?;
        let build = || -> ort::Result<Session> {
            let mut b = Session::builder(env)?.with_intra_threads(threads.max(1))?;
            b.commit_from_file(path)
        };
        let session = build().map_err(|e| format!("модель {}: {e}", path.display()))?;
        Ok(Model { session, input: vec![PAD_GREY; 3 * SIZE * SIZE] })
    }

    /// `rgb`: FW x FH x 3 bytes. Boxes below `min_conf` are dropped.
    pub fn detect(&mut self, rgb: &[u8], min_conf: f32) -> Result<Vec<Det>, String> {
        self.infer(rgb, |shape, data| decode(shape, data, min_conf))
    }

    /// Persons only, with the person score judged on its own (an anchor that is "a chair" at 0.40 and "a person" at 0.12
    /// still counts). For the "no people in the frame" check, where a miss is worse than a false alarm.
    pub fn detect_persons(&mut self, rgb: &[u8], min_conf: f32) -> Result<Vec<Det>, String> {
        self.infer(rgb, |shape, data| decode_persons(shape, data, min_conf))
    }

    fn infer(&mut self, rgb: &[u8], decoder: impl FnOnce(&[i64], &[f32]) -> Result<Vec<Det>, String>) -> Result<Vec<Det>, String> {
        if rgb.len() != FW * FH * 3 {
            return Err("кадр не 640x360".into());
        }
        // Planar CHW, 0..1. Padding rows keep their grey fill from the constructor.
        let plane = SIZE * SIZE;
        for y in 0..FH {
            let row = (y + PAD_Y) * SIZE;
            for x in 0..FW {
                let i = (y * FW + x) * 3;
                self.input[row + x] = rgb[i] as f32 / 255.0;
                self.input[plane + row + x] = rgb[i + 1] as f32 / 255.0;
                self.input[2 * plane + row + x] = rgb[i + 2] as f32 / 255.0;
            }
        }
        let tensor = TensorRef::from_array_view(([1usize, 3, SIZE, SIZE], self.input.as_slice())).map_err(|e| e.to_string())?;
        let outputs = self.session.run(ort::inputs![tensor]).map_err(|e| format!("YOLO: {e}"))?;
        let (shape, data) = outputs[0].try_extract_tensor::<f32>().map_err(|e| e.to_string())?;
        if blank_output(data) {
            return Err("пустой результат инференса: модель ничего не вернула".into());
        }
        decoder(shape.as_ref(), data)
    }
}

/// A network that works never answers all zeros (box coordinates alone are not zero) and never with NaN: such an
/// output means a broken model or runtime, and "found nothing" would be a lie.
pub fn blank_output(data: &[f32]) -> bool {
    data.is_empty() || data.iter().any(|v| !v.is_finite()) || data.iter().all(|v| *v == 0.0)
}

/// `[1, 4+nc, n]` -> person boxes whose own score is at least `min_conf`, NMS applied, however small the box.
pub fn decode_persons(shape: &[i64], data: &[f32], min_conf: f32) -> Result<Vec<Det>, String> {
    if shape.len() != 3 || shape[1] < 5 {
        return Err(format!("неожиданная форма выхода YOLO: {shape:?}"));
    }
    let (nc, n) = (shape[1] as usize - 4, shape[2] as usize);
    if nc < 1 || data.len() < (4 + nc) * n {
        return Err("выход YOLO короче ожидаемого".into());
    }
    let mut found = Vec::new();
    for i in 0..n {
        let conf = data[4 * n + i]; // class 0 = person
        if !(conf >= min_conf) {
            continue;
        }
        let (cx, cy, w, h) = (data[i], data[n + i], data[2 * n + i], data[3 * n + i]);
        let x0 = ((cx - w / 2.0) / SIZE as f32).clamp(0.0, 1.0);
        let x1 = ((cx + w / 2.0) / SIZE as f32).clamp(0.0, 1.0);
        let y0 = (((cy - h / 2.0) - PAD_Y as f32) / FH as f32).clamp(0.0, 1.0);
        let y1 = (((cy + h / 2.0) - PAD_Y as f32) / FH as f32).clamp(0.0, 1.0);
        found.push(Det { cls: "person", conf, x0, y0, x1, y1 });
    }
    Ok(nms(found))
}

/// `[1, 4+nc, n]` -> boxes of the classes of interest, NMS applied.
pub fn decode(shape: &[i64], data: &[f32], min_conf: f32) -> Result<Vec<Det>, String> {
    if shape.len() != 3 || shape[1] < 5 {
        return Err(format!("неожиданная форма выхода YOLO: {shape:?}"));
    }
    let (nc, n) = (shape[1] as usize - 4, shape[2] as usize);
    if data.len() < (4 + nc) * n {
        return Err("выход YOLO короче ожидаемого".into());
    }
    let mut found: Vec<Det> = Vec::new();
    for i in 0..n {
        // Best class of this anchor, as Ultralytics does (single label per box).
        let (mut best, mut best_c) = (0.0f32, 0usize);
        for c in 0..nc {
            let v = data[(4 + c) * n + i];
            if v > best {
                best = v;
                best_c = c;
            }
        }
        if best < min_conf {
            continue;
        }
        let Some(cls) = class_id(best_c) else { continue };
        let (cx, cy, w, h) = (data[i], data[n + i], data[2 * n + i], data[3 * n + i]);
        let x0 = ((cx - w / 2.0) / SIZE as f32).clamp(0.0, 1.0);
        let x1 = ((cx + w / 2.0) / SIZE as f32).clamp(0.0, 1.0);
        let y0 = (((cy - h / 2.0) - PAD_Y as f32) / FH as f32).clamp(0.0, 1.0);
        let y1 = (((cy + h / 2.0) - PAD_Y as f32) / FH as f32).clamp(0.0, 1.0);
        if x1 - x0 < 0.004 || y1 - y0 < 0.004 {
            continue;
        }
        found.push(Det { cls, conf: best, x0, y0, x1, y1 });
    }
    Ok(nms(found))
}

fn nms(mut dets: Vec<Det>) -> Vec<Det> {
    dets.sort_by(|a, b| b.conf.partial_cmp(&a.conf).unwrap_or(std::cmp::Ordering::Equal));
    let mut kept: Vec<Det> = Vec::new();
    for d in dets {
        if kept.iter().all(|k| k.cls != d.cls || k.iou(&d) < NMS_IOU) {
            kept.push(d);
        }
    }
    kept
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Builds a fake `[1, 84, n]` output with the given (anchor, class, score, cx, cy, w, h).
    fn fake(n: usize, items: &[(usize, usize, f32, f32, f32, f32, f32)]) -> Vec<f32> {
        let mut d = vec![0.0f32; 84 * n];
        for &(i, c, s, cx, cy, w, h) in items {
            d[i] = cx;
            d[n + i] = cy;
            d[2 * n + i] = w;
            d[3 * n + i] = h;
            d[(4 + c) * n + i] = s;
        }
        d
    }

    #[test]
    fn decode_maps_letterboxed_pixels_back_to_frame_shares() {
        // centre of the 640x360 picture inside the 640x640 canvas is (320, 320); a box 64x72 px
        let data = fake(10, &[(3, 0, 0.9, 320.0, 320.0, 64.0, 72.0)]);
        let d = decode(&[1, 84, 10], &data, 0.25).unwrap();
        assert_eq!(d.len(), 1);
        assert_eq!(d[0].cls, "person");
        assert!((d[0].x0 - 0.45).abs() < 1e-3 && (d[0].x1 - 0.55).abs() < 1e-3, "{:?}", d[0]);
        assert!((d[0].y0 - 0.4).abs() < 1e-3 && (d[0].y1 - 0.6).abs() < 1e-3, "{:?}", d[0]);
    }

    #[test]
    fn only_classes_of_interest_above_the_threshold_survive_and_nms_merges_twins() {
        let data = fake(
            10,
            &[
                (0, 2, 0.95, 100.0, 300.0, 50.0, 30.0),  // a car: not of interest
                (1, 15, 0.10, 200.0, 300.0, 40.0, 40.0), // a cat, too weak
                (2, 16, 0.80, 400.0, 300.0, 60.0, 50.0), // a dog
                (3, 16, 0.60, 402.0, 301.0, 60.0, 50.0), // the same dog again
                (4, 14, 0.50, 500.0, 200.0, 20.0, 20.0), // a bird
            ],
        );
        let d = decode(&[1, 84, 10], &data, 0.25).unwrap();
        let names: Vec<_> = d.iter().map(|x| x.cls).collect();
        assert_eq!(names, vec!["dog", "bird"], "{d:?}");
        assert!((d[0].conf - 0.8).abs() < 1e-6);
    }

    #[test]
    fn a_weak_person_wins_nothing_in_decode_but_counts_for_the_empty_check() {
        // anchor 0: a person at 0.12 and a chair (not of interest) at 0.40 - the best class is the chair, so `decode` drops it
        let mut data = fake(4, &[(0, 0, 0.12, 320.0, 320.0, 10.0, 20.0)]);
        data[(4 + 56) * 4] = 0.40; // chair
        assert!(decode(&[1, 84, 4], &data, 0.10).unwrap().is_empty());
        let p = decode_persons(&[1, 84, 4], &data, 0.10).unwrap();
        assert_eq!(p.len(), 1, "the person score alone decides");
        assert!(decode_persons(&[1, 84, 4], &data, 0.13).unwrap().is_empty());
        assert!(decode_persons(&[1, 84], &[], 0.1).is_err());
    }

    #[test]
    fn a_dead_output_is_not_an_empty_scene() {
        assert!(blank_output(&[]));
        assert!(blank_output(&[0.0; 30]));
        assert!(blank_output(&[1.0, f32::NAN]));
        assert!(!blank_output(&[0.0, 0.2]));
    }

    #[test]
    fn wrong_shapes_are_errors() {
        assert!(decode(&[1, 84], &[], 0.25).is_err());
        assert!(decode(&[1, 84, 10], &[0.0; 5], 0.25).is_err());
    }

    #[test]
    fn iou_of_identical_and_disjoint_boxes() {
        let a = Det { cls: "person", conf: 0.5, x0: 0.1, y0: 0.1, x1: 0.3, y1: 0.4 };
        let b = Det { x0: 0.5, y0: 0.5, x1: 0.7, y1: 0.9, ..a.clone() };
        assert!((a.iou(&a) - 1.0).abs() < 1e-6);
        assert_eq!(a.iou(&b), 0.0);
    }
}

#[cfg(test)]
mod real_model {
    use super::*;

    /// Needs `models/yolov8s.onnx`; optional raw 640x360 RGB frame in CAMCLEAN_TEST_RGB.
    /// Run: `cargo test --release real_model -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn the_real_model_loads_and_sees_a_frame() {
        let mut m = Model::load(Path::new("models/yolov8s.onnx"), 1).expect("model");
        let t0 = std::time::Instant::now();
        let grey = vec![114u8; FW * FH * 3];
        assert!(m.detect(&grey, 0.25).unwrap().is_empty(), "a grey frame holds nothing");
        println!("first run {:?}", t0.elapsed());
        if let Ok(p) = std::env::var("CAMCLEAN_TEST_RGB") {
            let rgb = std::fs::read(p).unwrap();
            let t0 = std::time::Instant::now();
            let d = m.detect(&rgb, 0.15).unwrap();
            println!("second run {:?}: {d:?}", t0.elapsed());
        }
    }
}
