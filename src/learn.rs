//! Stage `learn` (docs/design.md §4 step 11, §6; stage M5): what the user's decisions say about
//! the method of every epoch. Reads the database only, except `apply` / `rollback` (a new version
//! of the epoch's method, written only when the user presses the button) and the re-run of what
//! a change touches.

use crate::analysis::{self, EpochInfo, MotionOpts, Scope};
use crate::blocks::{self, Policy, Sim};
use crate::config::Config;
use crate::detect::{self, DetOpts, StoredBox};
use crate::escalate::{self, EscOpts};
use crate::method::{self, Method, Rerun};
use crate::motion::Params;
use crate::stage::{StageJob, Unit};
use crate::{ai, db, sys};
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// AI classes that mean "someone is there": the clip must stay.
pub const SOMEONE: &[&str] = &["person", "predator", "wild", "pet"];
/// AI classes that mean "nobody of interest": the clip may go.
pub const NOBODY: &[&str] = &["nothing", "noise", "bird"];

fn e2s(e: rusqlite::Error) -> String {
    e.to_string()
}

pub fn epoch(conn: &Connection, id: i64) -> Result<EpochInfo, String> {
    analysis::role_epochs(conn, Some(&[id])).map_err(e2s)?.pop().ok_or_else(|| "эпоха не найдена или у неё нет роли".to_string())
}

// ---------------------------------------------------------------- decisions

/// One decision about a block, reduced to the clips no later decision took over.
#[derive(Clone, Debug)]
pub struct Dec {
    pub id: i64,
    pub block_id: i64,
    pub action: String,
    pub reason: String,
    pub at: i64,
    pub mver: i64,
    pub dry: bool,
    pub kind: String,
    pub t0: i64,
    pub t1: i64,
    /// Clips let go (approve) or refused (reject): path -> size.
    pub junk: HashMap<String, i64>,
    /// Clips the user kept back inside the block: path -> size.
    pub marked: HashMap<String, i64>,
}

impl Dec {
    pub fn approve(&self) -> bool {
        self.action.starts_with("approve")
    }
    fn bytes(&self) -> i64 {
        self.junk.values().sum()
    }
    fn marked_bytes(&self) -> i64 {
        self.marked.values().sum()
    }
}

/// Decisions about the blocks of an epoch, newest first. A later decision about the same clips
/// (a dry approval repeated, a block rejected after a dry approval) wins; superseded ones drop out.
pub fn decisions(conn: &Connection, epoch_id: i64) -> rusqlite::Result<Vec<Dec>> {
    let mut st = conn.prepare("SELECT id, block_id, action, reason, at, mver, dry, features FROM decisions WHERE epoch_id=?1 AND action IN ('approve','approve_except','reject') ORDER BY at DESC, id DESC")?;
    type Row = (i64, i64, String, String, i64, i64, bool, String);
    let rows: Vec<Row> = st
        .query_map([epoch_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get::<_, i64>(6)? == 1, r.get(7)?)))?
        .collect::<Result<_, _>>()?;
    let mut clips_q = conn.prepare("SELECT path, size, keep, marked FROM block_clips WHERE block_id=?1")?;
    let mut batch_q = conn.prepare("SELECT id FROM quarantine_batches WHERE block_id=?1 AND created<=?2 ORDER BY created DESC, id DESC LIMIT 1")?;
    let mut items_q = conn.prepare("SELECT path, size FROM quarantine_items WHERE batch_id=?1")?;
    let mut size_q = conn.prepare("SELECT size FROM files WHERE path=?1 AND camera_id=(SELECT camera_id FROM epochs WHERE id=?2)")?;
    let mut claimed: HashSet<String> = HashSet::new();
    let mut out = Vec::new();
    for (id, block_id, action, reason, at, mver, dry, features) in rows {
        let f: Value = serde_json::from_str(&features).unwrap_or(Value::Null);
        let clips: Vec<(String, i64, bool, bool)> = clips_q.query_map([block_id], |r| Ok((r.get(0)?, r.get(1)?, r.get::<_, i64>(2)? == 1, r.get::<_, i64>(3)? == 1)))?.collect::<Result<_, _>>()?;
        let mut marked: HashMap<String, i64> = HashMap::new();
        // "approve" without "except" let the marked clips go too.
        if action != "approve" {
            for c in clips.iter().filter(|c| c.3 && !c.2) {
                marked.insert(c.0.clone(), c.1);
            }
            for p in f["marked_paths"].as_array().into_iter().flatten().filter_map(Value::as_str) {
                if !marked.contains_key(p) {
                    let size: i64 = size_q.query_row(params![p, epoch_id], |r| r.get(0)).optional()?.unwrap_or(0);
                    marked.insert(p.to_string(), size);
                }
            }
        }
        let mut junk: HashMap<String, i64> = if action == "reject" {
            clips.iter().filter(|c| !c.2 && !c.3).map(|c| (c.0.clone(), c.1)).collect()
        } else {
            match batch_q.query_row(params![block_id, at], |r| r.get::<_, i64>(0)).optional()? {
                Some(b) => items_q.query_map([b], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))?.collect::<Result<_, _>>()?,
                None => HashMap::new(),
            }
        };
        junk.retain(|p, _| !claimed.contains(p));
        marked.retain(|p, _| !claimed.contains(p));
        if junk.is_empty() && marked.is_empty() {
            continue;
        }
        claimed.extend(junk.keys().cloned());
        claimed.extend(marked.keys().cloned());
        out.push(Dec { id, block_id, action, reason, at, mver, dry, kind: f["kind"].as_str().unwrap_or("").into(), t0: f["t0"].as_i64().unwrap_or(0), t1: f["t1"].as_i64().unwrap_or(0), junk, marked });
    }
    Ok(out)
}

/// The user's latest word about single clips of the epoch: path -> (class, decision id).
pub fn clip_words(conn: &Connection, epoch_id: i64) -> rusqlite::Result<HashMap<String, (String, i64)>> {
    let mut st = conn.prepare("SELECT json_extract(features,'$.path'), reason, id FROM decisions WHERE epoch_id=?1 AND action='clip_verdict' ORDER BY id")?;
    let mut out = HashMap::new();
    for r in st.query_map([epoch_id], |r| Ok((r.get::<_, Option<String>>(0)?, r.get::<_, String>(1)?, r.get::<_, i64>(2)?)))? {
        let (p, cls, id) = r?;
        let Some(p) = p else { continue };
        if cls == "reset" {
            out.remove(&p);
        } else {
            out.insert(p, (cls, id));
        }
    }
    Ok(out)
}

/// What the user's decisions say about single clips: path -> someone is there (keep) / junk.
pub fn truth(decs: &[Dec], words: &HashMap<String, (String, i64)>) -> HashMap<String, (bool, &'static str)> {
    let mut t: HashMap<String, (bool, &'static str)> = HashMap::new();
    for d in decs.iter().rev() {
        if d.approve() {
            for p in d.junk.keys() {
                t.insert(p.clone(), (false, "approved"));
            }
        }
        for p in d.marked.keys() {
            t.insert(p.clone(), (true, "marked"));
        }
    }
    for (p, (cls, _)) in words {
        if SOMEONE.contains(&cls.as_str()) {
            t.insert(p.clone(), (true, "word"));
        } else if NOBODY.contains(&cls.as_str()) {
            t.insert(p.clone(), (false, "word"));
        }
    }
    t
}

/// Accuracy of a set of decisions: GiB approved as is / with edits / rejected.
pub fn accuracy(decs: &[&Dec]) -> Value {
    let (mut n_clean, mut c_clean, mut b_clean) = (0, 0, 0i64);
    let (mut n_edit, mut c_edit, mut b_edit, mut c_marked, mut b_marked) = (0, 0, 0i64, 0, 0i64);
    let (mut n_rej, mut c_rej, mut b_rej) = (0, 0, 0i64);
    let mut reasons: BTreeMap<String, i64> = BTreeMap::new();
    let mut dry = 0;
    for d in decs {
        dry += d.dry as i64;
        if d.action == "reject" {
            n_rej += 1;
            c_rej += d.junk.len() + d.marked.len();
            b_rej += d.bytes() + d.marked_bytes();
            *reasons.entry(d.reason.clone()).or_default() += 1;
        } else if d.marked.is_empty() {
            n_clean += 1;
            c_clean += d.junk.len();
            b_clean += d.bytes();
        } else {
            n_edit += 1;
            c_edit += d.junk.len();
            b_edit += d.bytes();
            c_marked += d.marked.len();
            b_marked += d.marked_bytes();
        }
    }
    let proposed = b_clean + b_edit + b_marked + b_rej;
    let share = |x: i64| if proposed > 0 { x as f64 / proposed as f64 } else { 0.0 };
    json!({
        "decisions": decs.len(), "dry": dry, "proposed_bytes": proposed,
        "clean": { "n": n_clean, "clips": c_clean, "bytes": b_clean },
        "edited": { "n": n_edit, "clips": c_edit, "bytes": b_edit, "marked_clips": c_marked, "marked_bytes": b_marked },
        "rejected": { "n": n_rej, "clips": c_rej, "bytes": b_rej, "reasons": reasons },
        "clean_share": share(b_clean), "precision": share(b_clean + b_edit),
    })
}

// ---------------------------------------------------------------- one clip: why the method erred

#[derive(Clone, Debug, Default)]
struct Motion {
    state: i64,
    night: bool,
    m_all: f64,
    m_out: f64,
    blob: f64,
    zblob: Option<f64>,
}

#[derive(Clone, Debug, Default)]
struct DetRow {
    id: i64,
    verdict: String,
    base: String,
    src: String,
}

#[derive(Clone, Debug, Default)]
struct Facts {
    camera_id: i64,
    path: String,
    ts: i64,
    size: i64,
    motion: Option<Motion>,
    det: Option<DetRow>,
    boxes: Vec<StoredBox>,
    /// (provider, model, class, conf, decided)
    answers: Vec<(String, String, String, Option<f64>, bool)>,
}

fn facts(conn: &Connection, e: &EpochInfo, path: &str) -> rusqlite::Result<Facts> {
    let mut f = Facts { camera_id: e.camera_id, path: path.into(), ..Default::default() };
    if let Some((ts, size)) = conn.query_row("SELECT ts, size FROM files WHERE camera_id=?1 AND path=?2", params![e.camera_id, path], |r| Ok((r.get(0)?, r.get(1)?))).optional()? {
        f.ts = ts;
        f.size = size;
    }
    f.motion = conn
        .query_row("SELECT state, coalesce(phase,0), coalesce(m_all,0), coalesce(m_out_max,0), coalesce(blob_max,0), zblob_max FROM motion WHERE camera_id=?1 AND path=?2", params![e.camera_id, path], |r| {
            Ok(Motion { state: r.get(0)?, night: r.get::<_, i64>(1)? == 1, m_all: r.get(2)?, m_out: r.get(3)?, blob: r.get(4)?, zblob: r.get(5)? })
        })
        .optional()?;
    f.det = conn
        .query_row(
            "SELECT id, verdict, coalesce(json_extract(yolo,'$.verdict'), verdict), coalesce(src,'yolo') FROM detect WHERE camera_id=?1 AND path=?2 AND state=1 ORDER BY id DESC LIMIT 1",
            params![e.camera_id, path],
            |r| Ok(DetRow { id: r.get(0)?, verdict: r.get(1)?, base: r.get(2)?, src: r.get(3)? }),
        )
        .optional()?;
    if let Some(d) = &f.det {
        f.boxes = detect::stored_boxes(conn, d.id)?;
    }
    let mut st = conn.prepare("SELECT provider, model, cls, conf, resolved FROM ai_verdicts WHERE camera_id=?1 AND path=?2 AND provider<>'user' ORDER BY id")?;
    let mut latest: BTreeMap<(String, String), (String, Option<f64>, bool)> = BTreeMap::new();
    for r in st.query_map(params![e.camera_id, path], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?, r.get::<_, Option<f64>>(3)?, r.get::<_, i64>(4)? == 1)))? {
        let (p, m, c, conf, res) = r?;
        latest.insert((p, m), (c, conf, res));
    }
    f.answers = latest.into_iter().map(|((p, m), (c, conf, res))| { let ok = ai::decides(&p, &c, conf, res, &e.method); (p, m, c, conf, ok) }).collect();
    Ok(f)
}

/// What a fix changes.
#[derive(Clone, Debug, PartialEq)]
enum Fix {
    Knob(&'static str, f64),
    /// A rectangle (x0, y0, x1, y1, relative) to add to the "people / animals walk here" zone.
    Zone([f64; 4]),
    Distrust(String),
}

#[derive(Clone, Debug)]
struct Cause {
    code: &'static str,
    text: String,
    fix: Option<Fix>,
    /// Nothing in the method can be tuned for it: a hard example.
    hard: bool,
}

fn cause(code: &'static str, text: String, fix: Option<Fix>, hard: bool) -> Cause {
    Cause { code, text, fix, hard }
}

fn share_txt(v: f64) -> String {
    method::show(method::Unit::Share, v)
}
fn conf_txt(v: f64) -> String {
    method::show(method::Unit::Conf, v)
}
fn floor_to(v: f64, step: f64) -> f64 {
    ((v / step + 1e-9).floor() * step * 1e6).round() / 1e6
}
/// Two significant digits, rounded down (a lower threshold must really pass the value).
fn floor2(v: f64) -> f64 {
    if v <= 0.0 {
        return 0.0;
    }
    let mag = 10f64.powf(v.log10().floor() - 1.0);
    ((v / mag).floor() * mag * 1e9).round() / 1e9
}

fn knob_fix(key: &'static str, v: f64) -> Option<Fix> {
    let k = method::knob(key)?;
    (v >= k.min - 1e-9 && v <= k.max + 1e-9).then_some(Fix::Knob(key, v))
}

/// Why the method called a clip junk that the user kept: causes with a possible fix.
fn diagnose(e: &EpochInfo, f: &Facts) -> Vec<Cause> {
    let dp = e.method.dp();
    let bp = e.method.bp();
    let mut out = Vec::new();
    let Some(m) = &f.motion else { return vec![cause("no_motion", "движение этого клипа ещё не считалось".into(), None, true)] };
    if m.state == 2 {
        return vec![cause("broken", "файл не читается (битый)".into(), None, true)];
    }
    if let Some(d) = &f.det {
        if d.verdict == "person" || d.verdict == "animal" {
            let by = match d.src.as_str() {
                "user" => "ваш вердикт",
                "ollama" => "Ollama",
                "gemini" => "облако",
                _ => "YOLO",
            };
            return vec![cause("fixed", format!("уже исправлено: {by} — «{}», клип больше не мусор", if d.verdict == "person" { "человек" } else { "зверь" }), None, false)];
        }
    }
    let gated = m.m_out >= dp.gate as f64;
    if !gated {
        if m.m_all >= dp.gate as f64 && m.m_all > 3.0 * m.m_out.max(1e-4) {
            let cur = e.method.mp().mask_share as f64;
            out.push(cause(
                "mask",
                format!("движение есть ({} кадра), но почти всё под шумовой маской: вне маски {} — пятно прячется под маской", share_txt(m.m_all), share_txt(m.m_out)),
                knob_fix("mask_share", floor_to((cur + 0.15).min(0.95), 0.05)),
                false,
            ));
        } else {
            out.push(cause("still", format!("движения почти нет: вне маски {} кадра — объект неподвижен, мал или далеко", share_txt(m.m_out)), None, true));
        }
    }
    match blocks::policy_for(&e.role, &e.method) {
        Policy::Static { .. } => {
            let (key, thr) = if m.night { ("static_night", bp.static_night) } else { ("static_day", bp.static_day) };
            if m.m_out < thr as f64 && m.m_out >= 0.0003 {
                out.push(cause("static", format!("кадр менялся на {} — ниже порога статики {}", share_txt(m.m_out), share_txt(thr as f64)), knob_fix(key, floor2(m.m_out * 0.9)), false));
            }
        }
        Policy::Calm => {
            let blob = m.zblob.unwrap_or(m.blob);
            let (key, thr) = if m.night { ("calm_night", bp.calm_night) } else { ("calm_day", bp.calm_day) };
            if blob < thr as f64 && blob >= 0.0006 {
                out.push(cause("calm", format!("крупнейшее движущееся пятно {} — ниже порога «спокойно» {}", share_txt(blob), share_txt(thr as f64)), knob_fix(key, floor2(blob * 0.9)), false));
            }
        }
        _ => {}
    }
    match &f.det {
        None if gated => out.push(cause("no_detect", "детектор этот клип не смотрел — запустите этап «Люди и звери»".into(), None, false)),
        None => {}
        Some(d) => {
            let best = f.boxes.iter().filter(|b| detect::group_of(&b.cls) != 1).max_by(|a, b| a.conf.partial_cmp(&b.conf).unwrap_or(std::cmp::Ordering::Equal));
            match best {
                None => {
                    if gated && !f.answers.iter().any(|a| a.4) {
                        out.push(cause("no_boxes", "YOLO не нашёл в кадрах ни человека, ни зверя".into(), None, true));
                    }
                }
                Some(b) => {
                    let thr = detect::group_conf(&b.cls, &dp) as f64;
                    let geo = detect::stored_geo(b, &dp);
                    let name = crate::yolo::class_ru(&b.cls);
                    let conf = b.conf as f64;
                    if geo && conf < thr {
                        let key = if b.cls == "person" { "person_conf" } else { "animal_conf" };
                        let v = floor_to(conf, 0.05);
                        match knob_fix(key, v) {
                            Some(fx) => out.push(cause("weak", format!("слабая рамка «{name}» {} — ниже порога {}", conf_txt(conf), conf_txt(thr)), Some(fx), false)),
                            None => out.push(cause("weak_low", format!("рамка «{name}» {} — ниже допустимого минимума порога", conf_txt(conf)), None, true)),
                        }
                    } else if !geo {
                        if !b.in_zone {
                            let pad = 0.05f64;
                            let r = [(b.b[0] as f64 - pad).max(0.0), (b.b[1] as f64 - pad).max(0.0), (b.b[2] as f64 + pad).min(1.0), (b.b[3] as f64 + pad).min(1.0)];
                            out.push(cause("zone", format!("«{name}» ({}) вне зон «ходят люди/звери»", conf_txt(conf)), Some(Fix::Zone(r)), false));
                        } else if b.moving.is_none_or(|mv| mv < dp.move_frac) {
                            out.push(cause("not_moving", format!("«{name}» ({}) почти не двигался — неподвижный объект детектор не засчитывает", conf_txt(conf)), None, true));
                        } else {
                            let cur = e.method.mp().mask_share as f64;
                            out.push(cause("box_mask", format!("рамка «{name}» ({}) в основном под шумовой маской", conf_txt(conf)), knob_fix("mask_share", floor_to((cur + 0.15).min(0.95), 0.05)), false));
                        }
                    } else if d.base != "person" && d.base != "animal" && !(b.cls == "person" || matches!(b.cls.as_str(), "cat" | "dog")) {
                        out.push(cause("species", format!("«{name}» ({}): кроме человека, кошки и собаки YOLO вид не различает — клип остаётся спорным, решает ИИ или вы", conf_txt(conf)), None, true));
                    } else if d.base != "person" && d.base != "animal" {
                        out.push(cause("one_frame", format!("«{name}» ({}) только в одном кадре — нужно 2 кадра или уверенность от {}", conf_txt(conf), conf_txt(dp.strong_conf as f64)), knob_fix("strong_conf", floor_to(conf, 0.05)), false));
                    }
                }
            }
            if ai::asks_ai(&d.base, &e.role) {
                for (p, model, cls, conf, ok) in &f.answers {
                    if !ok || !NOBODY.contains(&cls.as_str()) {
                        continue;
                    }
                    let c = conf.map(conf_txt).unwrap_or_default();
                    if p == "ollama" && (d.base == "person" || d.base == "animal") {
                        out.push(cause("ai", format!("Ollama ({model}) ответил «{}» {c} поверх находки YOLO — и клип ушёл в мусор", ai::class_label(cls)), Some(Fix::Distrust(cls.clone())), false));
                    } else if p == "ollama" {
                        // A doubtful clip stays junk unless someone confirms a person or an animal: not trusting
                        // the answer only sends it to the cloud.
                        out.push(cause("ai", format!("Ollama ({model}) ответил «{}» {c}; YOLO сам сомневался — без подтверждения спорный клип остаётся в мусоре (поможет облако или ваш вердикт «✏️ это…»)", ai::class_label(cls)), None, false));
                    } else {
                        out.push(cause("ai_cloud", format!("облако ({model}) ответило «{}» {c}", ai::class_label(cls)), conf.and_then(|x| knob_fix("min_conf", floor_to((x + 0.05).min(0.99), 0.05))), false));
                    }
                }
            }
        }
    }
    if out.is_empty() {
        out.push(cause("unknown", "причина не найдена: трудный пример".into(), None, true));
    }
    out
}

fn fix_json(f: &Option<Fix>) -> Value {
    match f {
        None => Value::Null,
        Some(Fix::Knob(k, v)) => json!({ "key": k, "value": v, "text": method::describe(k, &json!(v)).1 }),
        Some(Fix::Zone(r)) => json!({ "key": "zones", "rect": r }),
        Some(Fix::Distrust(c)) => json!({ "key": "distrust", "cls": c, "text": ai::class_label(c) }),
    }
}

// ---------------------------------------------------------------- suggestions

/// A proposed change of the epoch's method.
#[derive(Clone, Debug)]
pub struct Sugg {
    pub id: String,
    pub title: String,
    pub why: String,
    pub set: Map<String, Value>,
    pub zones: Option<String>,
    /// Marked clips the change is meant for.
    pub covers: Vec<String>,
}

/// Lower is the fix for these knobs (higher for the others).
fn lowers(key: &str) -> bool {
    !matches!(key, "mask_share" | "min_conf")
}

fn suggestions(e: &EpochInfo, diags: &[(Facts, Vec<Cause>)], ai_rows: &[AiRow], settings_min_conf: f64) -> Vec<Sugg> {
    let mut by_key: BTreeMap<&'static str, (f64, Vec<String>)> = BTreeMap::new();
    let mut rects: Vec<([f64; 4], String)> = Vec::new();
    let mut distrust: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (f, causes) in diags {
        for c in causes {
            match &c.fix {
                Some(Fix::Knob(k, v)) => {
                    let ent = by_key.entry(k).or_insert((*v, Vec::new()));
                    ent.0 = if lowers(k) { ent.0.min(*v) } else { ent.0.max(*v) };
                    ent.1.push(f.path.clone());
                }
                Some(Fix::Zone(r)) => rects.push((*r, f.path.clone())),
                Some(Fix::Distrust(cls)) => distrust.entry(cls.clone()).or_default().push(f.path.clone()),
                None => {}
            }
        }
    }
    let mut out = Vec::new();
    for (k, (v, covers)) in by_key {
        let cur = e.method.f(k).unwrap_or_else(|| method::default_of(k, &e.role, settings_min_conf).as_f64().unwrap_or(v));
        if (lowers(k) && v >= cur - 1e-9) || (!lowers(k) && v <= cur + 1e-9) {
            continue;
        }
        let kn = method::knob(k).unwrap();
        let mut set = Map::new();
        set.insert(k.into(), json!(v));
        out.push(Sugg {
            id: k.into(),
            title: format!("{}: {} → {}", kn.label, method::show(kn.unit, cur), method::show(kn.unit, v)),
            why: format!("так методика оставила бы {} из отмеченных вами клипов", covers.len()),
            set,
            zones: None,
            covers,
        });
    }
    if !rects.is_empty() {
        let mut zones: Vec<Value> = serde_json::from_str(&e.zones).unwrap_or_default();
        for (r, _) in &rects {
            zones.push(json!({ "kind": "plausible", "points": [[r[0], r[1]], [r[2], r[1]], [r[2], r[3]], [r[0], r[3]]] }));
        }
        out.push(Sugg {
            id: "zones".into(),
            title: format!("Расширить зону «ходят люди/звери»: +{} прямоугольник(а) вокруг найденных рамок", rects.len()),
            why: "объект был в кадре, но там, где методика его не ждала".into(),
            set: Map::new(),
            zones: Some(Value::Array(zones).to_string()),
            covers: rects.into_iter().map(|r| r.1).collect(),
        });
    }
    if !distrust.is_empty() {
        let mut list = e.method.distrust();
        list.extend(distrust.keys().cloned());
        list.sort();
        list.dedup();
        let mut set = Map::new();
        set.insert("distrust".into(), json!(list));
        out.push(Sugg {
            id: "distrust".into(),
            title: format!("Не доверять Ollama ответы {} — такие клипы пойдут на перепроверку облаком", distrust.keys().map(|c| format!("«{}»", ai::class_label(c))).collect::<Vec<_>>().join(", ")),
            why: "локальная модель назвала мусором клипы, которые вы оставили".into(),
            set,
            zones: None,
            covers: distrust.into_values().flatten().collect(),
        });
    }
    // From the AI matrix: the local model sees animals where the user said "junk".
    let false_animals = ai_rows.iter().filter(|r| r.provider == "ollama" && r.decided && SOMEONE.contains(&r.cls.as_str()) && r.cls != "person" && !r.keep).count();
    if false_animals >= 2 && e.method.prompt() == "q2" && matches!(e.role.as_str(), "garden" | "trap" | "coop" | "other" | "street") {
        let mut set = Map::new();
        set.insert("prompt".into(), json!("q3"));
        out.push(Sugg {
            id: "prompt".into(),
            title: "Вопрос ИИ q2 → q3 (строже к тёмным ИК-кадрам)".into(),
            why: format!("Ollama видела зверя там, где вы решили «мусор»: {false_animals} раз(а); спорные клипы спросим заново"),
            set,
            zones: None,
            covers: Vec::new(),
        });
    }
    // A threshold for AI answers that keeps the wrong ones out and most right ones in.
    let decided: Vec<&AiRow> = ai_rows.iter().filter(|r| r.provider == "ollama" && r.decided && r.conf.is_some() && r.cls != "unclear").collect();
    let wrong = |r: &AiRow| SOMEONE.contains(&r.cls.as_str()) != r.keep;
    let n_wrong = decided.iter().filter(|r| wrong(r)).count();
    if n_wrong >= 2 && !out.iter().any(|s| s.id == "min_conf") {
        let cur = e.method.min_conf().unwrap_or(settings_min_conf);
        let right = decided.len() - n_wrong;
        let mut t = floor_to(cur, 0.05) + 0.05;
        while t <= 0.951 {
            let w = decided.iter().filter(|r| wrong(r) && r.conf.unwrap_or(0.0) >= t).count();
            let kept = decided.iter().filter(|r| !wrong(r) && r.conf.unwrap_or(0.0) >= t).count();
            if w == 0 && kept * 2 >= right {
                let mut set = Map::new();
                set.insert("min_conf".into(), json!((t * 100.0).round() / 100.0));
                out.push(Sugg {
                    id: "min_conf".into(),
                    title: format!("Порог уверенности ответа ИИ: {} → {}", conf_txt(cur), conf_txt(t)),
                    why: format!("все {n_wrong} ошибочных ответов Ollama были ниже, верных остаётся {kept} из {right}"),
                    set,
                    zones: None,
                    covers: decided.iter().filter(|r| wrong(r)).map(|r| r.path.clone()).collect(),
                });
                break;
            }
            t += 0.05;
        }
    }
    out
}

// ---------------------------------------------------------------- the AI matrix

#[derive(Clone, Debug)]
pub struct AiRow {
    pub path: String,
    pub provider: String,
    pub cls: String,
    pub conf: Option<f64>,
    pub decided: bool,
    pub keep: bool,
}

/// What every source said about the clips the user judged: (source, said) -> (keep, junk);
/// plus the AI answers one by one (for the suggestions).
fn matrix(conn: &Connection, e: &EpochInfo, truth: &HashMap<String, (bool, &'static str)>) -> rusqlite::Result<(BTreeMap<(String, String), (i64, i64)>, Vec<AiRow>)> {
    let mut m: BTreeMap<(String, String), (i64, i64)> = BTreeMap::new();
    let mut rows = Vec::new();
    if truth.is_empty() {
        return Ok((m, rows));
    }
    let (t0, t1) = e.ts_range();
    let mut st = conn.prepare("SELECT path, coalesce(json_extract(yolo,'$.verdict'), verdict) FROM detect WHERE camera_id=?1 AND ts>=?2 AND ts<?3 AND state=1")?;
    for r in st.query_map(params![e.camera_id, t0, t1], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))? {
        let (p, v) = r?;
        if let Some((keep, _)) = truth.get(&p) {
            let c = m.entry(("YOLO".into(), v)).or_default();
            if *keep { c.0 += 1 } else { c.1 += 1 }
        }
    }
    let mut st = conn.prepare("SELECT path, provider, model, cls, conf, resolved FROM ai_verdicts WHERE epoch_id=?1 AND provider<>'user' ORDER BY id")?;
    let mut latest: HashMap<(String, String, String), (String, Option<f64>, bool)> = HashMap::new();
    for r in st.query_map([e.id], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?, r.get::<_, String>(3)?, r.get::<_, Option<f64>>(4)?, r.get::<_, i64>(5)? == 1)))? {
        let (p, prov, model, cls, conf, res) = r?;
        if truth.contains_key(&p) {
            latest.insert((p, prov, model), (cls, conf, res));
        }
    }
    for ((p, prov, model), (cls, conf, res)) in latest {
        let keep = truth[&p].0;
        let src = format!("{}{}", if prov == "ollama" { "Ollama · " } else { "Облако · " }, model);
        let c = m.entry((src, cls.clone())).or_default();
        if keep { c.0 += 1 } else { c.1 += 1 }
        let decided = ai::decides(&prov, &cls, conf, res, &e.method);
        rows.push(AiRow { path: p, provider: prov, cls, conf, decided, keep });
    }
    Ok((m, rows))
}

fn said_ru(source: &str, said: &str) -> String {
    if source == "YOLO" {
        match said {
            "person" => "человек",
            "animal" => "зверь",
            "unsure" => "спорное",
            "bird" => "птица",
            _ => "никого",
        }
        .into()
    } else {
        ai::class_label(said).into()
    }
}

/// None = the answer says nothing about keeping (doubtful, unclear).
fn says_keep(source: &str, said: &str) -> Option<bool> {
    if source == "YOLO" {
        match said {
            "person" | "animal" => Some(true),
            "none" | "bird" => Some(false),
            _ => None,
        }
    } else if SOMEONE.contains(&said) {
        Some(true)
    } else if NOBODY.contains(&said) {
        Some(false)
    } else {
        None
    }
}

fn matrix_json(m: &BTreeMap<(String, String), (i64, i64)>) -> Value {
    let rows: Vec<Value> = m
        .iter()
        .map(|((src, said), (keep, junk))| {
            let agree = match says_keep(src, said) {
                Some(true) => Some(*keep),
                Some(false) => Some(*junk),
                None => None,
            };
            json!({ "source": src, "said": said, "said_ru": said_ru(src, said), "keep": keep, "junk": junk, "total": keep + junk, "agree": agree })
        })
        .collect();
    Value::Array(rows)
}

// ---------------------------------------------------------------- forecasts

/// Everything a forecast compares against, loaded once per epoch.
pub struct Ctx {
    pub decs: Vec<Dec>,
    pub decided: HashSet<String>,
    pub approved: HashSet<String>,
    /// Clips the user kept that the method called junk.
    pub misses: HashSet<String>,
    pub base: Sim,
}

impl Ctx {
    pub fn load(conn: &Connection, e: &EpochInfo) -> rusqlite::Result<Ctx> {
        let decs = decisions(conn, e.id)?;
        let words = clip_words(conn, e.id)?;
        let mut decided = HashSet::new();
        let mut approved = HashSet::new();
        let mut misses = HashSet::new();
        for d in &decs {
            decided.extend(d.junk.keys().cloned());
            decided.extend(d.marked.keys().cloned());
            if d.approve() {
                approved.extend(d.junk.keys().cloned());
            }
            misses.extend(d.marked.keys().cloned());
        }
        let base = blocks::simulate(conn, e, &e.method)?;
        for (p, (cls, _)) in &words {
            if SOMEONE.contains(&cls.as_str()) && (base.junk.contains_key(p) || approved.contains(p)) {
                misses.insert(p.clone());
            }
        }
        Ok(Ctx { decs, decided, approved, misses, base })
    }
}

fn steps_of(old: &Method, new: &Method, zones_changed: bool) -> Vec<Rerun> {
    let mut s = old.reruns_to(new);
    if zones_changed {
        s.push(Rerun::Motion);
    }
    s.sort();
    s.dedup();
    s
}

fn step_ru(s: &str) -> &'static str {
    match s {
        "motion" => "движение (только затронутые клипы)",
        "detect" => "детектор: пересчёт по рамкам и затронутые клипы",
        "rejudge" => "детектор: новые вердикты по сохранённым рамкам (без видео)",
        "escalate" => "ИИ: повторный вопрос по спорному",
        "ai_apply" => "наложение ответов ИИ",
        "blocks" => "пересборка блоков",
        _ => "шаг",
    }
}

/// Rough time of the video steps (seconds).
fn eta(conn: &Connection, cfg: &Config, e: &EpochInfo, steps: &[Rerun]) -> rusqlite::Result<f64> {
    let workers = cfg.resources.workers.clamp(1, 8) as f64;
    let (t0, t1) = e.ts_range();
    let mut secs = 0.0;
    if steps.contains(&Rerun::Motion) {
        let n: i64 = conn.query_row("SELECT count(*) FROM motion WHERE camera_id=?1 AND ts>=?2 AND ts<?3", params![e.camera_id, t0, t1], |r| r.get(0))?;
        let d: i64 = conn.query_row("SELECT count(*) FROM detect WHERE camera_id=?1 AND ts>=?2 AND ts<?3", params![e.camera_id, t0, t1], |r| r.get(0))?;
        secs += n as f64 * analysis::clip_secs(conn, "motion_clip_secs") / workers;
        secs += d as f64 * db::kv_get(conn, "detect_clip_secs").and_then(|s| s.parse().ok()).unwrap_or(detect::DEFAULT_CLIP_SECS) / workers;
    }
    if steps.contains(&Rerun::Escalate) {
        let n: i64 = conn.query_row("SELECT count(*) FROM detect WHERE camera_id=?1 AND ts>=?2 AND ts<?3 AND state=1 AND coalesce(json_extract(yolo,'$.verdict'), verdict)='unsure'", params![e.camera_id, t0, t1], |r| r.get(0))?;
        secs += n as f64 * 15.0;
    }
    Ok(secs)
}

/// What a change would do to the proposals of the epoch (simulation over the stored numbers).
pub fn forecast(conn: &Connection, cfg: &Config, e: &EpochInfo, ctx: &Ctx, new_m: &Method, new_zones: Option<&str>) -> rusqlite::Result<Value> {
    let zones_changed = new_zones.is_some_and(|z| z != e.zones);
    let steps = steps_of(&e.method, new_m, zones_changed);
    let step_ids: Vec<&str> = steps.iter().map(|s| s.id()).collect();
    let eta_secs = eta(conn, cfg, e, &steps)?;
    // The epoch keeps its current method here: stored results are looked up under it.
    let mut e2 = e.clone();
    if let Some(z) = new_zones {
        e2.zones = z.to_string();
    }
    let new = blocks::simulate(conn, &e2, new_m)?;
    let sum = |m: &HashMap<String, i64>, f: &dyn Fn(&str) -> bool| -> (i64, i64) { m.iter().filter(|(p, _)| f(p)).fold((0, 0), |a, (_, s)| (a.0 + 1, a.1 + s)) };
    let (bc, bb) = sum(&ctx.base.junk, &|_| true);
    if !new.ready {
        return Ok(json!({
            "ready": false, "steps": step_ids, "eta_secs": eta_secs,
            "junk_before": { "clips": bc, "bytes": bb },
            "note": "Точный прогноз будет после пересчёта движения: меняются маска или зоны, а их числа считаются по видео",
        }));
    }
    let (ac, ab) = sum(&new.junk, &|_| true);
    let open = |p: &str| !ctx.decided.contains(p);
    let (ubc, ubb) = sum(&ctx.base.junk, &open);
    let (uac, uab) = sum(&new.junk, &open);
    let in_base: Vec<&String> = ctx.misses.iter().filter(|p| ctx.base.junk.contains_key(*p)).collect();
    let covered = in_base.iter().filter(|p| !new.junk.contains_key(**p)).count();
    let approved_lost = ctx.approved.iter().filter(|p| ctx.base.junk.contains_key(*p) && !new.junk.contains_key(*p)).count();
    let came: Vec<&String> = new.junk.keys().filter(|p| !ctx.base.junk.contains_key(*p)).collect();
    Ok(json!({
        "ready": true, "steps": step_ids, "eta_secs": eta_secs,
        "junk_before": { "clips": bc, "bytes": bb }, "junk_after": { "clips": ac, "bytes": ab },
        "delta": { "clips": ac - bc, "bytes": ab - bb },
        "undecided_delta": { "clips": uac - ubc, "bytes": uab - ubb },
        "left_junk": ctx.base.junk.keys().filter(|p| !new.junk.contains_key(*p)).count(), "came_junk": came.len(),
        "marks": { "total": ctx.misses.len(), "in_junk": in_base.len(), "covered": covered },
        "approved_lost": approved_lost,
        "blocks_before": ctx.base.blocks.len(), "blocks_after": new.blocks.len(),
        "blocks": new.blocks.iter().map(|b| json!({ "kind": b.kind, "t0": b.t0, "t1": b.t1, "clips": b.clips, "bytes": b.bytes })).collect::<Vec<_>>(),
        "findings_delta": new.findings - ctx.base.findings,
    }))
}

// ---------------------------------------------------------------- reports

fn iterations(conn: &Connection, epoch_id: i64) -> rusqlite::Result<i64> {
    // A rollback undoes an iteration rather than making one.
    conn.query_row("SELECT count(*) FROM method_versions WHERE epoch_id=?1 AND ver>0 AND origin<>'rollback'", [epoch_id], |r| r.get(0))
}

/// Has the epoch's method settled? Target: 2–3 iterations.
fn stability(e: &EpochInfo, decs: &[Dec], iters: i64, open_suggestions: usize) -> Value {
    let cur: Vec<&Dec> = decs.iter().filter(|d| d.mver == e.mver).collect();
    let acc = accuracy(&cur);
    let share = acc["clean_share"].as_f64().unwrap_or(0.0);
    let (state, text) = if cur.len() >= 3 && share >= 0.9 && open_suggestions == 0 {
        ("stable", format!("🟢 стабилизировалась: {} решений на версии {}, без правок {:.0} % объёма", cur.len(), e.mver, share * 100.0))
    } else if iters >= 3 {
        ("unstable", format!("🟡 итераций уже {iters}: посмотрите трудные примеры — возможно, нужна другая роль или зоны"))
    } else if cur.len() < 3 {
        ("learning", format!("⚪ мало решений на текущей версии ({} из 3)", cur.len()))
    } else {
        ("learning", format!("⚪ без правок {:.0} % объёма (цель 90 %)", share * 100.0))
    };
    json!({ "state": state, "text": text, "decisions_on_current": cur.len(), "clean_share": share, "iterations": iters })
}

fn broken(conn: &Connection, e: &EpochInfo, limit: usize) -> rusqlite::Result<Value> {
    let (t0, t1) = e.ts_range();
    let (n, bytes): (i64, i64) = conn.query_row(
        "SELECT count(*), coalesce(sum(f.size),0) FROM motion m JOIN files f ON f.camera_id=m.camera_id AND f.path=m.path AND f.missing=0 WHERE m.camera_id=?1 AND m.ts>=?2 AND m.ts<?3 AND m.state=2",
        params![e.camera_id, t0, t1],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let mut st = conn.prepare(
        "SELECT m.path, m.ts, f.size, coalesce(m.err,'') FROM motion m JOIN files f ON f.camera_id=m.camera_id AND f.path=m.path AND f.missing=0 WHERE m.camera_id=?1 AND m.ts>=?2 AND m.ts<?3 AND m.state=2 ORDER BY m.ts LIMIT ?4",
    )?;
    let list: Vec<Value> = st
        .query_map(params![e.camera_id, t0, t1, limit as i64], |r| Ok(json!({ "p": r.get::<_, String>(0)?, "ts": r.get::<_, i64>(1)?, "size": r.get::<_, i64>(2)?, "err": r.get::<_, String>(3)? })))?
        .collect::<Result<_, _>>()?;
    Ok(json!({ "clips": n, "bytes": bytes, "list": list, "as_block": e.method.broken() }))
}

fn epoch_head(e: &EpochInfo) -> Value {
    json!({ "id": e.id, "label": e.label(), "camera": e.camera, "camera_id": e.camera_id, "role": e.role, "ver": e.mver, "start": e.start, "end": e.end })
}

/// Misses of an epoch with their diagnosis (facts read per clip: keep the list short).
fn diagnosed(conn: &Connection, e: &EpochInfo, ctx: &Ctx, limit: usize) -> rusqlite::Result<Vec<(Facts, Vec<Cause>, &'static str)>> {
    let words = clip_words(conn, e.id)?;
    let mut paths: Vec<(String, &'static str)> = Vec::new();
    for d in &ctx.decs {
        let src = if d.action == "reject" { "rejected_marked" } else { "marked" };
        paths.extend(d.marked.keys().map(|p| (p.clone(), src)));
    }
    let have: HashSet<String> = paths.iter().map(|p| p.0.clone()).collect();
    for p in &ctx.misses {
        if !have.contains(p) && words.contains_key(p) {
            paths.push((p.clone(), "word"));
        }
    }
    paths.sort();
    paths.truncate(limit);
    let mut out = Vec::new();
    for (p, src) in paths {
        let f = facts(conn, e, &p)?;
        let c = diagnose(e, &f);
        out.push((f, c, src));
    }
    Ok(out)
}

fn ai_rows_of(conn: &Connection, e: &EpochInfo, ctx: &Ctx) -> rusqlite::Result<(BTreeMap<(String, String), (i64, i64)>, Vec<AiRow>)> {
    let words = clip_words(conn, e.id)?;
    let t = truth(&ctx.decs, &words);
    matrix(conn, e, &t)
}

/// The epoch screen of «История и обучение».
pub fn epoch_report(conn: &Connection, cfg: &Config, epoch_id: i64) -> Result<Value, String> {
    let e = epoch(conn, epoch_id)?;
    let ctx = Ctx::load(conn, &e).map_err(e2s)?;
    let diags = diagnosed(conn, &e, &ctx, 400).map_err(e2s)?;
    let (mx, ai_rows) = ai_rows_of(conn, &e, &ctx).map_err(e2s)?;
    let pairs: Vec<(Facts, Vec<Cause>)> = diags.iter().map(|(f, c, _)| (f.clone(), c.clone())).collect();
    let suggs = suggestions(&e, &pairs, &ai_rows, cfg.ai.min_conf);
    let mut sugg_json = Vec::new();
    for s in &suggs {
        let mut m = e.method.clone();
        for (k, v) in &s.set {
            m = m.with(k, v)?;
        }
        let fc = forecast(conn, cfg, &e, &ctx, &m, s.zones.as_deref()).map_err(e2s)?;
        let diff = method::diff(&e.method, &m, &e.zones, s.zones.as_deref().unwrap_or(&e.zones), &e.role, cfg.ai.min_conf);
        sugg_json.push(json!({ "id": s.id, "title": s.title, "why": s.why, "set": s.set, "zones": s.zones, "covers": s.covers.len(), "forecast": fc, "diff": diff }));
    }
    let misses: Vec<Value> = diags
        .iter()
        .filter(|(_, c, _)| !c.iter().all(|x| x.code == "fixed"))
        .map(|(f, c, src)| {
            let best = f.boxes.iter().filter(|b| detect::group_of(&b.cls) != 1).max_by(|a, b| a.conf.partial_cmp(&b.conf).unwrap_or(std::cmp::Ordering::Equal));
            json!({
                "p": f.path, "ts": f.ts, "size": f.size, "camera_id": f.camera_id, "source": src,
                "t": best.map(|b| b.t), "box": best.map(|b| b.b), "box_cls": best.map(|b| crate::yolo::class_ru(&b.cls)), "box_conf": best.map(|b| b.conf),
                "verdict": f.det.as_ref().map(|d| d.verdict.clone()), "src": f.det.as_ref().map(|d| d.src.clone()),
                "m": f.motion.as_ref().map(|m| m.m_out), "night": f.motion.as_ref().map(|m| m.night),
                "hard": c.iter().all(|x| x.hard),
                "causes": c.iter().map(|x| json!({ "code": x.code, "text": x.text, "hard": x.hard, "fix": fix_json(&x.fix) })).collect::<Vec<_>>(),
            })
        })
        .collect();
    let fixed = diags.iter().filter(|(_, c, _)| c.iter().all(|x| x.code == "fixed")).count();
    let all: Vec<&Dec> = ctx.decs.iter().collect();
    let mut vers: BTreeMap<i64, Vec<&Dec>> = BTreeMap::new();
    for d in &ctx.decs {
        vers.entry(d.mver).or_default().push(d);
    }
    let by_version: Vec<Value> = vers.iter().rev().map(|(v, ds)| json!({ "ver": v, "acc": accuracy(ds) })).collect();
    let iters = iterations(conn, e.id).map_err(e2s)?;
    let rejected_whole: Vec<Value> = ctx
        .decs
        .iter()
        .filter(|d| d.action == "reject" && d.marked.is_empty())
        .map(|d| json!({ "id": d.id, "block_id": d.block_id, "reason": d.reason, "t0": d.t0, "t1": d.t1, "kind": d.kind, "clips": d.junk.len(), "bytes": d.bytes(), "at": d.at, "dry": d.dry, "mver": d.mver }))
        .collect();
    let decisions: Vec<Value> = ctx
        .decs
        .iter()
        .map(|d| json!({ "id": d.id, "block_id": d.block_id, "action": d.action, "reason": d.reason, "t0": d.t0, "t1": d.t1, "kind": d.kind, "clips": d.junk.len(), "bytes": d.bytes(), "marked": d.marked.len(), "marked_bytes": d.marked_bytes(), "at": d.at, "dry": d.dry, "mver": d.mver }))
        .collect();
    Ok(json!({
        "epoch": epoch_head(&e),
        "accuracy": accuracy(&all), "by_version": by_version, "decisions": decisions,
        "misses": misses, "fixed": fixed, "rejected_whole": rejected_whole,
        "suggestions": sugg_json, "matrix": matrix_json(&mx),
        "base": { "clips": ctx.base.junk.len(), "bytes": ctx.base.junk.values().sum::<i64>(), "blocks": ctx.base.blocks.len(), "ready": ctx.base.ready },
        "stability": stability(&e, &ctx.decs, iters, suggs.len()),
        "knobs": method::knobs_json(&e.method, &e.role, cfg.ai.min_conf),
        "zones": e.zones,
        "history": method::history(conn, e.id).map_err(e2s)?,
        "runs": runs(conn, Some(e.id), 10).map_err(e2s)?,
        "broken": broken(conn, &e, 60).map_err(e2s)?,
    }))
}

/// The overview of «История и обучение»: every epoch with a role.
pub fn overview(conn: &Connection, cfg: &Config) -> Result<Value, String> {
    let mut rows = Vec::new();
    let mut total_mx: BTreeMap<(String, String), (i64, i64)> = BTreeMap::new();
    let mut all_decs: Vec<Dec> = Vec::new();
    for e in analysis::role_epochs(conn, None).map_err(e2s)? {
        let decs = decisions(conn, e.id).map_err(e2s)?;
        let words = clip_words(conn, e.id).map_err(e2s)?;
        let iters = iterations(conn, e.id).map_err(e2s)?;
        let br = broken(conn, &e, 0).map_err(e2s)?;
        let (suggs, misses, hard) = if decs.is_empty() && words.is_empty() {
            (0, 0, 0)
        } else {
            let ctx = Ctx::load(conn, &e).map_err(e2s)?;
            let diags = diagnosed(conn, &e, &ctx, 400).map_err(e2s)?;
            let (mx, ai_rows) = ai_rows_of(conn, &e, &ctx).map_err(e2s)?;
            for (k, v) in mx {
                let t = total_mx.entry(k).or_default();
                t.0 += v.0;
                t.1 += v.1;
            }
            let pairs: Vec<(Facts, Vec<Cause>)> = diags.iter().map(|(f, c, _)| (f.clone(), c.clone())).collect();
            let open = diags.iter().filter(|(_, c, _)| !c.iter().all(|x| x.code == "fixed")).count();
            let hard = diags.iter().filter(|(_, c, _)| c.iter().all(|x| x.hard)).count();
            (suggestions(&e, &pairs, &ai_rows, cfg.ai.min_conf).len(), open, hard)
        };
        let refs: Vec<&Dec> = decs.iter().collect();
        rows.push(json!({
            "epoch": epoch_head(&e), "acc": accuracy(&refs), "words": words.len(), "misses": misses, "hard": hard, "suggestions": suggs,
            "iterations": iters, "stability": stability(&e, &decs, iters, suggs), "broken": br,
        }));
        all_decs.extend(decs);
    }
    let refs: Vec<&Dec> = all_decs.iter().collect();
    let mut st = conn
        .prepare(
            "SELECT d.id, d.epoch_id, d.action, d.reason, d.marked, d.clips, d.bytes, d.at, d.dry, d.mver, coalesce(json_extract(d.features,'$.kind'),''), coalesce(json_extract(d.features,'$.path'),''),
                    c.name, coalesce(e.name,'')
             FROM decisions d LEFT JOIN cameras c ON c.id=d.camera_id LEFT JOIN epochs e ON e.id=d.epoch_id ORDER BY d.at DESC, d.id DESC LIMIT 60",
        )
        .map_err(e2s)?;
    let recent: Vec<Value> = st
        .query_map([], |r| {
            Ok(json!({
                "id": r.get::<_, i64>(0)?, "epoch_id": r.get::<_, i64>(1)?, "action": r.get::<_, String>(2)?, "reason": r.get::<_, String>(3)?,
                "marked": r.get::<_, i64>(4)?, "clips": r.get::<_, i64>(5)?, "bytes": r.get::<_, i64>(6)?, "at": r.get::<_, i64>(7)?, "dry": r.get::<_, i64>(8)? == 1,
                "mver": r.get::<_, i64>(9)?, "kind": r.get::<_, String>(10)?, "path": r.get::<_, String>(11)?, "camera": r.get::<_, Option<String>>(12)?, "epoch": r.get::<_, String>(13)?,
            }))
        })
        .map_err(e2s)?
        .collect::<Result<_, _>>()
        .map_err(e2s)?;
    Ok(json!({ "epochs": rows, "total": accuracy(&refs), "matrix": matrix_json(&total_mx), "recent": recent, "runs": runs(conn, None, 10).map_err(e2s)? }))
}

// ---------------------------------------------------------------- applying a change

/// The epoch's method and zones after a change (`set`: key -> value, null = back to the default).
pub fn changed(e: &EpochInfo, set: &Map<String, Value>) -> Result<Method, String> {
    let mut m = e.method.clone();
    for (k, v) in set {
        m = m.with(k, v)?;
    }
    Ok(m)
}

fn check_zones(z: &str) -> Result<(), String> {
    let v: Value = serde_json::from_str(z).map_err(|_| "зоны: ожидался список".to_string())?;
    crate::profiles::parse_zones(&v).map(|_| ())
}

pub fn forecast_change(conn: &Connection, cfg: &Config, epoch_id: i64, set: &Map<String, Value>, zones: Option<&str>) -> Result<Value, String> {
    let e = epoch(conn, epoch_id)?;
    if let Some(z) = zones {
        check_zones(z)?;
    }
    let m = changed(&e, set)?;
    let ctx = Ctx::load(conn, &e).map_err(e2s)?;
    let fc = forecast(conn, cfg, &e, &ctx, &m, zones).map_err(e2s)?;
    Ok(json!({ "forecast": fc, "diff": method::diff(&e.method, &m, &e.zones, zones.unwrap_or(&e.zones), &e.role, cfg.ai.min_conf) }))
}

/// Junk proposed for the epoch right now: blocks and their junk clips.
fn snapshot(conn: &Connection, epoch_id: i64) -> rusqlite::Result<Value> {
    let mut st = conn.prepare("SELECT id, kind, t0, t1, clips, bytes, mver FROM blocks WHERE epoch_id=?1 AND status IN ('new','later') ORDER BY t0")?;
    let blocks: Vec<Value> = st
        .query_map([epoch_id], |r| Ok(json!({ "id": r.get::<_, i64>(0)?, "kind": r.get::<_, String>(1)?, "t0": r.get::<_, i64>(2)?, "t1": r.get::<_, i64>(3)?, "clips": r.get::<_, i64>(4)?, "bytes": r.get::<_, i64>(5)?, "mver": r.get::<_, i64>(6)? })))?
        .collect::<Result<_, _>>()?;
    let mut st = conn.prepare("SELECT bc.path, bc.ts, bc.size FROM block_clips bc JOIN blocks b ON b.id=bc.block_id WHERE b.epoch_id=?1 AND b.status IN ('new','later') AND bc.keep=0")?;
    let mut junk = Map::new();
    for r in st.query_map([epoch_id], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?, r.get::<_, i64>(2)?)))? {
        let (p, ts, size) = r?;
        junk.insert(p, json!([ts, size]));
    }
    Ok(json!({ "blocks": blocks, "junk": junk }))
}

/// What changed between two snapshots: blocks that grew, shrank, appeared or went; clips that
/// left the junk or came into it.
pub fn compare(before: &Value, after: &Value) -> Value {
    let empty = Map::new();
    let bj = before["junk"].as_object().unwrap_or(&empty);
    let aj = after["junk"].as_object().unwrap_or(&empty);
    let clip = |p: &String, v: &Value| json!({ "p": p, "ts": v[0], "size": v[1] });
    let mut left: Vec<Value> = bj.iter().filter(|(p, _)| !aj.contains_key(*p)).map(|(p, v)| clip(p, v)).collect();
    let mut came: Vec<Value> = aj.iter().filter(|(p, _)| !bj.contains_key(*p)).map(|(p, v)| clip(p, v)).collect();
    let bytes = |l: &[Value]| l.iter().map(|c| c["size"].as_i64().unwrap_or(0)).sum::<i64>();
    let (left_n, left_b, came_n, came_b) = (left.len(), bytes(&left), came.len(), bytes(&came));
    left.sort_by_key(|c| c["ts"].as_i64());
    came.sort_by_key(|c| c["ts"].as_i64());
    left.truncate(300);
    came.truncate(300);
    let no = Vec::new();
    let bb = before["blocks"].as_array().unwrap_or(&no);
    let ab = after["blocks"].as_array().unwrap_or(&no);
    let overlap = |x: &Value, y: &Value| x["t0"].as_i64() <= y["t1"].as_i64() && y["t0"].as_i64() <= x["t1"].as_i64();
    let mut blocks = Vec::new();
    for a in ab {
        let olds: Vec<&Value> = bb.iter().filter(|b| overlap(a, b)).collect();
        let was: i64 = olds.iter().map(|b| b["bytes"].as_i64().unwrap_or(0)).sum();
        let now = a["bytes"].as_i64().unwrap_or(0);
        let change = if olds.is_empty() {
            "new"
        } else if now > was + (was / 50) {
            "grew"
        } else if now + (was / 50) < was {
            "shrank"
        } else {
            "same"
        };
        blocks.push(json!({ "change": change, "kind": a["kind"], "t0": a["t0"], "t1": a["t1"], "clips": a["clips"], "bytes": now, "was_bytes": was, "was_blocks": olds.len() }));
    }
    for b in bb.iter().filter(|b| !ab.iter().any(|a| overlap(a, b))) {
        blocks.push(json!({ "change": "gone", "kind": b["kind"], "t0": b["t0"], "t1": b["t1"], "clips": 0, "bytes": 0, "was_bytes": b["bytes"], "was_blocks": 1 }));
    }
    blocks.sort_by_key(|b| b["t0"].as_i64());
    let tot = |m: &Map<String, Value>| (m.len(), m.values().map(|v| v[1].as_i64().unwrap_or(0)).sum::<i64>());
    let (b_n, b_b) = tot(bj);
    let (a_n, a_b) = tot(aj);
    json!({
        "before": { "blocks": bb.len(), "clips": b_n, "bytes": b_b }, "after": { "blocks": ab.len(), "clips": a_n, "bytes": a_b },
        "left": { "clips": left_n, "bytes": left_b, "list": left }, "came": { "clips": came_n, "bytes": came_b, "list": came },
        "blocks": blocks,
    })
}

/// Lays the AI answers (and the user's word) over every detector verdict of the epoch again.
pub(crate) fn ai_apply_epoch(conn: &Connection, e: &EpochInfo) -> rusqlite::Result<usize> {
    let (t0, t1) = e.ts_range();
    let paths: Vec<String> = conn
        .prepare("SELECT path FROM detect WHERE camera_id=?1 AND ts>=?2 AND ts<?3 AND state=1")?
        .query_map(params![e.camera_id, t0, t1], |r| r.get(0))?
        .collect::<Result<_, _>>()?;
    conn.execute_batch("BEGIN IMMEDIATE")?;
    for p in &paths {
        if let Err(x) = ai::apply_effective(conn, e.camera_id, p) {
            let _ = conn.execute_batch("ROLLBACK");
            return Err(x);
        }
    }
    conn.execute_batch("COMMIT")?;
    ai::refresh_block_counts(conn)?;
    Ok(paths.len())
}

fn insert_run(conn: &Connection, e: &EpochInfo, state: &str, steps: &[&str], before: &Value, note: &str) -> rusqlite::Result<i64> {
    conn.execute(
        "INSERT INTO learn_runs(epoch_id,ver,state,steps,before,started,note) VALUES(?1,?2,?3,?4,?5,?6,?7)",
        params![e.id, e.mver, state, json!(steps).to_string(), before.to_string(), db::now(), note],
    )?;
    Ok(conn.last_insert_rowid())
}

fn finish_run(conn: &Connection, run_id: i64, epoch_id: i64, state: &str, note: &str) -> rusqlite::Result<()> {
    let before: Value = conn.query_row("SELECT before FROM learn_runs WHERE id=?1", [run_id], |r| r.get::<_, String>(0)).map(|s| serde_json::from_str(&s).unwrap_or(Value::Null))?;
    let after = compare(&before, &snapshot(conn, epoch_id)?);
    // The clip lists of "before" are not needed any more: the comparison keeps what matters.
    let slim = json!({ "blocks": before["blocks"], "clips": after["before"]["clips"], "bytes": after["before"]["bytes"] });
    conn.execute(
        "UPDATE learn_runs SET state=?2, after=?3, before=?4, finished=?5, note=?6 WHERE id=?1",
        params![run_id, state, after.to_string(), slim.to_string(), db::now(), note],
    )?;
    Ok(())
}

/// Re-runs of the epoch, newest first (a "running" run with no job behind it was interrupted).
pub fn runs(conn: &Connection, epoch_id: Option<i64>, limit: usize) -> rusqlite::Result<Vec<Value>> {
    let mut st = conn.prepare(
        "SELECT r.id, r.epoch_id, r.ver, r.state, r.steps, r.after, r.started, r.finished, coalesce(r.note,''), c.name, coalesce(e.name,'')
         FROM learn_runs r JOIN epochs e ON e.id=r.epoch_id JOIN cameras c ON c.id=e.camera_id WHERE (?1 IS NULL OR r.epoch_id=?1) ORDER BY r.id DESC LIMIT ?2",
    )?;
    let v = st
        .query_map(params![epoch_id, limit as i64], |r| {
            Ok(json!({
                "id": r.get::<_, i64>(0)?, "epoch_id": r.get::<_, i64>(1)?, "ver": r.get::<_, i64>(2)?, "state": r.get::<_, String>(3)?,
                "steps": serde_json::from_str::<Value>(&r.get::<_, String>(4)?).unwrap_or(Value::Null),
                "after": r.get::<_, Option<String>>(5)?.and_then(|s| serde_json::from_str::<Value>(&s).ok()),
                "started": r.get::<_, i64>(6)?, "finished": r.get::<_, Option<i64>>(7)?, "note": r.get::<_, String>(8)?,
                "camera": r.get::<_, String>(9)?, "epoch": r.get::<_, String>(10)?,
            }))
        })?
        .collect::<Result<_, _>>();
    v
}

/// After a new version: the steps that need no video run at once (seconds); the rest waits for the
/// re-run job. Returns {ver, steps, background, run}.
fn after_change(conn: &mut Connection, cfg: &Config, old: &EpochInfo, ver: i64) -> Result<Value, String> {
    let e = epoch(conn, old.id)?;
    let steps = steps_of(&old.method, &e.method, old.zones != e.zones);
    let ids: Vec<&str> = steps.iter().map(|s| s.id()).collect();
    let _ = crate::profiles::export_camera(conn, cfg, e.camera_id);
    if steps.contains(&Rerun::Motion) || steps.contains(&Rerun::Escalate) {
        let before = snapshot(conn, e.id).map_err(e2s)?;
        let run = insert_run(conn, &e, "pending", &ids, &before, "нужен пересчёт по видео или вопрос ИИ: запустите «Пересчитать»").map_err(e2s)?;
        return Ok(json!({ "ver": ver, "steps": ids, "background": true, "run_id": run }));
    }
    let before = snapshot(conn, e.id).map_err(e2s)?;
    let run = insert_run(conn, &e, "running", &ids, &before, "").map_err(e2s)?;
    let mut note = Vec::new();
    if steps.contains(&Rerun::Rejudge) {
        if let Some(model) = db::kv_get(conn, "detect_model_id") {
            let r = detect::rejudge_epoch(conn, &e, &model).map_err(e2s)?;
            note.push(format!("вердикты по сохранённым рамкам: {} (изменилось {})", r.rejudged + r.rehashed, r.changed));
            if r.kept > 0 {
                note.push(format!("{} клипов детектор пересмотрит по видео: запустите «Пересчитать»", r.kept));
            }
        }
    }
    if steps.contains(&Rerun::Rejudge) || steps.contains(&Rerun::AiApply) {
        let n = ai_apply_epoch(conn, &e).map_err(e2s)?;
        note.push(format!("ответы ИИ наложены заново: {n}"));
    }
    blocks::build(conn, Some(&[e.camera_id]))?;
    // Rows the stored boxes could not convert wait for the detector: the run stays open for «Пересчитать».
    let rest = plan_steps(conn, cfg, &e)?;
    let state = if rest.contains(&"detect") || rest.contains(&"motion") { "pending" } else { "done" };
    finish_run(conn, run, e.id, state, &note.join("; ")).map_err(e2s)?;
    Ok(json!({ "ver": ver, "steps": ids, "background": false, "run_id": run, "run": runs(conn, Some(e.id), 1).map_err(e2s)?.pop() }))
}

/// The user pressed «Применить»: a new version of the epoch's method (and zones).
pub fn apply(conn: &mut Connection, cfg: &Config, epoch_id: i64, set: &Map<String, Value>, zones: Option<&str>, origin: &str, note: &str) -> Result<Value, String> {
    let e = epoch(conn, epoch_id)?;
    if let Some(z) = zones {
        check_zones(z)?;
    }
    let m = changed(&e, set)?;
    let origin = if origin == "suggestion" { "suggestion" } else { "manual" };
    let ctx = Ctx::load(conn, &e).map_err(e2s)?;
    let fc = forecast(conn, cfg, &e, &ctx, &m, zones).map_err(e2s)?;
    let ver = method::commit(conn, epoch_id, &m, zones, origin, note, &fc, cfg.ai.min_conf)?;
    if ver == e.mver {
        return Err("Ничего не изменилось: значения совпадают с текущей версией".into());
    }
    after_change(conn, cfg, &e, ver)
}

pub fn rollback(conn: &mut Connection, cfg: &Config, epoch_id: i64, ver: i64) -> Result<Value, String> {
    let e = epoch(conn, epoch_id)?;
    let new = method::rollback(conn, epoch_id, ver, cfg.ai.min_conf)?;
    if new == e.mver {
        return Err("Эта версия уже действует".into());
    }
    after_change(conn, cfg, &e, new)
}

/// Zones that came from an answer of Claude Code: a new version of the epoch's method (origin `zones`, `note` says whose),
/// and a **pending** re-run record, so the usual «Пересчитать» can bring the results to it. Nothing is recomputed here and
/// no profile file is written (the caller exports once per camera). Returns the new version, `None` when the zones are the same.
pub fn zones_version(conn: &Connection, cfg: &Config, epoch_id: i64, zones: &str, note: &str) -> Result<Option<i64>, String> {
    check_zones(zones)?;
    let e = epoch(conn, epoch_id)?;
    let ver = method::commit(conn, epoch_id, &e.method, Some(zones), "zones", note, &json!({}), cfg.ai.min_conf)?;
    if ver == e.mver {
        return Ok(None);
    }
    let steps = steps_of(&e.method, &e.method, true);
    let ids: Vec<&str> = steps.iter().map(|s| s.id()).collect();
    let before = snapshot(conn, e.id).map_err(e2s)?;
    insert_run(conn, &e, "pending", &ids, &before, "зоны от Claude Code: запустите «Пересчитать»").map_err(e2s)?;
    Ok(Some(ver))
}

// ---------------------------------------------------------------- the re-run job

/// Steps a re-run of the epoch needs now (from the state of its results, not from history).
fn plan_steps(conn: &Connection, cfg: &Config, e: &EpochInfo) -> Result<Vec<&'static str>, String> {
    let mut s: Vec<&'static str> = Vec::new();
    if analysis::needs_analysis(&e.role) {
        let h = analysis::current_hash(conn, &e.method.mp(), e).map_err(e2s)?;
        if !analysis::stale_rows(conn, e, &h).map_err(e2s)?.is_empty() {
            s.push("motion");
        }
        if detect::wants_detect(&e.role) {
            if let Ok(model) = detect::model_status(cfg) {
                let dh = detect::hash_for(&model, &e.method.dp(), &h);
                let (t0, t1) = e.ts_range();
                let stale: i64 = conn.query_row("SELECT count(*) FROM detect WHERE camera_id=?1 AND ts>=?2 AND ts<?3 AND hash<>?4", params![e.camera_id, t0, t1, dh], |r| r.get(0)).map_err(e2s)?;
                if s.contains(&"motion") || stale > 0 {
                    s.push("detect");
                }
            }
            if cfg.ai.ollama.enabled && (s.contains(&"detect") || escalate::unanswered(conn, cfg, e.id).map_err(e2s)? > 0) {
                s.push("escalate");
            }
        }
    }
    s.push("ai_apply");
    s.push("blocks");
    Ok(s)
}

/// Starts the re-run of what the epoch's latest change touched. Returns the run id.
pub fn start_rerun(job: Arc<StageJob>, cfg: Config, db_path: PathBuf, epoch_id: i64, cloud: bool) -> Result<i64, String> {
    let conn = db::open(&db_path).map_err(e2s)?;
    let e = epoch(&conn, epoch_id)?;
    let steps = plan_steps(&conn, &cfg, &e)?;
    if steps.iter().any(|s| *s == "motion" || *s == "detect") {
        analysis::check_ready(&cfg)?;
    }
    // An unfinished run keeps its "before": the comparison is against the state before the change.
    let prev: Option<i64> = conn
        .query_row("SELECT id FROM learn_runs WHERE epoch_id=?1 AND state IN ('pending','running','stopped','error') ORDER BY id DESC LIMIT 1", [epoch_id], |r| r.get(0))
        .optional()
        .map_err(e2s)?;
    job.begin("learn", cfg.resources.workers.clamp(1, 8), 0, Vec::new())?;
    let run_id = match prev {
        Some(id) => {
            conn.execute("UPDATE learn_runs SET state='running', ver=?2, steps=?3, note='' WHERE id=?1", params![id, e.mver, json!(steps).to_string()]).map_err(e2s)?;
            id
        }
        None => {
            let before = snapshot(&conn, e.id).map_err(e2s)?;
            insert_run(&conn, &e, "running", &steps, &before, "").map_err(e2s)?
        }
    };
    job.note(format!("{} · версия методики {}: {}", e.label(), e.mver, steps.iter().map(|s| step_ru(s)).collect::<Vec<_>>().join(" → ")));
    std::thread::spawn(move || {
        if cfg.resources.prevent_sleep {
            sys::keep_awake(true);
        }
        let r = run_one(&job, &cfg, &db_path, &e, &steps, run_id, cloud);
        sys::keep_awake(false);
        job.end(r);
    });
    Ok(run_id)
}

/// One epoch's re-run inside a job: the steps, then the run record gets its state (done, stopped, error, or pending when
/// something could not be finished and the epoch waits for «Пересчитать» again).
fn run_one(job: &Arc<StageJob>, cfg: &Config, db_path: &Path, e: &EpochInfo, steps: &[&str], run_id: i64, cloud: bool) -> Result<(), String> {
    let r = run_steps(job, cfg, db_path, e, steps, cloud);
    let stopped = job.cancelled();
    let mut state = if r.is_err() { "error" } else if stopped { "stopped" } else { "done" };
    let mut note = r.as_ref().err().cloned().unwrap_or_default();
    let fin = db::open(db_path).map_err(e2s).and_then(|c| {
        // Something the steps could not finish (the share or Ollama away): the run waits for «Пересчитать».
        if state == "done" {
            let rest: Vec<&str> = epoch(&c, e.id).and_then(|e2| plan_steps(&c, cfg, &e2)).unwrap_or_default().into_iter().filter(|s| matches!(*s, "motion" | "detect" | "escalate")).collect();
            if !rest.is_empty() {
                state = "pending";
                note = format!("не всё пересчитано: {} — см. сообщения задачи; запустите «Пересчитать» ещё раз", rest.iter().map(|s| step_ru(s)).collect::<Vec<_>>().join(", "));
            }
        }
        finish_run(&c, run_id, e.id, state, &note).map_err(e2s)
    });
    r.and(fin)
}

/// The re-run of several epochs one after another in ONE job (the batch of Claude's zones: «пересчитать сейчас»). Every epoch
/// gets its own run record, as with a single re-run; an unfinished earlier run of the epoch is continued. Returns the run ids.
/// Epochs that cannot be re-run (no role) are left out and named in the second value.
pub fn start_rerun_queue(job: Arc<StageJob>, cfg: Config, db_path: PathBuf, epoch_ids: &[i64]) -> Result<(Vec<i64>, Vec<i64>), String> {
    let conn = db::open(&db_path).map_err(e2s)?;
    let mut plan: Vec<(EpochInfo, Vec<&'static str>, i64)> = Vec::new();
    let mut left_out = Vec::new();
    for id in epoch_ids {
        let Ok(e) = epoch(&conn, *id) else {
            left_out.push(*id);
            continue;
        };
        let steps = plan_steps(&conn, &cfg, &e)?;
        plan.push((e, steps, 0));
    }
    if plan.is_empty() {
        return Err("нечего пересчитывать".into());
    }
    if plan.iter().any(|(_, s, _)| s.iter().any(|x| *x == "motion" || *x == "detect")) {
        analysis::check_ready(&cfg)?;
    }
    job.begin("learn", cfg.resources.workers.clamp(1, 8), 0, Vec::new())?;
    for (e, steps, run_id) in plan.iter_mut() {
        let prev: Option<i64> = conn
            .query_row("SELECT id FROM learn_runs WHERE epoch_id=?1 AND state IN ('pending','running','stopped','error') ORDER BY id DESC LIMIT 1", [e.id], |r| r.get(0))
            .optional()
            .map_err(e2s)?;
        *run_id = match prev {
            Some(id) => {
                conn.execute("UPDATE learn_runs SET state='running', ver=?2, steps=?3, note='' WHERE id=?1", params![id, e.mver, json!(steps).to_string()]).map_err(e2s)?;
                id
            }
            None => {
                let before = snapshot(&conn, e.id).map_err(e2s)?;
                insert_run(&conn, e, "running", steps, &before, "").map_err(e2s)?
            }
        };
    }
    let runs: Vec<i64> = plan.iter().map(|p| p.2).collect();
    job.note(format!("пересчёт после ответов Claude Code: эпох {}", plan.len()));
    std::thread::spawn(move || {
        if cfg.resources.prevent_sleep {
            sys::keep_awake(true);
        }
        let mut result = Ok(());
        for (e, steps, run_id) in &plan {
            if job.cancelled() {
                // the epochs not reached stay «в ожидании» for the usual button
                if let Ok(c) = db::open(&db_path) {
                    let _ = finish_run(&c, *run_id, e.id, "stopped", "остановлено до начала");
                }
                continue;
            }
            job.note(format!("{} · версия методики {}: {}", e.label(), e.mver, steps.iter().map(|s| step_ru(s)).collect::<Vec<_>>().join(" → ")));
            if let Err(x) = run_one(&job, &cfg, &db_path, e, steps, *run_id, false) {
                result = Err(x);
                break;
            }
        }
        sys::keep_awake(false);
        job.end(result);
    });
    Ok((runs, left_out))
}

fn run_steps(job: &Arc<StageJob>, cfg: &Config, db_path: &Path, e: &EpochInfo, steps: &[&str], cloud: bool) -> Result<(), String> {
    let n = steps.len();
    let one = || vec![Unit { name: e.label(), id: e.id, state: "queued".into(), ..Default::default() }];
    for (i, s) in steps.iter().enumerate() {
        if job.cancelled() {
            break;
        }
        let label = format!("{}/{} · {}", i + 1, n, step_ru(s));
        match *s {
            "motion" => {
                job.restep(&label, one());
                analysis::run_motion(job, cfg, db_path, &Params::default(), vec![e.clone()], &MotionOpts { scope: Scope::All, limit: None, only_stale: true, since: None, keep_done: false })?;
            }
            "detect" => {
                let model = detect::model_status(cfg)?;
                db::kv_set(&db::open(db_path).map_err(e2s)?, "detect_model_id", &model).map_err(e2s)?;
                job.restep(&label, one());
                detect::run_detect(job, cfg, db_path, &model, vec![e.clone()], &DetOpts { limit: None, samples: e.role == "nursery", only_stale: true, since: None })?;
            }
            "escalate" => {
                let conn = db::open(db_path).map_err(e2s)?;
                let items = escalate::queue(&conn, Some(&[e.id])).map_err(e2s)?;
                let opts = EscOpts { limit: None, local: true, cloud, since: None };
                job.restep(&label, escalate::units(cfg, &opts));
                if !items.is_empty() {
                    escalate::run(job, cfg, db_path, items, &opts)?;
                }
            }
            "ai_apply" => {
                job.restep(&label, one());
                let conn = db::open(db_path).map_err(e2s)?;
                let k = ai_apply_epoch(&conn, e).map_err(e2s)?;
                job.unit(0, |u| {
                    u.state = "done".into();
                    u.message = format!("вердиктов пересчитано: {k}");
                });
            }
            "blocks" => {
                job.restep(&label, one());
                let mut conn = db::open(db_path).map_err(e2s)?;
                let r = blocks::build(&mut conn, Some(&[e.camera_id]))?;
                job.unit(0, |u| {
                    u.state = "done".into();
                    u.message = format!("блоков: {}", r["blocks"]);
                });
            }
            _ => {}
        }
    }
    Ok(())
}

/// CLI `camclean learn`: the overview as JSON.
pub fn run_blocking(cfg: &Config, db_path: &Path) -> Result<(), String> {
    let conn = db::open(db_path).map_err(e2s)?;
    let v = overview(&conn, cfg)?;
    println!("{}", serde_json::to_string_pretty(&v).map_err(|e| e.to_string())?);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compare_tells_which_blocks_changed_and_which_clips_left() {
        let before = json!({
            "blocks": [{ "kind": "calm", "t0": 0, "t1": 100, "clips": 3, "bytes": 300 }, { "kind": "calm", "t0": 500, "t1": 600, "clips": 1, "bytes": 100 }],
            "junk": { "a": [10, 100], "b": [20, 100], "c": [30, 100], "d": [550, 100] },
        });
        let after = json!({
            "blocks": [{ "kind": "calm", "t0": 0, "t1": 20, "clips": 2, "bytes": 200 }, { "kind": "calm", "t0": 900, "t1": 950, "clips": 1, "bytes": 100 }],
            "junk": { "a": [10, 100], "b": [20, 100], "x": [920, 100] },
        });
        let c = compare(&before, &after);
        assert_eq!(c["left"]["clips"], 2);
        assert_eq!(c["came"]["clips"], 1);
        let kinds: Vec<&str> = c["blocks"].as_array().unwrap().iter().map(|b| b["change"].as_str().unwrap()).collect();
        assert_eq!(kinds, vec!["shrank", "gone", "new"]);
    }

    #[test]
    fn rounding_down_keeps_the_marked_clip_above_a_lowered_threshold() {
        assert_eq!(floor_to(0.27, 0.05), 0.25);
        assert_eq!(floor_to(0.30, 0.05), 0.30);
        assert!(floor2(0.00237) <= 0.00237 && floor2(0.00237) > 0.0022);
    }

    fn world() -> Connection {
        let conn = db::open(Path::new(":memory:")).unwrap();
        conn.execute_batch(
            "INSERT INTO cameras(id,name) VALUES (1,'camA');
             INSERT INTO files(camera_id,path,top,ts,size,ts_src,seen_run,missing) VALUES (1,'a/1.mp4','a',100,10,0,1,0),(1,'a/2.mp4','a',200,10,0,1,0),(1,'a/3.mp4','a',300,10,0,1,0),(1,'a/4.mp4','a',400,10,0,1,0);
             INSERT INTO blocks(id,camera_id,epoch_id,role,kind,t0,t1,clips,bytes,reason,params,method,created,status)
               VALUES (7,1,5,'garden','calm',100,400,4,40,'r','{}','b2',1,'new');
             INSERT INTO block_clips(block_id,camera_id,path,ts,size,keep,marked) VALUES
               (7,1,'a/1.mp4',100,10,0,0),(7,1,'a/2.mp4',200,10,0,1),(7,1,'a/3.mp4',300,10,0,0),(7,1,'a/4.mp4',400,10,0,0);",
        )
        .unwrap();
        conn
    }

    #[test]
    fn a_repeated_dry_approval_counts_once_and_marks_are_kept_clips() {
        let conn = world();
        let feat = r#"{"kind":"calm","t0":100,"t1":400,"marked_paths":["a/2.mp4"]}"#;
        for (batch, at) in [(1, 10), (2, 20)] {
            conn.execute("INSERT INTO quarantine_batches(id,block_id,camera_id,state,dry,dir,clips,bytes,created) VALUES (?1,7,1,'dry',1,'',3,30,?2)", params![batch, at]).unwrap();
            for p in ["a/1.mp4", "a/3.mp4", "a/4.mp4"] {
                conn.execute("INSERT INTO quarantine_items(batch_id,camera_id,path,size,ts,state) VALUES (?1,1,?2,10,0,0)", params![batch, p]).unwrap();
            }
            conn.execute("INSERT INTO decisions(block_id,camera_id,epoch_id,action,reason,marked,clips,bytes,features,at,dry) VALUES (7,1,5,'approve_except','',1,3,30,?1,?2,1)", params![feat, at]).unwrap();
        }
        let d = decisions(&conn, 5).unwrap();
        assert_eq!(d.len(), 1, "the earlier dry approval is superseded");
        assert_eq!(d[0].junk.len(), 3);
        assert_eq!(d[0].marked.len(), 1);
        let acc = accuracy(&d.iter().collect::<Vec<_>>());
        assert_eq!(acc["edited"]["bytes"], 30);
        assert_eq!(acc["edited"]["marked_bytes"], 10);
        let t = truth(&d, &HashMap::new());
        assert_eq!(t["a/2.mp4"].0, true);
        assert_eq!(t["a/1.mp4"].0, false);
    }

    #[test]
    fn a_weak_person_below_the_threshold_suggests_a_lower_one() {
        let e = EpochInfo { id: 5, camera_id: 1, camera: "camA".into(), name: String::new(), role: "garden".into(), zones: "[]".into(), start: 0, end: 1, method: Method::default(), mver: 0, pend: 1, from_day: 0 };
        let f = Facts {
            motion: Some(Motion { state: 1, night: false, m_all: 0.05, m_out: 0.03, blob: 0.02, zblob: None }),
            det: Some(DetRow { id: 1, verdict: "unsure".into(), base: "unsure".into(), src: "yolo".into() }),
            boxes: vec![StoredBox { rowid: 1, t: 1.0, cls: "person".into(), conf: 0.27, b: [0.1, 0.1, 0.2, 0.4], moving: Some(0.4), in_zone: true, counted: false, geo: Some(true) }],
            ..Default::default()
        };
        let c = diagnose(&e, &f);
        assert!(c.iter().any(|x| x.code == "weak" && x.fix == Some(Fix::Knob("person_conf", 0.25))), "{c:?}");
        let s = suggestions(&e, &[(f, c)], &[], 0.6);
        assert_eq!(s[0].set["person_conf"], json!(0.25));
    }

    #[test]
    fn a_person_outside_the_zones_suggests_a_wider_zone() {
        let e = EpochInfo { id: 5, camera_id: 1, camera: "camA".into(), name: String::new(), role: "garden".into(), zones: r#"[{"kind":"plausible","points":[[0,0.5],[1,0.5],[1,1]]}]"#.into(), start: 0, end: 1, method: Method::default(), mver: 0, pend: 1, from_day: 0 };
        let f = Facts {
            motion: Some(Motion { state: 1, night: false, m_all: 0.05, m_out: 0.03, blob: 0.02, zblob: Some(0.0) }),
            det: Some(DetRow { id: 1, verdict: "none".into(), base: "none".into(), src: "yolo".into() }),
            boxes: vec![StoredBox { rowid: 1, t: 1.0, cls: "person".into(), conf: 0.8, b: [0.1, 0.1, 0.2, 0.3], moving: Some(0.4), in_zone: false, counted: false, geo: Some(false) }],
            ..Default::default()
        };
        let c = diagnose(&e, &f);
        assert!(c.iter().any(|x| x.code == "zone"), "{c:?}");
        let s = suggestions(&e, &[(f, c)], &[], 0.6);
        let z: Vec<Value> = serde_json::from_str(s[0].zones.as_ref().unwrap()).unwrap();
        assert_eq!(z.len(), 2, "the old zone stays, a rectangle is added");
    }
}

#[cfg(test)]
mod probe {
    use super::*;

    /// Manual check on a copy of a real database: `CAMCLEAN_PROBE_DB=... cargo test probe -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn stored_verdicts_match_the_rejudged_ones() {
        let Ok(path) = std::env::var("CAMCLEAN_PROBE_DB") else { return };
        let conn = db::open(Path::new(&path)).unwrap();
        let epoch_id: i64 = std::env::var("CAMCLEAN_PROBE_EPOCH").ok().and_then(|s| s.parse().ok()).unwrap_or(632);
        let e = epoch(&conn, epoch_id).unwrap();
        let model = db::kv_get(&conn, "detect_model_id").unwrap();
        let mh = analysis::current_hash(&conn, &e.method.mp(), &e).unwrap();
        let sim = detect::simulate_verdicts(&conn, &e, &model, &mh, &e.method.dp()).unwrap();
        let (t0, t1) = e.ts_range();
        let mut st = conn.prepare("SELECT path, coalesce(json_extract(yolo,'$.verdict'), verdict), hash FROM detect WHERE camera_id=?1 AND ts>=?2 AND ts<?3 AND state=1").unwrap();
        let rows: Vec<(String, String, String)> = st.query_map(params![e.camera_id, t0, t1], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).unwrap().collect::<Result<_, _>>().unwrap();
        let mut diff: BTreeMap<(String, String), usize> = BTreeMap::new();
        for (p, v, _) in &rows {
            let s = sim.get(p).map(|x| x.0.clone()).unwrap_or_else(|| "-".into());
            if &s != v {
                *diff.entry((v.clone(), s)).or_default() += 1;
            }
        }
        println!("rows {} simulated {} mismatches {:?}", rows.len(), sim.len(), diff);
        let m2 = e.method.with("strong_conf", &json!(0.45)).unwrap();
        let a = blocks::simulate(&conn, &e, &e.method).unwrap();
        let b = blocks::simulate(&conn, &e, &m2).unwrap();
        println!("findings {} -> {}, junk {} -> {}", a.findings, b.findings, a.junk.len(), b.junk.len());
    }
}
