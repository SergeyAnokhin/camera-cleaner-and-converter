//! The method of an epoch (stage M5, docs/design.md §6): which thresholds the pipeline uses for
//! this epoch. The defaults live in the code (`BlockParams`, `DParams`, motion `Params`, the AI
//! settings); an epoch only stores what the user changed (`epochs.method`, JSON of overrides).
//! Every change is a new **version** (`method_versions`: params, zones, diff, note, forecast),
//! written to the camera's profile file too, and can be rolled back.
//!
//! Results of the stages carry hashes of the parameters they were computed with. An epoch
//! without overrides produces exactly the parameter texts of the defaults, so its hashes do not
//! change; an override changes only this epoch's hashes, and only its results become stale.

use crate::blocks::BlockParams;
use crate::detect::DParams;
use crate::motion::Params;
use crate::db;
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Map, Value};

/// How a value is shown.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Unit {
    /// A share of the frame, shown in percent with two digits.
    Share,
    /// A confidence 0..1, shown in percent.
    Conf,
    /// Seconds, shown in minutes.
    Secs,
    /// A plain number.
    Num,
}

/// What has to be computed again after a change of this knob.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Rerun {
    /// Rebuild the blocks (seconds, no video).
    Blocks,
    /// Lay the AI answers over the detector again (no video, no AI).
    AiApply,
    /// New verdicts of the detector from the stored boxes (no video).
    Rejudge,
    /// Ask the local AI again about the doubtful clips (minutes per nine clips).
    Escalate,
    /// Motion of the epoch's clips again, then the detector (video: hours).
    Motion,
}

impl Rerun {
    pub fn id(self) -> &'static str {
        match self {
            Rerun::Blocks => "blocks",
            Rerun::AiApply => "ai_apply",
            Rerun::Rejudge => "rejudge",
            Rerun::Escalate => "escalate",
            Rerun::Motion => "motion",
        }
    }
}

pub struct Knob {
    pub key: &'static str,
    pub group: &'static str,
    pub label: &'static str,
    pub help: &'static str,
    pub unit: Unit,
    pub min: f64,
    pub max: f64,
    pub rerun: Rerun,
}

/// Numeric knobs an epoch may override. Lower bounds keep what the stored data can answer:
/// the detector keeps animal boxes from 0.30 and person boxes from 0.15 only.
pub const KNOBS: &[Knob] = &[
    Knob { key: "static_day", group: "blocks", label: "порог «статики» днём", help: "клип статичен, если вне шумовой маски меняется меньше этой доли кадра", unit: Unit::Share, min: 0.0002, max: 0.05, rerun: Rerun::Blocks },
    Knob { key: "static_night", group: "blocks", label: "порог «статики» ночью", help: "то же для ИК-клипов (шум выше)", unit: Unit::Share, min: 0.0002, max: 0.05, rerun: Rerun::Blocks },
    Knob { key: "calm_day", group: "blocks", label: "порог «спокойно» днём", help: "клип спокоен, если крупнейшее движущееся пятно вне маски меньше этой доли кадра", unit: Unit::Share, min: 0.0005, max: 0.1, rerun: Rerun::Blocks },
    Knob { key: "calm_night", group: "blocks", label: "порог «спокойно» ночью", help: "то же для ИК-клипов", unit: Unit::Share, min: 0.0005, max: 0.1, rerun: Rerun::Blocks },
    Knob { key: "static_min", group: "blocks", label: "статика не короче", help: "сколько подряд должна длиться статика, чтобы стать блоком (детская, ловушки, комнаты)", unit: Unit::Secs, min: 0.0, max: 7200.0, rerun: Rerun::Blocks },
    Knob { key: "timelapse", group: "blocks", label: "шаг таймлапса", help: "из статичного блока остаётся 1 клип на этот интервал", unit: Unit::Secs, min: 60.0, max: 3600.0, rerun: Rerun::Blocks },
    Knob { key: "person_conf", group: "detect", label: "порог человека (YOLO)", help: "уверенность, с которой движущаяся рамка «человек» засчитывается", unit: Unit::Conf, min: 0.20, max: 0.95, rerun: Rerun::Rejudge },
    Knob { key: "animal_conf", group: "detect", label: "порог зверя (YOLO)", help: "уверенность для прочих зверей COCO (овца, корова, медведь…)", unit: Unit::Conf, min: 0.30, max: 0.95, rerun: Rerun::Rejudge },
    Knob { key: "pet_conf", group: "detect", label: "порог кошки/собаки (YOLO)", help: "ниже — «спорное: вид неизвестен»", unit: Unit::Conf, min: 0.30, max: 0.95, rerun: Rerun::Rejudge },
    Knob { key: "strong_conf", group: "detect", label: "уверенно с одного кадра", help: "выше этой уверенности объекту хватает одного кадра, ниже нужны два", unit: Unit::Conf, min: 0.30, max: 0.99, rerun: Rerun::Rejudge },
    Knob { key: "night_blob", group: "detect", label: "ночное пятно в зоне зверей", help: "ночью пятно движения такого размера без рамки YOLO — «спорное»", unit: Unit::Share, min: 0.001, max: 0.1, rerun: Rerun::Rejudge },
    Knob { key: "mask_share", group: "motion", label: "шумовая маска: клетка шумит, если двигалась в", help: "доле клипов-образцов; выше — маска уже (меньше кадра скрыто)", unit: Unit::Conf, min: 0.10, max: 0.95, rerun: Rerun::Motion },
    Knob { key: "mask_dilate", group: "motion", label: "шумовая маска: расширение", help: "на сколько клеток (2 px) маска растёт вокруг шумящих клеток", unit: Unit::Num, min: 0.0, max: 6.0, rerun: Rerun::Motion },
    Knob { key: "min_conf", group: "ai", label: "порог уверенности ответа ИИ", help: "ответ ИИ ниже порога вердикт не меняет", unit: Unit::Conf, min: 0.30, max: 0.99, rerun: Rerun::AiApply },
];

/// Prompt versions an epoch may use (`ai::prompt_for`).
pub const PROMPTS: &[(&str, &str)] = &[
    ("q2", "q2 — зверь только при видимом теле; ловушки и провода — «никого»"),
    ("q3", "q3 — как q2, плюс: тёмный ИК-кадр без ясного тела — «не понять», хищник только при ясной голове и теле"),
];

/// Answer classes of the local model a user may stop trusting for an epoch (they then stay doubtful and go to the cloud).
pub const DISTRUST: &[&str] = &["predator", "wild", "pet", "person", "bird", "noise", "nothing"];

pub fn knob(key: &str) -> Option<&'static Knob> {
    KNOBS.iter().find(|k| k.key == key)
}

/// The overrides of one epoch.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Method(pub Map<String, Value>);

impl Method {
    /// Reads the stored JSON; unknown keys and bad values are dropped (the defaults apply).
    pub fn parse(s: &str) -> Method {
        let mut out = Map::new();
        if let Ok(Value::Object(o)) = serde_json::from_str::<Value>(s) {
            for (k, v) in o {
                if let Some(kn) = knob(&k) {
                    if let Some(x) = v.as_f64().filter(|x| x.is_finite() && *x >= kn.min && *x <= kn.max) {
                        out.insert(k, json!(x));
                    }
                } else if k == "prompt" {
                    if let Some(p) = v.as_str().filter(|p| PROMPTS.iter().any(|q| q.0 == *p)) {
                        out.insert(k, json!(p));
                    }
                } else if k == "distrust" {
                    if let Some(a) = v.as_array() {
                        let mut list: Vec<&str> = a.iter().filter_map(Value::as_str).filter(|c| DISTRUST.contains(c)).collect();
                        list.sort_unstable();
                        list.dedup();
                        if !list.is_empty() {
                            out.insert(k, json!(list));
                        }
                    }
                } else if k == "broken" {
                    if v.as_bool() == Some(true) {
                        out.insert(k, json!(true));
                    }
                }
            }
        }
        Method(out)
    }

    /// Canonical text (keys sorted): stored in the database and compared.
    pub fn text(&self) -> String {
        let sorted: std::collections::BTreeMap<&String, &Value> = self.0.iter().collect();
        serde_json::to_string(&sorted).unwrap_or_else(|_| "{}".into())
    }

    #[cfg(test)]
    pub fn is_default(&self) -> bool {
        self.0.is_empty()
    }

    pub fn f(&self, key: &str) -> Option<f64> {
        self.0.get(key).and_then(Value::as_f64)
    }

    pub fn bp(&self) -> BlockParams {
        let mut b = BlockParams::default();
        if let Some(v) = self.f("static_day") {
            b.static_day = v as f32;
        }
        if let Some(v) = self.f("static_night") {
            b.static_night = v as f32;
        }
        if let Some(v) = self.f("calm_day") {
            b.calm_day = v as f32;
        }
        if let Some(v) = self.f("calm_night") {
            b.calm_night = v as f32;
        }
        if let Some(v) = self.f("timelapse") {
            b.timelapse = v.round() as i64;
        }
        b
    }

    /// Minimum length of a static stretch, when the user changed it for this epoch.
    pub fn static_min(&self) -> Option<i64> {
        self.f("static_min").map(|v| v.round() as i64)
    }

    pub fn dp(&self) -> DParams {
        let mut d = DParams::default();
        if let Some(v) = self.f("person_conf") {
            d.person_conf = v as f32;
        }
        if let Some(v) = self.f("animal_conf") {
            d.animal_conf = v as f32;
        }
        if let Some(v) = self.f("pet_conf") {
            d.pet_conf = v as f32;
        }
        if let Some(v) = self.f("strong_conf") {
            d.strong_conf = v as f32;
        }
        if let Some(v) = self.f("night_blob") {
            d.night_blob = v as f32;
        }
        d
    }

    pub fn mp(&self) -> Params {
        let mut p = Params::default();
        if let Some(v) = self.f("mask_share") {
            p.mask_share = v as f32;
        }
        if let Some(v) = self.f("mask_dilate") {
            p.mask_dilate = v.round() as usize;
        }
        p
    }

    /// The epoch's own threshold for AI answers (`None` = the one in the settings).
    pub fn min_conf(&self) -> Option<f64> {
        self.f("min_conf")
    }

    pub fn prompt(&self) -> &str {
        self.0.get("prompt").and_then(Value::as_str).unwrap_or(crate::ai::PVER)
    }

    /// Classes of the local model that do not decide on their own in this epoch.
    pub fn distrust(&self) -> Vec<String> {
        self.0.get("distrust").and_then(Value::as_array).map(|a| a.iter().filter_map(|v| v.as_str().map(String::from)).collect()).unwrap_or_default()
    }

    /// Clips ffmpeg cannot read are proposed as one block for a manual decision.
    pub fn broken(&self) -> bool {
        self.0.get("broken").and_then(Value::as_bool) == Some(true)
    }

    /// A copy with one value changed (`Value::Null` = back to the default). Validates the value.
    pub fn with(&self, key: &str, value: &Value) -> Result<Method, String> {
        let mut m = self.0.clone();
        if value.is_null() {
            m.remove(key);
            return Ok(Method(m));
        }
        if let Some(k) = knob(key) {
            let x = value.as_f64().ok_or("ожидалось число")?;
            if !x.is_finite() || x < k.min - 1e-9 || x > k.max + 1e-9 {
                return Err(format!("«{}»: допустимо от {} до {}", k.label, show(k.unit, k.min), show(k.unit, k.max)));
            }
            m.insert(key.into(), json!(x));
        } else if key == "prompt" {
            let p = value.as_str().ok_or("ожидалась версия вопроса")?;
            if !PROMPTS.iter().any(|q| q.0 == p) {
                return Err(format!("неизвестная версия вопроса «{p}»"));
            }
            if p == crate::ai::PVER {
                m.remove(key);
            } else {
                m.insert(key.into(), json!(p));
            }
        } else if key == "distrust" {
            let a = value.as_array().ok_or("ожидался список классов")?;
            let mut list: Vec<String> = Vec::new();
            for v in a {
                let c = v.as_str().ok_or("класс — строка")?;
                if !DISTRUST.contains(&c) {
                    return Err(format!("неизвестный класс «{c}»"));
                }
                list.push(c.into());
            }
            list.sort();
            list.dedup();
            if list.is_empty() {
                m.remove(key);
            } else {
                m.insert(key.into(), json!(list));
            }
        } else if key == "broken" {
            if value.as_bool() == Some(true) {
                m.insert(key.into(), json!(true));
            } else {
                m.remove(key);
            }
        } else {
            return Err(format!("неизвестный параметр «{key}»"));
        }
        Ok(Method(Method::parse(&Value::Object(m).to_string()).0))
    }

    /// What has to be computed again to bring results from `self` to `other`.
    pub fn reruns_to(&self, other: &Method) -> Vec<Rerun> {
        let mut out = Vec::new();
        let keys: std::collections::BTreeSet<&String> = self.0.keys().chain(other.0.keys()).collect();
        for k in keys {
            if self.0.get(k) == other.0.get(k) {
                continue;
            }
            let r = match k.as_str() {
                "prompt" => Rerun::Escalate,
                "distrust" => Rerun::AiApply,
                "broken" => Rerun::Blocks,
                _ => knob(k).map(|kn| kn.rerun).unwrap_or(Rerun::Blocks),
            };
            out.push(r);
        }
        out.push(Rerun::Blocks);
        out.sort();
        out.dedup();
        out
    }
}

/// Russian text of a value.
pub fn show(unit: Unit, v: f64) -> String {
    let n = |x: f64, d: usize| format!("{x:.d$}").replace('.', ",");
    match unit {
        Unit::Share => format!("{} %", n(v * 100.0, if v < 0.01 { 2 } else { 1 })),
        Unit::Conf => format!("{} %", n(v * 100.0, 0)),
        Unit::Secs => format!("{} мин", n(v / 60.0, if v % 60.0 == 0.0 { 0 } else { 1 })),
        Unit::Num => n(v, 0),
    }
}

/// Defaults of every knob for an epoch of `role` (`min_conf` from the settings).
pub fn default_of(key: &str, role: &str, settings_min_conf: f64) -> Value {
    let b = BlockParams::default();
    let d = DParams::default();
    let p = Params::default();
    match key {
        "static_day" => json!(b.static_day),
        "static_night" => json!(b.static_night),
        "calm_day" => json!(b.calm_day),
        "calm_night" => json!(b.calm_night),
        "timelapse" => json!(b.timelapse),
        "static_min" => match crate::blocks::policy(role) {
            crate::blocks::Policy::Static { min_secs, .. } => json!(min_secs),
            _ => Value::Null,
        },
        "person_conf" => json!(d.person_conf),
        "animal_conf" => json!(d.animal_conf),
        "pet_conf" => json!(d.pet_conf),
        "strong_conf" => json!(d.strong_conf),
        "night_blob" => json!(d.night_blob),
        "mask_share" => json!(p.mask_share),
        "mask_dilate" => json!(p.mask_dilate),
        "min_conf" => json!(settings_min_conf),
        "prompt" => json!(crate::ai::PVER),
        "distrust" => json!([]),
        "broken" => json!(false),
        _ => Value::Null,
    }
}

/// Russian label and text of a value of any key (also prompt, distrust, broken, zones).
pub fn describe(key: &str, v: &Value) -> (String, String) {
    if let Some(k) = knob(key) {
        let t = v.as_f64().map(|x| show(k.unit, x)).unwrap_or_else(|| "по умолчанию".into());
        return (k.label.into(), t);
    }
    match key {
        "prompt" => ("версия вопроса ИИ".into(), v.as_str().unwrap_or(crate::ai::PVER).into()),
        "distrust" => (
            "классы Ollama, которые не решают сами".into(),
            v.as_array().filter(|a| !a.is_empty()).map(|a| a.iter().filter_map(Value::as_str).map(crate::ai::class_label).collect::<Vec<_>>().join(", ")).unwrap_or_else(|| "нет".into()),
        ),
        "broken" => ("битые файлы — блоком на решение".into(), if v.as_bool() == Some(true) { "да" } else { "нет" }.into()),
        "zones" => ("зоны эпохи".into(), v.as_str().map(zones_text).unwrap_or_default()),
        _ => (key.into(), v.to_string()),
    }
}

fn zones_text(z: &str) -> String {
    let list: Vec<Value> = serde_json::from_str(z).unwrap_or_default();
    let p = list.iter().filter(|x| x["kind"] == "plausible").count();
    let n = list.iter().filter(|x| x["kind"] == "noise").count();
    let c = list.iter().filter(|x| x["kind"] == "clear").count();
    format!("«ходят люди/звери»: {p}, «только шум»: {n}{}", if c > 0 { format!(", «не шум» (снята авто-маска): {c}") } else { String::new() })
}

/// Differences between two states of an epoch: `[{key, label, from, to}]`.
pub fn diff(a: &Method, b: &Method, za: &str, zb: &str, role: &str, min_conf: f64) -> Vec<Value> {
    let mut out = Vec::new();
    let keys: std::collections::BTreeSet<&String> = a.0.keys().chain(b.0.keys()).collect();
    for k in keys {
        let (va, vb) = (a.0.get(k).cloned(), b.0.get(k).cloned());
        if va == vb {
            continue;
        }
        let va = va.unwrap_or_else(|| default_of(k, role, min_conf));
        let vb = vb.unwrap_or_else(|| default_of(k, role, min_conf));
        let (label, from) = describe(k, &va);
        let (_, to) = describe(k, &vb);
        out.push(json!({ "key": k, "label": label, "from": from, "to": to }));
    }
    if za != zb {
        out.push(json!({ "key": "zones", "label": "зоны эпохи", "from": zones_text(za), "to": zones_text(zb) }));
    }
    out
}

/// (method, version) of an epoch.
pub fn load(conn: &Connection, epoch_id: i64) -> rusqlite::Result<(Method, i64)> {
    let row: Option<(String, i64)> = conn.query_row("SELECT method, method_ver FROM epochs WHERE id=?1", [epoch_id], |r| Ok((r.get(0)?, r.get(1)?))).optional()?;
    Ok(row.map(|(m, v)| (Method::parse(&m), v)).unwrap_or_default())
}

/// Every method this epoch ever had (and the defaults): results computed with any of them can be
/// converted without video when only the judging thresholds differ.
pub fn known(conn: &Connection, epoch_id: i64) -> rusqlite::Result<Vec<Method>> {
    let mut out = vec![Method::default()];
    let mut st = conn.prepare("SELECT params FROM method_versions WHERE epoch_id=?1 ORDER BY ver")?;
    for p in st.query_map([epoch_id], |r| r.get::<_, String>(0))? {
        let m = Method::parse(&p?);
        if !out.contains(&m) {
            out.push(m);
        }
    }
    let (cur, _) = load(conn, epoch_id)?;
    if !out.contains(&cur) {
        out.push(cur);
    }
    Ok(out)
}

/// Writes a new version of the epoch's method (and zones). Returns the new version number, or the
/// current one when nothing changed. The caller rewrites the profile file.
#[allow(clippy::too_many_arguments)]
pub fn commit(conn: &Connection, epoch_id: i64, new: &Method, new_zones: Option<&str>, origin: &str, note: &str, forecast: &Value, settings_min_conf: f64) -> Result<i64, String> {
    let e2s = |x: rusqlite::Error| x.to_string();
    let (cur_m, cur_v, zones, role): (String, i64, String, String) = conn
        .query_row("SELECT method, method_ver, zones, role FROM epochs WHERE id=?1", [epoch_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
        .map_err(|_| "эпоха не найдена".to_string())?;
    let cur = Method::parse(&cur_m);
    let zb = new_zones.unwrap_or(&zones).to_string();
    // Version 0 keeps how the epoch looked before its first change (defaults, old zones): rollback target.
    remember_base_zones(conn, epoch_id).map_err(e2s)?;
    let d = diff(&cur, new, &zones, &zb, &role, settings_min_conf);
    if d.is_empty() {
        return Ok(cur_v);
    }
    let next = cur_v + 1;
    let now = db::now();
    conn.execute(
        "INSERT INTO method_versions(epoch_id,ver,params,zones,diff,note,origin,forecast,at) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9)",
        params![epoch_id, next, new.text(), zb, Value::Array(d).to_string(), note.chars().take(600).collect::<String>(), origin, forecast.to_string(), now],
    )
    .map_err(e2s)?;
    conn.execute("UPDATE epochs SET method=?2, method_ver=?3, zones=?4, updated=?5 WHERE id=?1", params![epoch_id, new.text(), next, zb, now]).map_err(e2s)?;
    Ok(next)
}

/// Rolls the epoch back to version `ver` (0 = the defaults and the zones before the first version):
/// a new version with the old values, so the history stays complete.
pub fn rollback(conn: &Connection, epoch_id: i64, ver: i64, settings_min_conf: f64) -> Result<i64, String> {
    let (params_txt, zones): (String, String) = conn
        .query_row("SELECT params, zones FROM method_versions WHERE epoch_id=?1 AND ver=?2", params![epoch_id, ver], |r| Ok((r.get(0)?, r.get(1)?)))
        .optional()
        .map_err(|e| e.to_string())?
        .ok_or("нет такой версии")?;
    let m = Method::parse(&params_txt);
    commit(conn, epoch_id, &m, Some(&zones), "rollback", &format!("откат к версии {ver}"), &json!({}), settings_min_conf)
}

/// Remembers the zones an epoch had before its first version (so a rollback to "0" restores them).
pub fn remember_base_zones(conn: &Connection, epoch_id: i64) -> rusqlite::Result<()> {
    let has: i64 = conn.query_row("SELECT count(*) FROM method_versions WHERE epoch_id=?1", [epoch_id], |r| r.get(0))?;
    if has == 0 {
        conn.execute(
            "INSERT INTO method_versions(epoch_id,ver,params,zones,diff,note,origin,forecast,at)
             SELECT id, 0, '{}', zones, '[]', 'исходная методика (по умолчанию)', 'base', '{}', ?2 FROM epochs WHERE id=?1",
            params![epoch_id, db::now()],
        )?;
    }
    Ok(())
}

/// The history of an epoch, newest first.
pub fn history(conn: &Connection, epoch_id: i64) -> rusqlite::Result<Vec<Value>> {
    let mut st = conn.prepare("SELECT ver, params, diff, note, origin, forecast, at FROM method_versions WHERE epoch_id=?1 ORDER BY ver DESC")?;
    let v = st
        .query_map([epoch_id], |r| {
            Ok(json!({
                "ver": r.get::<_, i64>(0)?, "params": serde_json::from_str::<Value>(&r.get::<_, String>(1)?).unwrap_or(Value::Null),
                "diff": serde_json::from_str::<Value>(&r.get::<_, String>(2)?).unwrap_or(Value::Null), "note": r.get::<_, String>(3)?,
                "origin": r.get::<_, String>(4)?, "forecast": serde_json::from_str::<Value>(&r.get::<_, String>(5)?).unwrap_or(Value::Null), "at": r.get::<_, i64>(6)?,
            }))
        })?
        .collect::<Result<_, _>>();
    v
}

/// A zone change made on the epoch screen is a version of the method too (it changes what the
/// analysis sees). Called after the zones were saved; `old` = zones before the save.
pub fn note_zones(conn: &Connection, epoch_id: i64, old: &str, settings_min_conf: f64) -> Result<Option<i64>, String> {
    let (cur_m, new_zones, role): (String, String, String) =
        conn.query_row("SELECT method, zones, role FROM epochs WHERE id=?1", [epoch_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).map_err(|e| e.to_string())?;
    if old == new_zones || role.is_empty() {
        return Ok(None);
    }
    // Write the base version with the old zones first, then the change.
    conn.execute("UPDATE epochs SET zones=?2 WHERE id=?1", params![epoch_id, old]).map_err(|e| e.to_string())?;
    remember_base_zones(conn, epoch_id).map_err(|e| e.to_string())?;
    let m = Method::parse(&cur_m);
    commit(conn, epoch_id, &m, Some(&new_zones), "zones", "зоны изменены на экране эпохи", &json!({}), settings_min_conf).map(Some)
}

/// The knobs of an epoch for the screen: current value, default, unit, limits.
pub fn knobs_json(m: &Method, role: &str, settings_min_conf: f64) -> Value {
    let mut list: Vec<Value> = KNOBS
        .iter()
        .filter(|k| !(k.key == "static_min" || k.key == "timelapse") || matches!(crate::blocks::policy(role), crate::blocks::Policy::Static { .. }))
        .filter(|k| !(k.key.starts_with("calm") && !matches!(crate::blocks::policy(role), crate::blocks::Policy::Calm)))
        .filter(|k| !(k.key.starts_with("static_") && k.key != "static_min" && !matches!(crate::blocks::policy(role), crate::blocks::Policy::Static { .. })))
        .map(|k| {
            let def = default_of(k.key, role, settings_min_conf);
            json!({
                "key": k.key, "group": k.group, "label": k.label, "help": k.help, "unit": format!("{:?}", k.unit).to_lowercase(),
                "min": k.min, "max": k.max, "rerun": k.rerun.id(), "default": def, "value": m.0.get(k.key).cloned().unwrap_or(def.clone()),
                "changed": m.0.contains_key(k.key),
            })
        })
        .collect();
    list.push(json!({ "key": "prompt", "group": "ai", "label": "версия вопроса ИИ", "unit": "choice", "choices": PROMPTS.iter().map(|p| json!({ "id": p.0, "label": p.1 })).collect::<Vec<_>>(), "value": m.prompt(), "default": crate::ai::PVER, "rerun": "escalate", "changed": m.0.contains_key("prompt") }));
    list.push(json!({ "key": "distrust", "group": "ai", "label": "классы Ollama, которые не решают сами (идут на перепроверку облаком)", "unit": "set", "choices": DISTRUST.iter().map(|c| json!({ "id": c, "label": crate::ai::class_label(c) })).collect::<Vec<_>>(), "value": m.distrust(), "default": [], "rerun": "ai_apply", "changed": m.0.contains_key("distrust") }));
    list.push(json!({ "key": "broken", "group": "blocks", "label": "битые файлы (ffmpeg не читает) — отдельным блоком на решение", "unit": "bool", "value": m.broken(), "default": false, "rerun": "blocks", "changed": m.broken() }));
    Value::Array(list)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_epoch_without_overrides_keeps_the_default_hashes() {
        let m = Method::parse("{}");
        assert_eq!(m.bp().text(), BlockParams::default().text());
        assert_eq!(m.dp().text(), DParams::default().text());
        assert_eq!(m.mp().text(), Params::default().text());
        assert_eq!(m.text(), "{}");
    }

    #[test]
    fn values_are_validated_and_bad_ones_dropped() {
        let m = Method::parse(r#"{"person_conf":0.3,"pet_conf":5,"mask_share":"x","foo":1,"prompt":"q9","distrust":["predator","DROP TABLE"],"broken":true}"#);
        assert_eq!(m.f("person_conf"), Some(0.3));
        assert_eq!(m.f("pet_conf"), None, "out of range");
        assert_eq!(m.f("mask_share"), None);
        assert!(!m.0.contains_key("foo") && !m.0.contains_key("prompt"));
        assert_eq!(m.distrust(), vec!["predator".to_string()]);
        assert!(m.broken());
        assert!(m.with("person_conf", &json!(0.05)).is_err(), "below what the stored boxes can answer");
        assert!(m.with("nope", &json!(1)).is_err());
        let back = m.with("person_conf", &Value::Null).unwrap();
        assert_eq!(back.f("person_conf"), None);
        assert_eq!(m.with("prompt", &json!("q2")).unwrap().0.get("prompt"), None, "the default prompt is not stored");
    }

    #[test]
    fn a_threshold_change_changes_only_its_stage_hash_and_names_the_reruns() {
        let a = Method::default();
        let b = a.with("person_conf", &json!(0.30)).unwrap();
        assert_ne!(a.dp().text(), b.dp().text());
        assert_eq!(a.bp().text(), b.bp().text());
        assert_eq!(a.mp().text(), b.mp().text());
        assert_eq!(a.reruns_to(&b), vec![Rerun::Blocks, Rerun::Rejudge]);
        let c = a.with("mask_share", &json!(0.5)).unwrap();
        assert_eq!(a.reruns_to(&c), vec![Rerun::Blocks, Rerun::Motion]);
        assert_eq!(c.mp().profile_text(), Params::default().profile_text(), "a narrower mask does not need new samples");
        assert_eq!(a.reruns_to(&a.with("timelapse", &json!(300)).unwrap()), vec![Rerun::Blocks]);
    }

    #[test]
    fn versions_are_written_with_a_diff_and_can_be_rolled_back() {
        let conn = crate::db::open(std::path::Path::new(":memory:")).unwrap();
        conn.execute_batch("INSERT INTO cameras(id,name) VALUES(1,'c'); INSERT INTO epochs(id,camera_id,start_day,role,zones,created,updated) VALUES(7,1,100,'garden','[]',0,0);").unwrap();
        remember_base_zones(&conn, 7).unwrap();
        let m1 = Method::default().with("calm_day", &json!(0.005)).unwrap();
        let v1 = commit(&conn, 7, &m1, None, "suggestion", "тест", &json!({"clips": -3}), 0.6).unwrap();
        assert_eq!(v1, 1);
        assert_eq!(commit(&conn, 7, &m1, None, "manual", "", &json!({}), 0.6).unwrap(), 1, "no change, no version");
        let v2 = commit(&conn, 7, &m1.with("person_conf", &json!(0.3)).unwrap(), Some(r#"[{"kind":"plausible","points":[[0,0],[1,0],[1,1]]}]"#), "zones", "", &json!({}), 0.6).unwrap();
        assert_eq!(v2, 2);
        let h = history(&conn, 7).unwrap();
        assert_eq!(h[0]["diff"].as_array().unwrap().len(), 2, "threshold and zones: {}", h[0]["diff"]);
        assert_eq!(h[1]["diff"][0]["from"], "0,80 %");
        assert_eq!(h[1]["diff"][0]["to"], "0,50 %");
        let v3 = rollback(&conn, 7, 0, 0.6).unwrap();
        assert_eq!(v3, 3);
        let (m, v) = load(&conn, 7).unwrap();
        assert!(m.is_default());
        assert_eq!(v, 3);
        let zones: String = conn.query_row("SELECT zones FROM epochs WHERE id=7", [], |r| r.get(0)).unwrap();
        assert_eq!(zones, "[]", "the zones before the first version come back");
        assert_eq!(known(&conn, 7).unwrap().len(), 3, "defaults, v1, v2");
    }
}
