//! Backup and restore of everything the user typed in by hand: settings (`camclean.toml`), epochs
//! with their names, roles, notes, zones, method versions and re-encode quality, the boundaries the
//! user removed, the user's own verdicts about clips and decisions about blocks.
//!
//! Not in the backup (it can be recomputed): the file index, frames, motion, detector results,
//! blocks, quarantine and converter journals. A backup is one JSON file in `storage.backups`
//! (git-ignored: it names cameras and rooms), found by camera **name**, not by database id, so it
//! can be restored into a fresh database after a new index.

use crate::config::Config;
use crate::method::Method;
use crate::{db, profiles, timeparse};
use rusqlite::{params, Connection, OptionalExtension};
use serde::Serialize;
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

pub const FORMAT: &str = "camclean-backup";
pub const VERSION: i64 = 1;

/// Per-camera keys of `kv` that are the user's own choice (not measurements).
const CAMERA_KV: &[&str] = &["epochs_sens", "monthly_drift_ok"];
/// An automatic copy is made at most this often, and only when something changed.
const AUTO_EVERY_SECS: i64 = 6 * 3600;
/// How many copies of each automatic kind are kept; manual copies are never removed.
const KEEP_AUTO: usize = 30;
const KEEP_PRE_RESTORE: usize = 10;
const KEEP_PRE_APPLY: usize = 10;

fn e2s(e: rusqlite::Error) -> String {
    e.to_string()
}

fn json_or(s: &str, fallback: Value) -> Value {
    serde_json::from_str(s).unwrap_or(fallback)
}

// ---------------------------------------------------------------- building

/// Everything typed in by hand, as one JSON document (not yet a file).
pub fn build(conn: &Connection, cfg: &Config) -> Result<Value, String> {
    let cameras: Vec<(i64, String)> = conn
        .prepare("SELECT id,name FROM cameras ORDER BY name")
        .and_then(|mut st| st.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<Result<_, _>>())
        .map_err(e2s)?;
    let (mut n_epochs, mut n_named, mut n_zones, mut n_versions) = (0usize, 0usize, 0usize, 0usize);
    let mut cams = Vec::new();
    for (id, name) in &cameras {
        let mut epochs = Vec::new();
        let mut st = conn
            .prepare("SELECT id,start_day,name,role,note,zones,no_cloud,cloud_ok,confirmed,origin,score,method,method_ver,convert,created,updated FROM epochs WHERE camera_id=?1 ORDER BY start_day")
            .map_err(e2s)?;
        type Row = (i64, i64, String, String, String, String, i64, i64, i64, String, Option<f64>, String, i64, String, i64, i64);
        let rows: Vec<Row> = st
            .query_map([id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?, r.get(7)?, r.get(8)?, r.get(9)?, r.get(10)?, r.get(11)?, r.get(12)?, r.get(13)?, r.get(14)?, r.get(15)?)))
            .map_err(e2s)?
            .collect::<Result<_, _>>()
            .map_err(e2s)?;
        for (eid, start, ename, role, note, zones, no_cloud, cloud_ok, confirmed, origin, score, method, method_ver, convert, created, updated) in rows {
            let zones = json_or(&zones, json!([]));
            n_epochs += 1;
            n_zones += zones.as_array().map_or(0, Vec::len);
            if !ename.is_empty() || !role.is_empty() {
                n_named += 1;
            }
            let mut vst = conn.prepare("SELECT ver,params,zones,diff,note,origin,forecast,at FROM method_versions WHERE epoch_id=?1 ORDER BY ver").map_err(e2s)?;
            let versions: Vec<Value> = vst
                .query_map([eid], |r| {
                    Ok(json!({
                        "ver": r.get::<_, i64>(0)?, "params": json_or(&r.get::<_, String>(1)?, json!({})), "zones": json_or(&r.get::<_, String>(2)?, json!([])),
                        "diff": json_or(&r.get::<_, String>(3)?, json!([])), "note": r.get::<_, String>(4)?, "origin": r.get::<_, String>(5)?,
                        "forecast": json_or(&r.get::<_, String>(6)?, json!({})), "at": r.get::<_, i64>(7)?,
                    }))
                })
                .map_err(e2s)?
                .collect::<Result<_, _>>()
                .map_err(e2s)?;
            n_versions += versions.len();
            epochs.push(json!({
                "start_day": start, "start": timeparse::day_iso(start), "name": ename, "role": role, "note": note, "zones": zones,
                "no_cloud": no_cloud != 0, "cloud_ok": cloud_ok != 0, "confirmed": confirmed != 0, "origin": origin, "score": score,
                "method": json_or(&method, json!({})), "method_ver": method_ver, "convert": json_or(&convert, json!({})),
                "created": created, "updated": updated, "method_versions": versions,
            }));
        }
        let rejects: Vec<i64> = conn
            .prepare("SELECT day FROM epoch_rejects WHERE camera_id=?1 ORDER BY day")
            .and_then(|mut st| st.query_map([id], |r| r.get(0))?.collect::<Result<_, _>>())
            .map_err(e2s)?;
        let mut kv = Map::new();
        for k in CAMERA_KV {
            if let Some(v) = db::kv_get(conn, &format!("{k}:{id}")) {
                kv.insert((*k).to_string(), json!(v));
            }
        }
        if epochs.is_empty() && rejects.is_empty() && kv.is_empty() {
            continue;
        }
        cams.push(json!({ "name": name, "epochs": epochs, "epoch_rejects": rejects, "kv": kv }));
    }

    let verdicts: Vec<Value> = conn
        .prepare(
            "SELECT c.name, a.path, a.ts, a.cls, coalesce(a.species,''), a.pver, a.dhash, a.at
             FROM ai_verdicts a JOIN cameras c ON c.id=a.camera_id WHERE a.provider='user' ORDER BY a.id",
        )
        .and_then(|mut st| {
            st.query_map([], |r| {
                Ok(json!({ "camera": r.get::<_, String>(0)?, "path": r.get::<_, String>(1)?, "ts": r.get::<_, i64>(2)?, "cls": r.get::<_, String>(3)?, "species": r.get::<_, String>(4)?, "pver": r.get::<_, String>(5)?, "dhash": r.get::<_, String>(6)?, "at": r.get::<_, i64>(7)? }))
            })?
            .collect::<Result<_, _>>()
        })
        .map_err(e2s)?;
    let decisions: Vec<Value> = conn
        .prepare(
            "SELECT c.name, e.start_day, d.action, d.reason, d.marked, d.clips, d.bytes, d.features, d.at, d.mver, d.dry
             FROM decisions d JOIN cameras c ON c.id=d.camera_id LEFT JOIN epochs e ON e.id=d.epoch_id ORDER BY d.id",
        )
        .and_then(|mut st| {
            st.query_map([], |r| {
                Ok(json!({
                    "camera": r.get::<_, String>(0)?, "epoch_start": r.get::<_, Option<i64>>(1)?, "action": r.get::<_, String>(2)?, "reason": r.get::<_, String>(3)?,
                    "marked": r.get::<_, i64>(4)?, "clips": r.get::<_, i64>(5)?, "bytes": r.get::<_, i64>(6)?, "features": json_or(&r.get::<_, String>(7)?, json!({})),
                    "at": r.get::<_, i64>(8)?, "mver": r.get::<_, i64>(9)?, "dry": r.get::<_, i64>(10)? != 0,
                }))
            })?
            .collect::<Result<_, _>>()
        })
        .map_err(e2s)?;
    let mut kv = Map::new();
    if let Some(v) = db::kv_get(conn, "guide_done") {
        kv.insert("guide_done".into(), json!(v));
    }
    let summary = json!({ "cameras": cams.len(), "epochs": n_epochs, "named": n_named, "zones": n_zones, "versions": n_versions, "verdicts": verdicts.len(), "decisions": decisions.len() });
    let body = json!({ "cameras": cams, "user_verdicts": verdicts, "decisions": decisions, "kv": kv, "config": serde_json::to_value(cfg).map_err(|e| e.to_string())?, "summary": summary });
    Ok(body)
}

/// Fingerprint of the epochs of every camera (boundaries, roles, names, zones, methods, removed boundaries): "did anybody touch
/// the epochs since", without the verdicts and decisions that keep growing while the user works.
pub fn epochs_fingerprint(conn: &Connection, cfg: &Config) -> Result<String, String> {
    let body = build(conn, cfg)?;
    let mut cams = body["cameras"].clone();
    for c in cams.as_array_mut().into_iter().flatten() {
        for e in c["epochs"].as_array_mut().into_iter().flatten() {
            // `updated` moves on every save; the content is what matters
            if let Some(o) = e.as_object_mut() {
                o.remove("updated");
                // a score read back from a copy can differ from the stored one in the last bit (JSON floats): round it
                if let Some(s) = o.get("score").and_then(Value::as_f64) {
                    o.insert("score".into(), json!((s * 1e9).round() / 1e9));
                }
            }
        }
    }
    Ok(fingerprint(&cams))
}

/// Fingerprint of the content (not of the time it was made): "has anything changed since the last copy".
fn fingerprint(body: &Value) -> String {
    db::fnv_hex(&[body.to_string().as_bytes()])
}

fn wrap(body: Value, kind: &str, now: i64) -> Value {
    let fp = fingerprint(&body);
    let mut m = match body {
        Value::Object(m) => m,
        _ => Map::new(),
    };
    m.insert("format".into(), json!(FORMAT));
    m.insert("version".into(), json!(VERSION));
    m.insert("kind".into(), json!(kind));
    m.insert("created".into(), json!(now));
    m.insert("app".into(), json!(env!("CARGO_PKG_VERSION")));
    m.insert("schema".into(), json!(db::SCHEMA_VERSION));
    m.insert("fingerprint".into(), json!(fp));
    Value::Object(m)
}

// ---------------------------------------------------------------- files

pub fn dir(cfg: &Config) -> PathBuf {
    PathBuf::from(&cfg.storage.backups)
}

/// `camclean-manual-20261219-141502.json`: kind and UTC time.
fn file_name(kind: &str, now: i64) -> String {
    let (day, sec) = (now.div_euclid(86400), now.rem_euclid(86400));
    let (y, m, d) = timeparse::civil_from_days(day);
    format!("camclean-{kind}-{y:04}{m:02}{d:02}-{:02}{:02}{:02}.json", sec / 3600, sec % 3600 / 60, sec % 60)
}

/// A file name that may be read from the backup folder: ours, no folders.
pub fn name_ok(name: &str) -> bool {
    name.starts_with("camclean-") && name.ends_with(".json") && !name.ends_with(".meta.json") && !name.contains("..") && name.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

fn meta_path(path: &Path) -> PathBuf {
    path.with_extension("meta.json")
}

fn write_atomic(path: &Path, text: &str) -> Result<(), String> {
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, text).map_err(|e| format!("{}: {e}", tmp.display()))?;
    std::fs::rename(&tmp, path).map_err(|e| format!("{}: {e}", path.display()))
}

/// Makes a copy now. `kind`: `manual` (kept for good), `auto`, `pre-restore`, `pre-apply` (before a batch of Claude's answers; rotated).
pub fn write(conn: &Connection, cfg: &Config, kind: &str) -> Result<(PathBuf, Value), String> {
    write_to(conn, cfg, kind, &dir(cfg))
}

fn write_to(conn: &Connection, cfg: &Config, kind: &str, folder: &Path) -> Result<(PathBuf, Value), String> {
    let now = db::now();
    let doc = wrap(build(conn, cfg)?, kind, now);
    std::fs::create_dir_all(folder).map_err(|e| format!("{}: {e}", folder.display()))?;
    let mut path = folder.join(file_name(kind, now));
    let mut n = 1;
    while path.exists() {
        n += 1;
        path = folder.join(file_name(kind, now).replace(".json", &format!("-{n}.json")));
    }
    write_atomic(&path, &serde_json::to_string_pretty(&doc).map_err(|e| e.to_string())?)?;
    let meta = meta_of(&doc);
    let _ = write_atomic(&meta_path(&path), &meta.to_string());
    rotate(folder, kind);
    Ok((path, meta))
}

/// What the list shows about a copy (small; kept next to the copy so the list does not parse big files).
fn meta_of(doc: &Value) -> Value {
    json!({ "kind": doc["kind"], "created": doc["created"], "app": doc["app"], "schema": doc["schema"], "fingerprint": doc["fingerprint"], "summary": doc["summary"] })
}

fn rotate(folder: &Path, kind: &str) {
    let keep = match kind {
        "auto" => KEEP_AUTO,
        "pre-restore" => KEEP_PRE_RESTORE,
        "pre-apply" => KEEP_PRE_APPLY,
        _ => return,
    };
    let prefix = format!("camclean-{kind}-");
    let mut names: Vec<String> = std::fs::read_dir(folder).into_iter().flatten().flatten().filter_map(|e| e.file_name().into_string().ok()).filter(|n| n.starts_with(&prefix) && name_ok(n)).collect();
    names.sort(); // the time is in the name
    let extra = names.len().saturating_sub(keep);
    for n in names.into_iter().take(extra) {
        let p = folder.join(&n);
        let _ = std::fs::remove_file(meta_path(&p));
        let _ = std::fs::remove_file(p);
    }
}

/// Copies in the folder, newest first: `{name, size, kind, created, summary, fingerprint}`.
pub fn list(cfg: &Config) -> Vec<Value> {
    let folder = dir(cfg);
    let mut out = Vec::new();
    for e in std::fs::read_dir(&folder).into_iter().flatten().flatten() {
        let Ok(name) = e.file_name().into_string() else { continue };
        if !name_ok(&name) {
            continue;
        }
        let path = e.path();
        let size = e.metadata().map(|m| m.len()).unwrap_or(0);
        let meta = std::fs::read_to_string(meta_path(&path)).ok().and_then(|t| serde_json::from_str::<Value>(&t).ok()).filter(|m| m["created"].is_i64()).or_else(|| {
            // a copy without its small companion (made by hand, or lost): read it once and write the companion
            let doc: Value = serde_json::from_str(&std::fs::read_to_string(&path).ok()?).ok()?;
            if doc["format"] != FORMAT {
                return None;
            }
            let m = meta_of(&doc);
            let _ = write_atomic(&meta_path(&path), &m.to_string());
            Some(m)
        });
        match meta {
            Some(m) => out.push(json!({ "name": name, "size": size, "kind": m["kind"], "created": m["created"], "summary": m["summary"], "fingerprint": m["fingerprint"], "app": m["app"] })),
            None => out.push(json!({ "name": name, "size": size, "broken": true, "created": 0 })),
        }
    }
    out.sort_by_key(|v| std::cmp::Reverse((v["created"].as_i64().unwrap_or(0), v["name"].as_str().unwrap_or("").to_string())));
    out
}

/// Reads one copy of the folder by name.
pub fn read_named(cfg: &Config, name: &str) -> Result<Value, String> {
    if !name_ok(name) {
        return Err("недопустимое имя файла".into());
    }
    read_file(&dir(cfg).join(name))
}

pub fn read_file(path: &Path) -> Result<Value, String> {
    let text = std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
    parse(&text)
}

/// Text of a copy -> checked document.
pub fn parse(text: &str) -> Result<Value, String> {
    let doc: Value = serde_json::from_str(text).map_err(|e| format!("это не копия camclean (не разобрать JSON: {e})"))?;
    if doc["format"] != FORMAT {
        return Err("это не копия camclean (нет метки формата)".into());
    }
    let v = doc["version"].as_i64().unwrap_or(0);
    if v < 1 || v > VERSION {
        return Err(format!("копия формата {v} сделана другой версией программы (понимаю до {VERSION})"));
    }
    Ok(doc)
}

/// Makes an automatic copy when nothing was copied for a while and the hand-made data changed.
/// Returns the file name when one was written.
pub fn auto_tick(cfg: &Config) -> Option<String> {
    if !cfg.storage.auto_backup || !Path::new(&cfg.storage.db).exists() {
        return None;
    }
    let newest = list(cfg).into_iter().find(|v| v["broken"] != true);
    let now = db::now();
    if let Some(n) = &newest {
        if now - n["created"].as_i64().unwrap_or(0) < AUTO_EVERY_SECS {
            return None;
        }
    }
    let conn = db::open(Path::new(&cfg.storage.db)).ok()?;
    let body = build(&conn, cfg).ok()?;
    let s = &body["summary"];
    if s["epochs"].as_u64().unwrap_or(0) == 0 && s["verdicts"].as_u64().unwrap_or(0) == 0 && s["decisions"].as_u64().unwrap_or(0) == 0 {
        return None; // nothing typed in yet
    }
    if newest.is_some_and(|n| n["fingerprint"].as_str() == Some(fingerprint(&body).as_str())) {
        return None;
    }
    write(&conn, cfg, "auto").ok().and_then(|(p, _)| p.file_name().map(|n| n.to_string_lossy().into_owned()))
}

// ---------------------------------------------------------------- restore

#[derive(Serialize, Default, Debug)]
pub struct Report {
    /// A preview: nothing was changed.
    pub dry: bool,
    pub created: i64,
    pub cameras: usize,
    /// Cameras the database did not know: an empty record was made, the index fills it.
    pub new_cameras: Vec<String>,
    pub epochs_added: usize,
    pub epochs_changed: usize,
    pub epochs_same: usize,
    pub epochs_removed: usize,
    pub versions: usize,
    pub rejects: usize,
    pub verdicts_added: usize,
    pub verdicts_skipped: usize,
    pub decisions_added: usize,
    pub decisions_skipped: usize,
    pub settings: bool,
    /// Settings left as they are now, with the reason.
    pub kept: Vec<String>,
    pub warnings: Vec<String>,
    /// Copy of the state before the restore.
    pub safety_copy: Option<String>,
}

pub struct Outcome {
    pub report: Report,
    /// The settings to apply and save (never in a preview).
    pub config: Option<Config>,
}

/// Restores `backup` into the database. `dry`: runs everything, then rolls back (a preview with exact numbers).
/// Before a real restore the current state is written to a `pre-restore` copy.
pub fn restore(conn: &Connection, cfg: &Config, backup: &Value, dry: bool) -> Result<Outcome, String> {
    if backup["format"] != FORMAT {
        return Err("это не копия camclean".into());
    }
    let mut rep = Report { dry, created: backup["created"].as_i64().unwrap_or(0), ..Default::default() };
    if !dry {
        let (p, _) = write(conn, cfg, "pre-restore")?;
        rep.safety_copy = p.file_name().map(|n| n.to_string_lossy().into_owned());
    }
    conn.execute_batch("BEGIN IMMEDIATE").map_err(e2s)?;
    let res = apply_db(conn, backup, &mut rep);
    match res {
        Ok(()) if !dry => conn.execute_batch("COMMIT").map_err(e2s)?,
        other => {
            let _ = conn.execute_batch("ROLLBACK");
            other?;
        }
    }
    let mut config = None;
    if backup["config"].is_object() {
        rep.settings = true;
        let merged = merge_config(cfg, &backup["config"], &mut rep)?;
        if !dry {
            config = Some(merged);
        }
    }
    Ok(Outcome { report: rep, config })
}

/// The saved settings, except what must not change by itself: where the program keeps its files, and the
/// switches that move files on the share or send pictures out. Those are turned on by the user, on purpose.
fn merge_config(cur: &Config, saved: &Value, rep: &mut Report) -> Result<Config, String> {
    let mut new: Config = serde_json::from_value(saved.clone()).map_err(|e| format!("настройки в копии не разобрать: {e}"))?;
    if new.storage.db != cur.storage.db || new.storage.cache != cur.storage.cache || new.storage.profiles != cur.storage.profiles || new.storage.backups != cur.storage.backups {
        rep.kept.push("папки программы (база, кэш, профили, копии) — как сейчас".into());
    }
    new.storage = cur.storage.clone();
    let mut keep = |label: &str, saved: &str, now: &str| {
        if saved != now {
            rep.kept.push(format!("{label}: в копии «{saved}», остаётся «{now}»"));
        }
    };
    keep("режим переноса в карантин", &new.cleanup.mode, &cur.cleanup.mode);
    keep("режим конвертера", &new.convert.mode, &cur.convert.mode);
    keep("облачный ИИ", &new.ai.cloud, &cur.ai.cloud);
    keep("автоудаление карантина", &new.cleanup.auto_purge.to_string(), &cur.cleanup.auto_purge.to_string());
    new.cleanup.mode = cur.cleanup.mode.clone();
    new.convert.mode = cur.convert.mode.clone();
    new.ai.cloud = cur.ai.cloud.clone();
    new.cleanup.auto_purge = cur.cleanup.auto_purge;
    Ok(new)
}

fn camera_id(conn: &Connection, name: &str) -> Result<Option<i64>, String> {
    conn.query_row("SELECT id FROM cameras WHERE name=?1", [name], |r| r.get(0)).optional().map_err(e2s)
}

/// The epoch of a camera that contains `day`.
fn epoch_at(conn: &Connection, camera: i64, day: i64) -> Result<Option<i64>, String> {
    conn.query_row("SELECT id FROM epochs WHERE camera_id=?1 AND start_day<=?2 ORDER BY start_day DESC LIMIT 1", params![camera, day], |r| r.get(0)).optional().map_err(e2s)
}

fn apply_db(conn: &Connection, b: &Value, rep: &mut Report) -> Result<(), String> {
    let now = db::now();
    for cam in b["cameras"].as_array().map(Vec::as_slice).unwrap_or_default() {
        let name = cam["name"].as_str().filter(|s| !s.is_empty()).ok_or("в копии есть камера без имени")?;
        let cid = match camera_id(conn, name)? {
            Some(id) => id,
            None => {
                conn.execute("INSERT INTO cameras(name) VALUES(?1)", [name]).map_err(e2s)?;
                rep.new_cameras.push(name.to_string());
                conn.last_insert_rowid()
            }
        };
        rep.cameras += 1;
        let saved = cam["epochs"].as_array().cloned().unwrap_or_default();
        // A camera without epochs in the copy leaves the epochs of the database alone.
        if !saved.is_empty() {
            let existing: HashMap<i64, i64> = conn
                .prepare("SELECT start_day,id FROM epochs WHERE camera_id=?1")
                .and_then(|mut st| st.query_map([cid], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<Result<_, _>>())
                .map_err(e2s)?;
            let mut keep_days: HashSet<i64> = HashSet::new();
            for e in &saved {
                let start = e["start_day"].as_i64().ok_or_else(|| format!("камера «{name}»: у эпохи нет start_day"))?;
                keep_days.insert(start);
                let role = e["role"].as_str().unwrap_or("");
                let role = if profiles::role_ok(role) {
                    role
                } else {
                    rep.warnings.push(format!("«{name}», эпоха с {}: неизвестная роль «{role}» убрана", timeparse::day_iso(start)));
                    ""
                };
                let zones = if e["zones"].is_null() {
                    "[]".to_string()
                } else {
                    match profiles::parse_zones(&e["zones"]) {
                        Ok(z) => profiles::zones_json(&z),
                        Err(err) => {
                            rep.warnings.push(format!("«{name}», эпоха с {}: зоны не разобрать ({err}), оставлены пустыми", timeparse::day_iso(start)));
                            "[]".into()
                        }
                    }
                };
                let method = Method::parse(&e["method"].to_string()).text();
                let convert = if e["convert"].is_object() { e["convert"].to_string() } else { "{}".to_string() };
                let origin = match e["origin"].as_str() {
                    Some(o @ ("first" | "auto" | "manual")) => o,
                    _ => "manual",
                };
                let (ename, note) = (e["name"].as_str().unwrap_or("").chars().take(80).collect::<String>(), e["note"].as_str().unwrap_or("").chars().take(500).collect::<String>());
                let (no_cloud, cloud_ok, confirmed) = (e["no_cloud"].as_bool().unwrap_or(false) as i64, e["cloud_ok"].as_bool().unwrap_or(false) as i64, e["confirmed"].as_bool().unwrap_or(false) as i64);
                let method_ver = e["method_ver"].as_i64().unwrap_or(0);
                let score = e["score"].as_f64();
                let (created, updated) = (e["created"].as_i64().unwrap_or(now), e["updated"].as_i64().unwrap_or(now));
                let epoch_id = match existing.get(&start) {
                    Some(&id) => {
                        type Cur = (String, String, String, String, i64, i64, i64, String, String, i64, String);
                        let cur: Cur = conn
                            .query_row("SELECT name,role,note,zones,no_cloud,cloud_ok,confirmed,origin,method,method_ver,convert FROM epochs WHERE id=?1", [id], |r| {
                                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?, r.get(7)?, r.get(8)?, r.get(9)?, r.get(10)?))
                            })
                            .map_err(e2s)?;
                        let want: Cur = (ename.clone(), role.into(), note.clone(), zones.clone(), no_cloud, cloud_ok, confirmed, origin.into(), method.clone(), method_ver, convert.clone());
                        if cur == want {
                            rep.epochs_same += 1;
                        } else {
                            conn.execute(
                                "UPDATE epochs SET name=?2,role=?3,note=?4,zones=?5,no_cloud=?6,cloud_ok=?7,confirmed=?8,origin=?9,score=?10,method=?11,method_ver=?12,convert=?13,updated=?14,created=?15 WHERE id=?1",
                                params![id, ename, role, note, zones, no_cloud, cloud_ok, confirmed, origin, score, method, method_ver, convert, updated, created],
                            )
                            .map_err(e2s)?;
                            rep.epochs_changed += 1;
                        }
                        id
                    }
                    None => {
                        conn.execute(
                            "INSERT INTO epochs(camera_id,start_day,name,role,note,zones,no_cloud,cloud_ok,confirmed,origin,score,method,method_ver,convert,created,updated) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16)",
                            params![cid, start, ename, role, note, zones, no_cloud, cloud_ok, confirmed, origin, score, method, method_ver, convert, created, updated],
                        )
                        .map_err(e2s)?;
                        rep.epochs_added += 1;
                        conn.last_insert_rowid()
                    }
                };
                // the history of the method is replaced as a whole
                conn.execute("DELETE FROM method_versions WHERE epoch_id=?1", [epoch_id]).map_err(e2s)?;
                for v in e["method_versions"].as_array().map(Vec::as_slice).unwrap_or_default() {
                    let Some(ver) = v["ver"].as_i64() else { continue };
                    let text = |k: &str, empty: &str| if v[k].is_null() { empty.to_string() } else { v[k].to_string() };
                    conn.execute(
                        "INSERT INTO method_versions(epoch_id,ver,params,zones,diff,note,origin,forecast,at) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9)",
                        params![epoch_id, ver, Method::parse(&text("params", "{}")).text(), text("zones", "[]"), text("diff", "[]"), v["note"].as_str().unwrap_or(""), v["origin"].as_str().unwrap_or("manual"), text("forecast", "{}"), v["at"].as_i64().unwrap_or(now)],
                    )
                    .map_err(e2s)?;
                    rep.versions += 1;
                }
            }
            // boundaries that are not in the copy go (inserts came first: new epochs never reuse their ids)
            for id in existing.iter().filter(|(d, _)| !keep_days.contains(d)).map(|(_, id)| id) {
                conn.execute("DELETE FROM method_versions WHERE epoch_id=?1", [id]).map_err(e2s)?;
                conn.execute("DELETE FROM epochs WHERE id=?1", [id]).map_err(e2s)?;
                rep.epochs_removed += 1;
            }
        }
        if let Some(days) = cam["epoch_rejects"].as_array() {
            conn.execute("DELETE FROM epoch_rejects WHERE camera_id=?1", [cid]).map_err(e2s)?;
            for d in days.iter().filter_map(Value::as_i64) {
                conn.execute("INSERT OR IGNORE INTO epoch_rejects(camera_id,day) VALUES(?1,?2)", params![cid, d]).map_err(e2s)?;
                rep.rejects += 1;
            }
        }
        if let Some(kv) = cam["kv"].as_object() {
            for (k, v) in kv.iter().filter(|(k, _)| CAMERA_KV.contains(&k.as_str())) {
                if let Some(v) = v.as_str() {
                    db::kv_set(conn, &format!("{k}:{cid}"), v).map_err(e2s)?;
                }
            }
        }
    }
    if let Some(v) = b["kv"]["guide_done"].as_str() {
        db::kv_set(conn, "guide_done", v).map_err(e2s)?;
    }
    restore_verdicts(conn, b, rep)?;
    restore_decisions(conn, b, rep)?;
    Ok(())
}

/// The user's own verdicts about clips. A verdict the database already has, or has a newer one for the
/// same clip, is not added again (the latest word of the user wins, as everywhere else).
fn restore_verdicts(conn: &Connection, b: &Value, rep: &mut Report) -> Result<(), String> {
    let mut touched: Vec<(i64, String)> = Vec::new();
    for v in b["user_verdicts"].as_array().map(Vec::as_slice).unwrap_or_default() {
        let (Some(cam), Some(path), Some(ts), Some(cls)) = (v["camera"].as_str(), v["path"].as_str(), v["ts"].as_i64(), v["cls"].as_str()) else {
            rep.verdicts_skipped += 1;
            continue;
        };
        let at = v["at"].as_i64().unwrap_or(0);
        let known = crate::ai::CLASSES.iter().any(|c| c.0 == cls && c.0 != "unclear");
        let (Some(cid), true) = (camera_id(conn, cam)?, known) else {
            rep.verdicts_skipped += 1;
            continue;
        };
        let newer: i64 = conn.query_row("SELECT count(*) FROM ai_verdicts WHERE camera_id=?1 AND path=?2 AND provider='user' AND at>=?3", params![cid, path, at], |r| r.get(0)).map_err(e2s)?;
        if newer > 0 {
            rep.verdicts_skipped += 1;
            continue;
        }
        let epoch = epoch_at(conn, cid, ts.div_euclid(86400))?.unwrap_or(0);
        conn.execute(
            "INSERT INTO ai_verdicts(camera_id,path,ts,epoch_id,request_id,cell,provider,model,pver,dhash,cls,species,conf,text,resolved,cost_eur,req_hash,at)
             VALUES(?1,?2,?3,?4,NULL,NULL,'user','',?5,?6,?7,?8,1,'',1,0,'',?9)",
            params![cid, path, ts, epoch, v["pver"].as_str().unwrap_or(crate::ai::PVER), v["dhash"].as_str().unwrap_or(""), cls, v["species"].as_str().unwrap_or(""), at],
        )
        .map_err(e2s)?;
        rep.verdicts_added += 1;
        touched.push((cid, path.to_string()));
    }
    for (cid, path) in &touched {
        // a clip the detector has already looked at takes the user's word now
        crate::ai::apply_effective(conn, *cid, path).map_err(e2s)?;
    }
    if !touched.is_empty() {
        crate::ai::refresh_block_counts(conn).map_err(e2s)?;
    }
    Ok(())
}

/// The user's decisions about blocks and clips (what the learning stage reads). Block ids differ in
/// another database: the block is found by its time span, otherwise the link stays empty (0).
fn restore_decisions(conn: &Connection, b: &Value, rep: &mut Report) -> Result<(), String> {
    for d in b["decisions"].as_array().map(Vec::as_slice).unwrap_or_default() {
        let (Some(cam), Some(action)) = (d["camera"].as_str(), d["action"].as_str()) else {
            rep.decisions_skipped += 1;
            continue;
        };
        let Some(cid) = camera_id(conn, cam)? else {
            rep.decisions_skipped += 1;
            continue;
        };
        let f = &d["features"];
        // the epoch: by its start day, else by the time of the block / clip
        let epoch = match d["epoch_start"].as_i64() {
            Some(s) => conn.query_row("SELECT id FROM epochs WHERE camera_id=?1 AND start_day=?2", params![cid, s], |r| r.get::<_, i64>(0)).optional().map_err(e2s)?,
            None => None,
        };
        let epoch = match epoch {
            Some(e) => Some(e),
            None => match f["t0"].as_i64().or(f["ts"].as_i64()) {
                Some(t) => epoch_at(conn, cid, t.div_euclid(86400))?,
                None => None,
            },
        };
        let Some(epoch) = epoch else {
            rep.decisions_skipped += 1;
            continue;
        };
        let (at, reason) = (d["at"].as_i64().unwrap_or(0), d["reason"].as_str().unwrap_or(""));
        let dup = {
            let mut st = conn.prepare("SELECT features FROM decisions WHERE camera_id=?1 AND action=?2 AND at=?3 AND reason=?4").map_err(e2s)?;
            let feats: Vec<String> = st.query_map(params![cid, action, at, reason], |r| r.get(0)).map_err(e2s)?.collect::<Result<_, _>>().map_err(e2s)?;
            feats.iter().any(|s| serde_json::from_str::<Value>(s).map(|v| v == *f).unwrap_or(false))
        };
        if dup {
            rep.decisions_skipped += 1;
            continue;
        }
        let block: i64 = match (f["t0"].as_i64(), f["t1"].as_i64()) {
            (Some(t0), Some(t1)) => conn.query_row("SELECT id FROM blocks WHERE camera_id=?1 AND t0=?2 AND t1=?3 ORDER BY id DESC LIMIT 1", params![cid, t0, t1], |r| r.get(0)).optional().map_err(e2s)?.unwrap_or(0),
            _ => 0,
        };
        conn.execute(
            "INSERT INTO decisions(block_id,camera_id,epoch_id,action,reason,marked,clips,bytes,features,at,mver,dry) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12)",
            params![block, cid, epoch, action, reason, d["marked"].as_i64().unwrap_or(0), d["clips"].as_i64().unwrap_or(0), d["bytes"].as_i64().unwrap_or(0), f.to_string(), at, d["mver"].as_i64().unwrap_or(0), d["dry"].as_bool().unwrap_or(false) as i64],
        )
        .map_err(e2s)?;
        rep.decisions_added += 1;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static N: AtomicUsize = AtomicUsize::new(0);

    /// A scratch folder with a fresh database (full schema) and a config that points at it.
    struct Scratch {
        root: PathBuf,
        cfg: Config,
    }
    impl Scratch {
        fn new() -> Scratch {
            let root = std::env::temp_dir().join(format!("camclean-backup-test-{}-{}", std::process::id(), N.fetch_add(1, Ordering::SeqCst)));
            let _ = std::fs::remove_dir_all(&root);
            std::fs::create_dir_all(&root).unwrap();
            let mut cfg = Config::default();
            cfg.storage.db = root.join("db.sqlite").to_string_lossy().into_owned();
            cfg.storage.backups = root.join("backup").to_string_lossy().into_owned();
            Scratch { root, cfg }
        }
        fn conn(&self) -> Connection {
            db::open(Path::new(&self.cfg.storage.db)).unwrap()
        }
    }
    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    /// A camera with three epochs: a named garden one with zones and a method history, a noted one, a plain one.
    fn fill(conn: &Connection) {
        conn.execute("INSERT INTO cameras(id,name) VALUES(1,'camA'),(2,'camB')", []).unwrap();
        conn.execute_batch(
            "INSERT INTO epochs(id,camera_id,start_day,name,role,note,zones,no_cloud,cloud_ok,confirmed,origin,created,updated,convert) VALUES
               (10,1,100,'garden 1','garden','a note','[{\"kind\":\"noise\",\"points\":[[0.1,0.1],[0.9,0.1],[0.5,0.9]]}]',1,0,1,'first',1,1,'{\"crf\":24}'),
               (11,1,150,'','',' ','[]',0,0,0,'auto',2,2,'{}'),
               (12,1,200,'coop','coop','','[]',0,1,1,'manual',3,3,'{}'),
               (20,2,100,'','','','[]',0,0,1,'first',1,1,'{}');
             INSERT INTO epoch_rejects(camera_id,day) VALUES (1,170),(1,180);
             INSERT INTO method_versions(epoch_id,ver,params,zones,diff,note,origin,forecast,at) VALUES
               (10,0,'{}','[]','[]','base','base','{}',5),
               (10,1,'{\"calm_day\":0.02}','[]','[{\"key\":\"calm_day\",\"label\":\"x\",\"from\":\"1\",\"to\":\"2\"}]','manual edit','manual','{}',6);
             UPDATE epochs SET method='{\"calm_day\":0.02}', method_ver=1 WHERE id=10;",
        )
        .unwrap();
        db::kv_set(conn, "epochs_sens:1", "4").unwrap();
        db::kv_set(conn, "guide_done", "1").unwrap();
        conn.execute(
            "INSERT INTO ai_verdicts(camera_id,path,ts,epoch_id,provider,model,pver,dhash,cls,species,conf,text,resolved,cost_eur,req_hash,at) VALUES (1,'a/1.mp4',9000000,10,'user','','q2','h1','person','',1,'',1,0,'',50)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO decisions(block_id,camera_id,epoch_id,action,reason,marked,clips,bytes,features,at,mver,dry) VALUES (3,1,10,'reject','not junk',0,5,500,'{\"kind\":\"calm\",\"t0\":9000000,\"t1\":9100000}',60,1,1)",
            [],
        )
        .unwrap();
    }

    fn snapshot(conn: &Connection) -> Value {
        // the part of a backup that carries no time of making
        build(conn, &Config::default()).map(|mut v| {
            v.as_object_mut().unwrap().remove("config");
            v
        })
        .unwrap()
    }

    #[test]
    fn a_backup_restores_into_a_fresh_database_after_a_new_index() {
        let s = Scratch::new();
        let conn = s.conn();
        fill(&conn);
        let (path, meta) = write(&conn, &s.cfg, "manual").unwrap();
        assert_eq!(meta["summary"]["epochs"], 4);
        assert_eq!(meta["summary"]["zones"], 1);
        assert_eq!(meta["summary"]["versions"], 2);
        let before = snapshot(&conn);
        drop(conn);

        // a new database: the index has found the cameras again, and the first epoch of one of them exists
        let s2 = Scratch::new();
        let c2 = s2.conn();
        c2.execute("INSERT INTO cameras(id,name) VALUES(7,'camB'),(8,'camA')", []).unwrap();
        c2.execute("INSERT INTO epochs(camera_id,start_day,confirmed,origin,created,updated) VALUES(8,100,1,'first',9,9)", []).unwrap();
        let doc = read_file(&path).unwrap();
        let out = restore(&c2, &s2.cfg, &doc, false).unwrap();
        let r = &out.report;
        assert_eq!((r.epochs_added, r.epochs_changed, r.epochs_removed), (3, 1, 0), "{r:?}");
        assert!(r.new_cameras.is_empty());
        assert_eq!(r.verdicts_added, 1);
        assert_eq!(r.decisions_added, 1);
        assert_eq!(snapshot(&c2), before, "everything typed in is back, found by camera name");
        // a second restore changes nothing
        let again = restore(&c2, &s2.cfg, &doc, false).unwrap().report;
        assert_eq!((again.epochs_added, again.epochs_changed, again.epochs_removed, again.verdicts_added, again.decisions_added), (0, 0, 0, 0, 0), "{again:?}");
        assert_eq!(snapshot(&c2), before);
        assert!(again.safety_copy.is_some());
    }

    #[test]
    fn a_preview_changes_nothing_and_a_restore_returns_the_saved_state() {
        let s = Scratch::new();
        let conn = s.conn();
        fill(&conn);
        let (path, _) = write(&conn, &s.cfg, "manual").unwrap();
        let before = snapshot(&conn);
        // later the user edits: renames, draws more, adds a boundary, removes another
        conn.execute("UPDATE epochs SET name='oops', zones='[]', role='room' WHERE id=10", []).unwrap();
        conn.execute("INSERT INTO epochs(camera_id,start_day,origin,created,updated) VALUES (1,120,'manual',9,9)", []).unwrap();
        conn.execute("DELETE FROM epochs WHERE id=12", []).unwrap();
        conn.execute("DELETE FROM method_versions WHERE epoch_id=10 AND ver=1", []).unwrap();
        let edited = snapshot(&conn);
        assert_ne!(edited, before);

        let doc = read_file(&path).unwrap();
        let preview = restore(&conn, &s.cfg, &doc, true).unwrap();
        assert!(preview.config.is_none() && preview.report.dry && preview.report.safety_copy.is_none());
        assert_eq!((preview.report.epochs_added, preview.report.epochs_changed, preview.report.epochs_removed), (1, 1, 1), "{:?}", preview.report);
        assert_eq!(snapshot(&conn), edited, "a preview rolls back");

        let done = restore(&conn, &s.cfg, &doc, false).unwrap();
        assert_eq!(snapshot(&conn), before);
        // the state before the restore was kept as a copy, and the restore can be undone with it
        let safety = done.report.safety_copy.unwrap();
        let back = read_named(&s.cfg, &safety).unwrap();
        restore(&conn, &s.cfg, &back, false).unwrap();
        assert_eq!(snapshot(&conn), edited);
    }

    #[test]
    fn settings_come_back_but_the_live_switches_and_folders_stay() {
        let s = Scratch::new();
        let mut saved = s.cfg.clone();
        saved.archive.root = r"\\nas\Camera".into();
        saved.resources.workers = 3;
        saved.cleanup.mode = "live".into();
        saved.cleanup.auto_purge = true;
        saved.convert.mode = "live".into();
        saved.ai.cloud = "on".into();
        saved.storage.db = "elsewhere/db.sqlite".into();
        let conn = s.conn();
        let doc = wrap(build(&conn, &saved).unwrap(), "manual", 1);
        let out = restore(&conn, &s.cfg, &doc, false).unwrap();
        let c = out.config.unwrap();
        assert_eq!(c.archive.root, r"\\nas\Camera");
        assert_eq!(c.resources.workers, 3);
        assert_eq!(c.cleanup.mode, "dry");
        assert!(!c.cleanup.auto_purge);
        assert_eq!(c.convert.mode, "dry");
        assert_eq!(c.ai.cloud, "dry");
        assert_eq!(c.storage.db, s.cfg.storage.db);
        assert!(out.report.kept.len() >= 4, "{:?}", out.report.kept);
    }

    #[test]
    fn a_new_camera_gets_an_empty_record_and_garbage_is_refused() {
        let s = Scratch::new();
        let conn = s.conn();
        fill(&conn);
        let doc = wrap(build(&conn, &s.cfg).unwrap(), "manual", 1);
        let s2 = Scratch::new();
        let c2 = s2.conn();
        let out = restore(&c2, &s2.cfg, &doc, false).unwrap();
        assert_eq!(out.report.new_cameras, vec!["camA".to_string(), "camB".to_string()]);
        assert_eq!(out.report.epochs_added, 4);
        // the index later finds the same name and fills the same record
        c2.execute("INSERT OR IGNORE INTO cameras(name) VALUES('camA')", []).unwrap();
        assert_eq!(c2.query_row("SELECT count(*) FROM cameras", [], |r| r.get::<_, i64>(0)).unwrap(), 2);

        assert!(parse("not json").is_err());
        assert!(parse("{\"format\":\"other\"}").is_err());
        assert!(parse("{\"format\":\"camclean-backup\",\"version\":99}").is_err());
        assert!(restore(&c2, &s2.cfg, &json!({ "x": 1 }), false).is_err());
    }

    #[test]
    fn a_bad_role_or_zone_in_a_hand_edited_copy_is_cleaned_not_trusted() {
        let s = Scratch::new();
        let conn = s.conn();
        conn.execute("INSERT INTO cameras(name) VALUES('camA')", []).unwrap();
        let doc = json!({ "format": FORMAT, "version": 1, "cameras": [{ "name": "camA", "epochs": [
            { "start_day": 100, "role": "wizard", "zones": [{ "kind": "weird", "points": [[0,0],[1,0],[1,1]] }], "method": { "calm_day": 99999, "junk": 1 }, "origin": "???" }
        ] }] });
        let out = restore(&conn, &s.cfg, &doc, false).unwrap();
        assert_eq!(out.report.warnings.len(), 2, "{:?}", out.report.warnings);
        let (role, zones, method, origin): (String, String, String, String) = conn.query_row("SELECT role,zones,method,origin FROM epochs", [], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))).unwrap();
        assert_eq!((role.as_str(), zones.as_str(), method.as_str(), origin.as_str()), ("", "[]", "{}", "manual"));
    }

    #[test]
    fn names_are_checked_the_list_is_newest_first_and_auto_copies_rotate() {
        assert!(name_ok("camclean-manual-20261219-141502.json"));
        assert!(!name_ok("../camclean-x.json") && !name_ok("camclean-x.meta.json") && !name_ok("other.json") && !name_ok("camclean-a/b.json") && !name_ok("camclean-a\\b.json"));
        assert_eq!(file_name("auto", 1_797_689_702), "camclean-auto-20261219-141502.json");

        let s = Scratch::new();
        let conn = s.conn();
        fill(&conn);
        let folder = dir(&s.cfg);
        for i in 0..KEEP_AUTO + 3 {
            let name = format!("camclean-auto-2026010{}-0000{:02}.json", 1 + i / 100, i);
            let doc = wrap(build(&conn, &s.cfg).unwrap(), "auto", 1000 + i as i64);
            std::fs::create_dir_all(&folder).unwrap();
            write_atomic(&folder.join(&name), &doc.to_string()).unwrap();
        }
        let (manual, _) = write(&conn, &s.cfg, "manual").unwrap();
        write(&conn, &s.cfg, "auto").unwrap();
        let items = list(&s.cfg);
        let autos = items.iter().filter(|v| v["kind"] == "auto").count();
        assert_eq!(autos, KEEP_AUTO, "old automatic copies are removed");
        assert!(manual.exists(), "a manual copy is never removed");
        let times: Vec<i64> = items.iter().map(|v| v["created"].as_i64().unwrap()).collect();
        assert!(times.windows(2).all(|w| w[0] >= w[1]), "newest first: {times:?}");
    }

    #[test]
    fn the_automatic_copy_waits_for_a_change_and_for_the_interval() {
        let mut s = Scratch::new();
        s.cfg.storage.auto_backup = true;
        let conn = s.conn();
        assert!(auto_tick(&s.cfg).is_none(), "nothing typed in yet: no copy");
        fill(&conn);
        let first = auto_tick(&s.cfg);
        assert!(first.is_some());
        assert!(auto_tick(&s.cfg).is_none(), "just made: not again");
        // pretend the last copy is old: unchanged data still makes no new copy
        let folder = dir(&s.cfg);
        let name = first.unwrap();
        let mut meta: Value = serde_json::from_str(&std::fs::read_to_string(meta_path(&folder.join(&name))).unwrap()).unwrap();
        meta["created"] = json!(db::now() - AUTO_EVERY_SECS - 10);
        std::fs::write(meta_path(&folder.join(&name)), meta.to_string()).unwrap();
        assert!(auto_tick(&s.cfg).is_none(), "unchanged: no copy");
        conn.execute("UPDATE epochs SET name='changed' WHERE id=11", []).unwrap();
        assert!(auto_tick(&s.cfg).is_some(), "changed and old enough: a copy");
        s.cfg.storage.auto_backup = false;
        conn.execute("UPDATE epochs SET name='changed again' WHERE id=11", []).unwrap();
        assert!(auto_tick(&s.cfg).is_none(), "switched off");
    }
}
