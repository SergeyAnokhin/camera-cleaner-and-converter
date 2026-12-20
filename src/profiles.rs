//! Epochs of a camera: suggested and confirmed boundaries, names, roles, zones, and the
//! export to `profiles/<camera>.toml`. Everything here works on the database only.

use crate::config::Config;
use crate::{db, scene, timeparse};
use rusqlite::{params, Connection, OptionalExtension};
use serde::Serialize;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

/// (id, emoji, label, one-line meaning). Methods per role: docs/methods.md.
pub const ROLES: &[(&str, &str, &str, &str)] = &[
    ("nursery", "🧸", "Детская", "мягкая чистка: мусор — только длинная статика; облачный ИИ выключен всегда"),
    ("garden", "🌳", "Сад / двор", "шумовая маска и зоны; мусор — нет движущегося человека или зверя"),
    ("coop", "🐔", "Курятник", "куры — фон; остаётся 1 лучший клип в день, люди и хищники"),
    ("trap", "🐀", "Ловушки / зверь", "любое пятно на земле ночью важно; мягко к зверям"),
    ("room", "🛋️", "Дом / комнаты", "как детская, но статика от 10 мин"),
    ("blocked", "📦", "Полка / закрыто", "камера смотрит в стену или коробку: статика — мусор сразу"),
    ("test", "🔧", "Тест", "камера у компьютера, в руках: вся эпоха одним блоком"),
    ("street", "🚗", "Улица", "машины и прохожие не важны; важны люди у ворот"),
    ("other", "❔", "Прочее", "своя методика; пока как «сад»"),
];

/// A boundary within this many days of another one is the same boundary.
const NEAR: i64 = 3;

pub fn role_ok(role: &str) -> bool {
    role.is_empty() || ROLES.iter().any(|r| r.0 == role)
}

/// Cloud AI is never used on the nursery; other epochs can be banned by the user; rooms and the
/// street need the user's consent (`cloud_ok`). Same rule as at the moment of sending (`ai::cloud_refusal`).
pub fn cloud_allowed(role: &str, no_cloud: bool, cloud_ok: bool) -> bool {
    crate::ai::cloud_refusal(role, no_cloud, cloud_ok, &[]).is_none()
}

pub struct EpochRow {
    pub id: i64,
    pub start_day: i64,
    pub name: String,
    pub role: String,
    pub note: String,
    pub zones: String,
    pub no_cloud: bool,
    pub cloud_ok: bool,
    pub confirmed: bool,
    pub origin: String,
    pub score: Option<f64>,
    /// Overrides of the method (JSON, stage M5) and its version.
    pub method: String,
    pub method_ver: i64,
    /// Quality of the H.265 re-encode (JSON, stage M6); `{}` = defaults, switched off.
    pub convert: String,
}

impl EpochRow {
    /// The user has put something into this epoch; it must survive a re-suggestion.
    fn touched(&self) -> bool {
        !self.name.is_empty() || !self.role.is_empty() || !self.note.is_empty() || self.zones != "[]" || self.no_cloud || self.cloud_ok || self.method_ver > 0 || self.convert != "{}"
    }
}

pub fn load_epochs(conn: &Connection, camera_id: i64) -> rusqlite::Result<Vec<EpochRow>> {
    let mut st = conn.prepare("SELECT id,start_day,name,role,note,zones,no_cloud,confirmed,origin,score,cloud_ok,method,method_ver,convert FROM epochs WHERE camera_id=?1 ORDER BY start_day")?;
    let rows = st.query_map([camera_id], |r| {
        Ok(EpochRow {
            id: r.get(0)?,
            start_day: r.get(1)?,
            name: r.get(2)?,
            role: r.get(3)?,
            note: r.get(4)?,
            zones: r.get(5)?,
            no_cloud: r.get::<_, i64>(6)? != 0,
            cloud_ok: r.get::<_, i64>(10)? != 0,
            confirmed: r.get::<_, i64>(7)? != 0,
            origin: r.get(8)?,
            score: r.get(9)?,
            method: r.get(11)?,
            method_ver: r.get(12)?,
            convert: r.get(13)?,
        })
    })?;
    rows.collect()
}

pub struct DayInfo {
    pub day: i64,
    pub clip_ts: i64,
    pub bright: f32,
    pub sat: f32,
    pub v: Vec<f32>,
}

/// Days with a taken frame, oldest first, with ready-to-compare vectors.
pub fn load_days(conn: &Connection, camera_id: i64) -> rusqlite::Result<Vec<DayInfo>> {
    let mut st = conn.prepare("SELECT day,clip_ts,bright,sat,edges FROM epoch_days WHERE camera_id=?1 AND state=1 ORDER BY day")?;
    let rows = st.query_map([camera_id], |r| {
        let edges: Vec<u8> = r.get(4)?;
        Ok(DayInfo { day: r.get(0)?, clip_ts: r.get::<_, Option<i64>>(1)?.unwrap_or(0), bright: r.get::<_, Option<f64>>(2)?.unwrap_or(0.0) as f32, sat: r.get::<_, Option<f64>>(3)?.unwrap_or(0.0) as f32, v: scene::prepare(&edges) })
    })?;
    rows.collect()
}

impl DayInfo {
    /// Infrared (grey) or nearly black picture: its edges say little about the place.
    pub fn weak(&self) -> bool {
        self.sat < IR_SAT || self.bright < DARK_BRIGHT
    }
}

/// Below this colour spread the picture is infrared.
pub const IR_SAT: f32 = 6.0;
pub const DARK_BRIGHT: f32 = 25.0;

/// Days used for comparing scenes. Infrared and black pictures are left out when enough
/// ordinary ones exist (at least 20 and 30 %); a camera that only films in infrared keeps all.
/// Returns the vectors and how many days were left out.
pub fn comparable(days: Vec<DayInfo>) -> (Vec<scene::DayVec>, usize) {
    let good = days.iter().filter(|d| !d.weak()).count();
    let use_good = good >= 20 && good * 10 >= days.len() * 3;
    let total = days.len();
    let kept: Vec<scene::DayVec> = days.into_iter().filter(|d| !use_good || !d.weak()).map(|d| scene::DayVec { day: d.day, v: d.v }).collect();
    let dropped = total - kept.len();
    (kept, dropped)
}

/// (first day, last day) with recorded clips.
pub fn span(conn: &Connection, camera_id: i64) -> rusqlite::Result<Option<(i64, i64)>> {
    conn.query_row("SELECT min(day), max(day) FROM rollup WHERE camera_id=?1", [camera_id], |r| Ok((r.get::<_, Option<i64>>(0)?, r.get::<_, Option<i64>>(1)?)))
        .map(|(a, b)| a.zip(b))
}

pub fn sens_get(conn: &Connection, camera_id: i64) -> u8 {
    db::kv_get(conn, &format!("epochs_sens:{camera_id}")).and_then(|s| s.parse().ok()).map(|v: u8| v.min(5)).unwrap_or(3)
}

fn ensure_first(conn: &Connection, camera_id: i64) -> rusqlite::Result<()> {
    let Some((first, _)) = span(conn, camera_id)? else { return Ok(()) };
    let has: i64 = conn.query_row("SELECT count(*) FROM epochs WHERE camera_id=?1 AND origin='first'", [camera_id], |r| r.get(0))?;
    if has == 0 {
        let now = db::now();
        // A leftover epoch on exactly that day (e.g. a manual split) becomes the first one.
        let n = conn.execute("UPDATE epochs SET origin='first', confirmed=1 WHERE camera_id=?1 AND start_day=(SELECT min(start_day) FROM epochs WHERE camera_id=?1) AND start_day<=?2", params![camera_id, first])?;
        if n == 0 {
            conn.execute("INSERT OR IGNORE INTO epochs(camera_id,start_day,confirmed,origin,created,updated) VALUES(?1,?2,1,'first',?3,?3)", params![camera_id, first, now])?;
        }
    }
    Ok(())
}

/// Replaces the suggested (untouched, unconfirmed) boundaries with fresh candidates.
/// Confirmed, manual, named or drawn-on epochs stay. Returns (added, removed).
pub fn regenerate(conn: &Connection, camera_id: i64, level: u8) -> rusqlite::Result<(usize, usize)> {
    let level = level.min(5);
    db::kv_set(conn, &format!("epochs_sens:{camera_id}"), &level.to_string())?;
    ensure_first(conn, camera_id)?;
    let (days, _) = comparable(load_days(conn, camera_id)?);
    let gaps = scene::gaps(&days);
    let cands = scene::candidates(&gaps, level);

    let mut removed = 0;
    for e in load_epochs(conn, camera_id)? {
        if e.origin == "auto" && !e.confirmed && !e.touched() {
            conn.execute("DELETE FROM epochs WHERE id=?1", [e.id])?;
            removed += 1;
        }
    }
    let kept: Vec<i64> = load_epochs(conn, camera_id)?.iter().map(|e| e.start_day).collect();
    let rejected: Vec<i64> = conn.prepare("SELECT day FROM epoch_rejects WHERE camera_id=?1")?.query_map([camera_id], |r| r.get(0))?.collect::<Result<_, _>>()?;
    let now = db::now();
    let mut added = 0;
    for i in cands {
        let g = &gaps[i];
        if kept.iter().chain(rejected.iter()).any(|&d| (d - g.day).abs() <= NEAR) {
            continue;
        }
        added += conn.execute("INSERT OR IGNORE INTO epochs(camera_id,start_day,confirmed,origin,score,created,updated) VALUES(?1,?2,0,'auto',?3,?4,?4)", params![camera_id, g.day, g.across as f64, now])?;
    }
    Ok((added, removed))
}

/// Keeps at most `keep` epochs of the camera: the first one, confirmed, manual and touched
/// ones always stay; of the untouched suggestions only the strongest boundaries (lowest
/// similarity across) are kept, the weaker ones are merged into the previous epoch and
/// remembered as rejected. Returns how many boundaries were removed.
pub fn trim_to(conn: &Connection, camera_id: i64, keep: usize) -> rusqlite::Result<usize> {
    let rows = load_epochs(conn, camera_id)?;
    let protected = rows.iter().filter(|e| e.origin == "first" || e.origin == "manual" || e.confirmed || e.touched()).count();
    let mut weak: Vec<&EpochRow> = rows.iter().filter(|e| !(e.origin == "first" || e.origin == "manual" || e.confirmed || e.touched())).collect();
    // Strongest first: the lowest similarity; a boundary without a score is the weakest.
    weak.sort_by(|a, b| a.score.unwrap_or(2.0).partial_cmp(&b.score.unwrap_or(2.0)).unwrap_or(std::cmp::Ordering::Equal));
    let room = keep.saturating_sub(protected);
    let mut removed = 0;
    for e in weak.into_iter().skip(room) {
        conn.execute("INSERT OR IGNORE INTO epoch_rejects(camera_id,day) VALUES(?1,?2)", params![camera_id, e.start_day])?;
        conn.execute("DELETE FROM epochs WHERE id=?1", [e.id])?;
        removed += 1;
    }
    Ok(removed)
}

fn range_stats(conn: &Connection, camera_id: i64, from: i64, to: i64) -> rusqlite::Result<(i64, i64, i64)> {
    conn.query_row(
        "SELECT count(DISTINCT day), coalesce(sum(clips),0), coalesce(sum(bytes),0) FROM rollup WHERE camera_id=?1 AND day BETWEEN ?2 AND ?3",
        params![camera_id, from, to],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )
}

fn gap_json(g: &scene::Gap) -> Value {
    json!({ "day": g.day, "prev_day": g.prev_day, "adj": round3(g.adj), "across": round3(g.across), "within": round3(g.within) })
}

fn round3(v: f32) -> f64 {
    (v as f64 * 1000.0).round() / 1000.0
}

pub fn role_list() -> Value {
    Value::Array(ROLES.iter().map(|r| json!({ "id": r.0, "emoji": r.1, "label": r.2, "text": r.3 })).collect())
}

/// AI drafts of the camera's epochs by epoch id (none where the table does not exist yet).
fn drafts(conn: &Connection, camera_id: i64) -> std::collections::HashMap<i64, Value> {
    let mut out = std::collections::HashMap::new();
    let Ok(mut st) = conn.prepare("SELECT d.epoch_id,d.role,d.name,d.zones,d.source,d.note,d.created FROM epoch_drafts d JOIN epochs e ON e.id=d.epoch_id WHERE e.camera_id=?1") else { return out };
    let rows = st.query_map([camera_id], |r| {
        Ok((r.get::<_, i64>(0)?, json!({ "role": r.get::<_, String>(1)?, "name": r.get::<_, String>(2)?, "zones": serde_json::from_str::<Value>(&r.get::<_, String>(3)?).unwrap_or(json!([])), "source": r.get::<_, String>(4)?, "note": r.get::<_, String>(5)?, "created": r.get::<_, i64>(6)? })))
    });
    if let Ok(rows) = rows {
        out.extend(rows.flatten());
    }
    out
}

/// Throws the draft of an epoch away (accepted, saved over, or rejected).
pub fn clear_draft(conn: &Connection, epoch_id: i64) {
    let _ = conn.execute("DELETE FROM epoch_drafts WHERE epoch_id=?1", [epoch_id]);
}

/// Everything the timeline screen of one camera needs.
pub fn timeline(conn: &Connection, camera_id: i64) -> rusqlite::Result<Value> {
    let (name, files, bytes): (String, i64, i64) = conn.query_row("SELECT name,files,bytes FROM cameras WHERE id=?1", [camera_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
    let span = span(conn, camera_id)?;
    let total_days: i64 = conn.query_row("SELECT count(DISTINCT day) FROM rollup WHERE camera_id=?1", [camera_id], |r| r.get(0))?;
    let failed: i64 = conn.query_row("SELECT count(*) FROM epoch_days WHERE camera_id=?1 AND state=2", [camera_id], |r| r.get(0))?;
    let level = sens_get(conn, camera_id);
    let infos = load_days(conn, camera_id)?;
    let frames_ok = infos.len();
    let (days, skipped) = comparable(infos);
    let gaps = scene::gaps(&days);
    let (thr_across, thr_drop) = scene::thresholds(&gaps, level);

    let rows = load_epochs(conn, camera_id)?;
    let drafts = drafts(conn, camera_id);
    let (first, last) = span.unwrap_or((0, 0));
    let mut epochs = Vec::new();
    for (i, e) in rows.iter().enumerate() {
        let start = if i == 0 { first.min(e.start_day) } else { e.start_day };
        let end = rows.get(i + 1).map(|n| n.start_day - 1).unwrap_or(last);
        let (active, clips, ebytes) = range_stats(conn, camera_id, start, end)?;
        // Frames shown for the epoch come from the days that are compared (no infrared ones when avoidable).
        let idx0 = days.partition_point(|m| m.day < start);
        let idx1 = days.partition_point(|m| m.day <= end);
        let frames = idx1 - idx0;
        let samples: Vec<i64> = (0..5.min(frames)).map(|k| days[idx0 + if frames <= 5 { k } else { k * (frames - 1) / 4 }].day).collect();
        let boundary = if i == 0 {
            Value::Null
        } else {
            // The gap in front of the first frame at or after the boundary day.
            let r = days.partition_point(|d| d.day < e.start_day);
            if r >= 1 && r < days.len() {
                let mut b = gap_json(&scene::gap_at(&days, r));
                b["gap_days"] = json!((days[r].day - days[r - 1].day - 1).max(0));
                b
            } else {
                Value::Null
            }
        };
        epochs.push(json!({
            "id": e.id, "idx": i, "start": start, "end": end, "span_days": end - start + 1, "active_days": active,
            "clips": clips, "bytes": ebytes, "name": e.name, "role": e.role, "note": e.note, "no_cloud": e.no_cloud, "cloud_ok": e.cloud_ok,
            "cloud_allowed": cloud_allowed(&e.role, e.no_cloud, e.cloud_ok), "confirmed": e.confirmed || i == 0, "origin": e.origin,
            "zones": serde_json::from_str::<Value>(&e.zones).unwrap_or(json!([])), "frames": frames, "samples": samples,
            "boundary": boundary, "score": e.score, "draft": drafts.get(&e.id).cloned().unwrap_or(Value::Null),
        }));
    }
    let curve: Vec<Value> = gaps.iter().map(|g| json!([g.day, round3(g.across), round3(g.adj)])).collect();
    Ok(json!({
        "camera": { "id": camera_id, "name": name, "files": files, "bytes": bytes, "first_day": first, "last_day": last, "days_total": total_days, "frames_ok": frames_ok, "frames_compared": days.len(), "frames_skipped": skipped, "frames_failed": failed },
        "sens": level, "thresholds": { "across": thr_across, "drop": thr_drop },
        "epochs": epochs, "curve": curve, "roles": role_list(),
    }))
}

/// One epoch for its edit screen: the numbers, sample frames across it, neighbours.
pub fn epoch_detail(conn: &Connection, epoch_id: i64) -> rusqlite::Result<Option<Value>> {
    let Some(camera_id) = conn.query_row("SELECT camera_id FROM epochs WHERE id=?1", [epoch_id], |r| r.get::<_, i64>(0)).optional()? else { return Ok(None) };
    let tl = timeline(conn, camera_id)?;
    let list = tl["epochs"].as_array().cloned().unwrap_or_default();
    let Some(pos) = list.iter().position(|e| e["id"] == epoch_id) else { return Ok(None) };
    let e = list[pos].clone();
    // Up to 12 frames spread over the epoch, to choose the one the zones are drawn on.
    let (start, end) = (e["start"].as_i64().unwrap_or(0), e["end"].as_i64().unwrap_or(0));
    let mut st = conn.prepare("SELECT day,clip_ts,bright,sat FROM epoch_days WHERE camera_id=?1 AND state=1 AND day BETWEEN ?2 AND ?3 ORDER BY day")?;
    let all: Vec<(i64, i64, f64, f64)> = st
        .query_map(params![camera_id, start, end], |r| Ok((r.get(0)?, r.get::<_, Option<i64>>(1)?.unwrap_or(0), r.get::<_, Option<f64>>(2)?.unwrap_or(0.0), r.get::<_, Option<f64>>(3)?.unwrap_or(0.0))))?
        .collect::<Result<_, _>>()?;
    let n = all.len().min(12);
    let frames: Vec<Value> = (0..n)
        .map(|k| {
            let f = &all[if n <= 1 { 0 } else { k * (all.len() - 1) / (n - 1) }];
            json!({ "day": f.0, "ts": f.1, "bright": f.2.round(), "ir": f.3 < IR_SAT as f64, "weak": f.3 < IR_SAT as f64 || f.2 < DARK_BRIGHT as f64 })
        })
        .collect();
    Ok(Some(json!({
        "camera": tl["camera"], "epoch": e, "prev": if pos > 0 { list[pos - 1].clone() } else { Value::Null },
        "next": list.get(pos + 1).cloned().unwrap_or(Value::Null), "frames": frames, "roles": tl["roles"], "count": list.len(),
    })))
}

/// Frames of `n` valid days on each side of `day`, with the similarity of each neighbour pair:
/// where the scene really changed.
pub fn around(conn: &Connection, camera_id: i64, day: i64, n: usize) -> rusqlite::Result<Value> {
    let load = |sql: &str| -> rusqlite::Result<Vec<DayInfo>> {
        let mut st = conn.prepare(sql)?;
        let rows = st.query_map(params![camera_id, day, n as i64], |r| {
            let edges: Vec<u8> = r.get(4)?;
            Ok(DayInfo { day: r.get(0)?, clip_ts: r.get::<_, Option<i64>>(1)?.unwrap_or(0), bright: r.get::<_, Option<f64>>(2)?.unwrap_or(0.0) as f32, sat: r.get::<_, Option<f64>>(3)?.unwrap_or(0.0) as f32, v: scene::prepare(&edges) })
        })?;
        rows.collect()
    };
    let mut left = load("SELECT day,clip_ts,bright,sat,edges FROM epoch_days WHERE camera_id=?1 AND state=1 AND day<?2 ORDER BY day DESC LIMIT ?3")?;
    left.reverse();
    let right = load("SELECT day,clip_ts,bright,sat,edges FROM epoch_days WHERE camera_id=?1 AND state=1 AND day>=?2 ORDER BY day LIMIT ?3")?;
    let split = left.len();
    let all: Vec<DayInfo> = left.into_iter().chain(right).collect();
    // Similarity to the previous ordinary picture; infrared and black ones get none.
    let mut last_good: Option<usize> = None;
    let items: Vec<Value> = all
        .iter()
        .enumerate()
        .map(|(i, d)| {
            let adj = if d.weak() { None } else { last_good.map(|j| round3(scene::sim(&all[j].v, &d.v))) };
            if !d.weak() {
                last_good = Some(i);
            }
            json!({ "day": d.day, "ts": d.clip_ts, "bright": d.bright.round(), "ir": d.sat < IR_SAT, "weak": d.weak(), "adj": adj, "after": i >= split })
        })
        .collect();
    Ok(json!({ "days": items }))
}

#[derive(Debug)]
pub struct Zone {
    pub kind: String,
    pub points: Vec<[f64; 2]>,
}

/// Validates zones coming from the screen; coordinates are clamped to 0..1.
pub fn parse_zones(v: &Value) -> Result<Vec<Zone>, String> {
    let arr = v.as_array().ok_or("зоны: ожидался список")?;
    if arr.len() > 40 {
        return Err("слишком много зон (максимум 40)".into());
    }
    let mut out = Vec::new();
    for z in arr {
        let kind = z.get("kind").and_then(Value::as_str).unwrap_or("");
        if kind != "plausible" && kind != "noise" && kind != "clear" {
            return Err(format!("зона: неизвестный вид «{kind}»"));
        }
        let pts = z.get("points").and_then(Value::as_array).ok_or("зона без точек")?;
        if pts.len() < 3 || pts.len() > 200 {
            return Err("в зоне должно быть от 3 до 200 точек".into());
        }
        let mut points = Vec::new();
        for p in pts {
            let (x, y) = (p.get(0).and_then(Value::as_f64), p.get(1).and_then(Value::as_f64));
            let (Some(x), Some(y)) = (x, y) else { return Err("зона: точка не из двух чисел".into()) };
            points.push([(x.clamp(0.0, 1.0) * 10000.0).round() / 10000.0, (y.clamp(0.0, 1.0) * 10000.0).round() / 10000.0]);
        }
        out.push(Zone { kind: kind.into(), points });
    }
    Ok(out)
}

pub fn zones_json(zones: &[Zone]) -> String {
    serde_json::to_string(&zones.iter().map(|z| json!({ "kind": z.kind, "points": z.points })).collect::<Vec<_>>()).unwrap_or_else(|_| "[]".into())
}

pub struct Edit {
    pub name: Option<String>,
    pub role: Option<String>,
    pub note: Option<String>,
    pub no_cloud: Option<bool>,
    pub cloud_ok: Option<bool>,
    pub zones: Option<Vec<Zone>>,
}

/// Returns the camera id.
pub fn update(conn: &Connection, epoch_id: i64, e: Edit) -> Result<i64, String> {
    let camera_id: i64 = conn.query_row("SELECT camera_id FROM epochs WHERE id=?1", [epoch_id], |r| r.get(0)).map_err(|_| "эпоха не найдена".to_string())?;
    if let Some(r) = &e.role {
        if !role_ok(r) {
            return Err(format!("неизвестная роль «{r}»"));
        }
    }
    let db_err = |x: rusqlite::Error| x.to_string();
    let now = db::now();
    if let Some(v) = e.name {
        conn.execute("UPDATE epochs SET name=?2, updated=?3 WHERE id=?1", params![epoch_id, v.trim().chars().take(80).collect::<String>(), now]).map_err(db_err)?;
    }
    if let Some(v) = e.role {
        conn.execute("UPDATE epochs SET role=?2, updated=?3 WHERE id=?1", params![epoch_id, v, now]).map_err(db_err)?;
    }
    if let Some(v) = e.note {
        conn.execute("UPDATE epochs SET note=?2, updated=?3 WHERE id=?1", params![epoch_id, v.trim().chars().take(500).collect::<String>(), now]).map_err(db_err)?;
    }
    if let Some(v) = e.no_cloud {
        conn.execute("UPDATE epochs SET no_cloud=?2, updated=?3 WHERE id=?1", params![epoch_id, v as i64, now]).map_err(db_err)?;
    }
    if let Some(v) = e.cloud_ok {
        conn.execute("UPDATE epochs SET cloud_ok=?2, updated=?3 WHERE id=?1", params![epoch_id, v as i64, now]).map_err(db_err)?;
    }
    if let Some(z) = e.zones {
        conn.execute("UPDATE epochs SET zones=?2, updated=?3 WHERE id=?1", params![epoch_id, zones_json(&z), now]).map_err(db_err)?;
    }
    Ok(camera_id)
}

pub fn confirm(conn: &Connection, epoch_id: i64) -> Result<i64, String> {
    let camera_id: i64 = conn.query_row("SELECT camera_id FROM epochs WHERE id=?1", [epoch_id], |r| r.get(0)).map_err(|_| "эпоха не найдена".to_string())?;
    conn.execute("UPDATE epochs SET confirmed=1, updated=?2 WHERE id=?1", params![epoch_id, db::now()]).map_err(|e| e.to_string())?;
    Ok(camera_id)
}

/// Moves the start of an epoch (not the first one) to `day`; the boundary becomes confirmed.
pub fn move_start(conn: &Connection, epoch_id: i64, day: i64) -> Result<i64, String> {
    let (camera_id, start, origin): (i64, i64, String) =
        conn.query_row("SELECT camera_id,start_day,origin FROM epochs WHERE id=?1", [epoch_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).map_err(|_| "эпоха не найдена".to_string())?;
    if origin == "first" {
        return Err("Начало первой эпохи — первый день записей камеры, его не двигают".into());
    }
    let (first, last) = span(conn, camera_id).map_err(|e| e.to_string())?.ok_or("у камеры нет записей")?;
    let prev: Option<i64> = conn.query_row("SELECT max(start_day) FROM epochs WHERE camera_id=?1 AND start_day<?2", params![camera_id, start], |r| r.get(0)).map_err(|e| e.to_string())?;
    let next: Option<i64> = conn.query_row("SELECT min(start_day) FROM epochs WHERE camera_id=?1 AND start_day>?2", params![camera_id, start], |r| r.get(0)).map_err(|e| e.to_string())?;
    let lo = prev.unwrap_or(first) + 1;
    let hi = next.map(|n| n - 1).unwrap_or(last);
    if day < lo || day > hi {
        return Err(format!("Граница должна быть между {} и {} (соседние границы)", timeparse::day_iso(lo), timeparse::day_iso(hi)));
    }
    conn.execute("UPDATE epochs SET start_day=?2, confirmed=1, updated=?3 WHERE id=?1", params![epoch_id, day, db::now()]).map_err(|e| e.to_string())?;
    Ok(camera_id)
}

/// Removes a boundary: the epoch merges into the previous one. The suggestion is remembered
/// as rejected. Returns the camera id.
pub fn merge_into_previous(conn: &Connection, epoch_id: i64) -> Result<i64, String> {
    let (camera_id, start, origin): (i64, i64, String) =
        conn.query_row("SELECT camera_id,start_day,origin FROM epochs WHERE id=?1", [epoch_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).map_err(|_| "эпоха не найдена".to_string())?;
    if origin == "first" {
        return Err("У первой эпохи нет границы с предыдущей".into());
    }
    conn.execute("INSERT OR IGNORE INTO epoch_rejects(camera_id,day) VALUES(?1,?2)", params![camera_id, start]).map_err(|e| e.to_string())?;
    conn.execute("DELETE FROM epochs WHERE id=?1", [epoch_id]).map_err(|e| e.to_string())?;
    Ok(camera_id)
}

/// Adds a boundary on `day` (a manual one, confirmed); the new epoch inherits role and zones.
pub fn split(conn: &Connection, camera_id: i64, day: i64) -> Result<i64, String> {
    let (first, last) = span(conn, camera_id).map_err(|e| e.to_string())?.ok_or("у камеры нет записей")?;
    if day <= first || day > last {
        return Err(format!("Граница должна быть после {} и не позже {}", timeparse::day_iso(first), timeparse::day_iso(last)));
    }
    ensure_first(conn, camera_id).map_err(|e| e.to_string())?;
    let exists: i64 = conn.query_row("SELECT count(*) FROM epochs WHERE camera_id=?1 AND start_day=?2", params![camera_id, day], |r| r.get(0)).map_err(|e| e.to_string())?;
    if exists > 0 {
        return Err("В этот день уже начинается эпоха".into());
    }
    let (role, zones, no_cloud, cloud_ok): (String, String, i64, i64) = conn
        .query_row("SELECT role,zones,no_cloud,cloud_ok FROM epochs WHERE camera_id=?1 AND start_day<?2 ORDER BY start_day DESC LIMIT 1", params![camera_id, day], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
        .map_err(|e| e.to_string())?;
    let now = db::now();
    conn.execute("INSERT INTO epochs(camera_id,start_day,role,zones,no_cloud,cloud_ok,confirmed,origin,created,updated) VALUES(?1,?2,?3,?4,?5,?7,1,'manual',?6,?6)", params![camera_id, day, role, zones, no_cloud, now, cloud_ok]).map_err(|e| e.to_string())?;
    let id = conn.last_insert_rowid();
    conn.execute("DELETE FROM epoch_rejects WHERE camera_id=?1 AND day BETWEEN ?2 AND ?3", params![camera_id, day - NEAR, day + NEAR]).map_err(|e| e.to_string())?;
    Ok(id)
}

// ---------- export ----------

#[derive(Serialize)]
struct ZoneOut {
    kind: String,
    points: Vec<[f64; 2]>,
}
#[derive(Serialize)]
struct EpochOut {
    name: String,
    from: String,
    to: String,
    role: String,
    /// False for the nursery and for epochs the user banned: nothing from them goes to a cloud AI.
    cloud_ai: bool,
    boundary_confirmed: bool,
    #[serde(skip_serializing_if = "String::is_empty")]
    note: String,
    clips: i64,
    bytes: i64,
    zone: Vec<ZoneOut>,
    /// The epoch's own method (stage M5): version and the values that differ from the defaults.
    #[serde(skip_serializing_if = "Option::is_none")]
    method: Option<MethodOut>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    method_history: Vec<HistOut>,
    /// Quality of the H.265 re-encode of this epoch (stage M6), when the user set it.
    #[serde(skip_serializing_if = "Option::is_none")]
    convert: Option<crate::convert::Quality>,
}
#[derive(Serialize)]
struct MethodOut {
    version: i64,
    overrides: std::collections::BTreeMap<String, Value>,
}
#[derive(Serialize)]
struct HistOut {
    version: i64,
    at: String,
    origin: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    note: String,
    changes: Vec<String>,
}
#[derive(Serialize)]
struct ProfileOut {
    camera: String,
    epoch: Vec<EpochOut>,
}

fn file_name(camera: &str) -> String {
    let safe: String = camera.chars().map(|c| if c.is_alphanumeric() || c == '-' || c == '_' || c == '.' { c } else { '_' }).collect();
    format!("{safe}.toml")
}

/// Writes `<profiles>/<camera>.toml` from the database; returns the path.
pub fn export_camera(conn: &Connection, cfg: &Config, camera_id: i64) -> Result<PathBuf, String> {
    let e = |x: rusqlite::Error| x.to_string();
    let name: String = conn.query_row("SELECT name FROM cameras WHERE id=?1", [camera_id], |r| r.get(0)).map_err(e)?;
    let rows = load_epochs(conn, camera_id).map_err(e)?;
    let (first, last) = span(conn, camera_id).map_err(e)?.ok_or("у камеры нет записей")?;
    if rows.is_empty() {
        return Err("у камеры ещё нет эпох".into());
    }
    let mut out = ProfileOut { camera: name.clone(), epoch: Vec::new() };
    for (i, r) in rows.iter().enumerate() {
        let start = if i == 0 { first.min(r.start_day) } else { r.start_day };
        let end = rows.get(i + 1).map(|n| n.start_day - 1).unwrap_or(last);
        let (_, clips, bytes) = range_stats(conn, camera_id, start, end).map_err(e)?;
        let zones: Vec<Value> = serde_json::from_str(&r.zones).unwrap_or_default();
        out.epoch.push(EpochOut {
            name: if r.name.is_empty() { format!("epoch {}", i + 1) } else { r.name.clone() },
            from: timeparse::day_iso(start),
            to: timeparse::day_iso(end),
            role: if r.role.is_empty() { "other".into() } else { r.role.clone() },
            cloud_ai: cloud_allowed(&r.role, r.no_cloud, r.cloud_ok),
            boundary_confirmed: r.confirmed || i == 0,
            note: r.note.clone(),
            clips,
            bytes,
            zone: zones
                .iter()
                .filter_map(|z| Some(ZoneOut { kind: z["kind"].as_str()?.to_string(), points: serde_json::from_value(z["points"].clone()).ok()? }))
                .collect(),
            method: (r.method_ver > 0).then(|| MethodOut { version: r.method_ver, overrides: crate::method::Method::parse(&r.method).0.into_iter().collect() }),
            method_history: crate::method::history(conn, r.id)
                .map_err(e)?
                .into_iter()
                .map(|h| HistOut {
                    version: h["ver"].as_i64().unwrap_or(0),
                    at: h["at"].as_i64().map(|t| timeparse::day_iso(t.div_euclid(86400))).unwrap_or_default(),
                    origin: h["origin"].as_str().unwrap_or("").into(),
                    note: h["note"].as_str().unwrap_or("").into(),
                    changes: h["diff"].as_array().map(|a| a.iter().map(|d| format!("{}: {} → {}", d["label"].as_str().unwrap_or(""), d["from"].as_str().unwrap_or(""), d["to"].as_str().unwrap_or(""))).collect()).unwrap_or_default(),
                })
                .collect(),
            convert: (r.convert != "{}").then(|| crate::convert::Quality::resolve(cfg, &r.convert)),
        });
    }
    let text = format!(
        "# camclean epoch profile, written by the program (docs/design.md section 4). Edit epochs in the UI.\n# Never commit this folder: it names cameras and rooms.\n{}",
        toml::to_string(&out).map_err(|x| x.to_string())?
    );
    let dir = Path::new(&cfg.storage.profiles);
    std::fs::create_dir_all(dir).map_err(|x| format!("{}: {x}", dir.display()))?;
    let path = dir.join(file_name(&name));
    std::fs::write(&path, text).map_err(|x| format!("{}: {x}", path.display()))?;
    Ok(path)
}

/// Exports every camera that has epochs; returns how many files were written.
pub fn export_all(conn: &Connection, cfg: &Config) -> Result<usize, String> {
    let ids: Vec<i64> = conn
        .prepare("SELECT DISTINCT camera_id FROM epochs")
        .and_then(|mut st| st.query_map([], |r| r.get(0))?.collect::<Result<_, _>>())
        .map_err(|e| e.to_string())?;
    let mut n = 0;
    for id in ids {
        export_camera(conn, cfg, id)?;
        n += 1;
    }
    Ok(n)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mem() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("CREATE TABLE kv (key TEXT PRIMARY KEY, value TEXT NOT NULL);").unwrap();
        conn.execute_batch("CREATE TABLE rollup (camera_id INTEGER, day INTEGER, hour INTEGER, clips INTEGER, bytes INTEGER);").unwrap();
        conn.execute_batch("CREATE TABLE cameras (id INTEGER PRIMARY KEY, name TEXT, files INTEGER, bytes INTEGER);").unwrap();
        conn.execute_batch(
            "CREATE TABLE epochs (id INTEGER PRIMARY KEY, camera_id INTEGER NOT NULL, start_day INTEGER NOT NULL, name TEXT NOT NULL DEFAULT '', role TEXT NOT NULL DEFAULT '',
               note TEXT NOT NULL DEFAULT '', zones TEXT NOT NULL DEFAULT '[]', no_cloud INTEGER NOT NULL DEFAULT 0, cloud_ok INTEGER NOT NULL DEFAULT 0, confirmed INTEGER NOT NULL DEFAULT 0,
               origin TEXT NOT NULL DEFAULT 'auto', score REAL, created INTEGER NOT NULL, updated INTEGER NOT NULL, method TEXT NOT NULL DEFAULT '{}', method_ver INTEGER NOT NULL DEFAULT 0, convert TEXT NOT NULL DEFAULT '{}', UNIQUE (camera_id, start_day));
             CREATE TABLE epoch_rejects (camera_id INTEGER NOT NULL, day INTEGER NOT NULL, PRIMARY KEY (camera_id, day));",
        )
        .unwrap();
        conn.execute("INSERT INTO cameras VALUES(1,'cam',100,1000)", []).unwrap();
        for d in 100..200 {
            conn.execute("INSERT INTO rollup VALUES(1,?1,12,5,50)", [d]).unwrap();
        }
        conn
    }

    #[test]
    fn split_move_merge_keep_the_partition_valid() {
        let conn = mem();
        let a = split(&conn, 1, 150).unwrap();
        assert!(split(&conn, 1, 150).is_err(), "no second boundary on the same day");
        assert!(split(&conn, 1, 100).is_err(), "no boundary on the first day");
        let b = split(&conn, 1, 170).unwrap();
        assert!(move_start(&conn, b, 150).is_err(), "cannot cross another boundary");
        move_start(&conn, b, 160).unwrap();
        update(&conn, a, Edit { name: Some("garden".into()), role: Some("garden".into()), note: None, no_cloud: None, cloud_ok: None, zones: None }).unwrap();
        merge_into_previous(&conn, b).unwrap();
        let rows = load_epochs(&conn, 1).unwrap();
        assert_eq!(rows.iter().map(|r| r.start_day).collect::<Vec<_>>(), vec![100, 150]);
        assert_eq!(rows[0].origin, "first");
        // a removed boundary is not suggested again nearby
        let rejected: i64 = conn.query_row("SELECT count(*) FROM epoch_rejects WHERE day=160", [], |r| r.get(0)).unwrap();
        assert_eq!(rejected, 1);
        let t = timeline(&conn, 1);
        assert!(t.is_err(), "no epoch_days table in this test db, the error must surface and not panic");
    }

    #[test]
    fn trim_keeps_first_touched_and_the_strongest_suggestions() {
        let conn = mem();
        ensure_first(&conn, 1).unwrap();
        // five suggested boundaries; a lower score is a stronger one
        for (day, score) in [(110, 0.50), (120, 0.10), (130, 0.40), (140, 0.20), (150, 0.30)] {
            conn.execute("INSERT INTO epochs(camera_id,start_day,confirmed,origin,score,created,updated) VALUES(1,?1,0,'auto',?2,0,0)", params![day, score]).unwrap();
        }
        // one the user has named: never removed, and it takes one place of the allowed total
        conn.execute("UPDATE epochs SET name='mine' WHERE start_day=110", []).unwrap();
        let removed = trim_to(&conn, 1, 4).unwrap();
        assert_eq!(removed, 2);
        let left: Vec<i64> = load_epochs(&conn, 1).unwrap().iter().map(|r| r.start_day).collect();
        assert_eq!(left, vec![100, 110, 120, 140], "first + named + two strongest");
        let rejected: i64 = conn.query_row("SELECT count(*) FROM epoch_rejects", [], |r| r.get(0)).unwrap();
        assert_eq!(rejected, 2, "removed boundaries are not suggested again");
        assert_eq!(trim_to(&conn, 1, 1).unwrap(), 2, "even a tiny limit keeps the first and the named ones");
    }

    #[test]
    fn nursery_never_goes_to_cloud() {
        assert!(!cloud_allowed("nursery", false, true));
        assert!(!cloud_allowed("garden", true, false));
        assert!(cloud_allowed("garden", false, false));
        assert!(!cloud_allowed("room", false, false), "rooms need consent");
        assert!(cloud_allowed("room", false, true));
    }

    #[test]
    fn an_ai_draft_is_shown_apart_and_leaves_the_epoch_alone() {
        let conn = mem();
        assert!(drafts(&conn, 1).is_empty(), "no drafts table yet: nothing, and no error");
        conn.execute_batch("CREATE TABLE epoch_drafts (epoch_id INTEGER PRIMARY KEY, role TEXT NOT NULL DEFAULT '', name TEXT NOT NULL DEFAULT '', zones TEXT NOT NULL DEFAULT '[]', source TEXT NOT NULL, note TEXT NOT NULL DEFAULT '', created INTEGER NOT NULL);").unwrap();
        let id = split(&conn, 1, 150).unwrap();
        conn.execute("INSERT INTO epoch_drafts VALUES(?1,'garden','двор','[{\"kind\":\"noise\",\"points\":[[0,0],[1,0],[1,1]]}]','claude','note',5)", [id]).unwrap();
        let d = drafts(&conn, 1);
        assert_eq!(d[&id]["name"], "двор");
        assert_eq!(d[&id]["source"], "claude");
        assert_eq!(d[&id]["zones"][0]["kind"], "noise");
        let e = load_epochs(&conn, 1).unwrap().into_iter().find(|e| e.id == id).unwrap();
        assert_eq!((e.name.as_str(), e.zones.as_str()), ("", "[]"), "the epoch itself is not touched");
        clear_draft(&conn, id);
        assert!(drafts(&conn, 1).is_empty());
    }

    #[test]
    fn zones_are_validated_and_clamped() {
        let ok = parse_zones(&json!([{ "kind": "noise", "points": [[-0.2, 0.0], [1.5, 0.0], [0.5, 1.0]] }])).unwrap();
        assert_eq!(ok[0].points[0], [0.0, 0.0]);
        assert_eq!(ok[0].points[1], [1.0, 0.0]);
        assert!(parse_zones(&json!([{ "kind": "weird", "points": [[0, 0], [1, 0], [1, 1]] }])).is_err());
        assert!(parse_zones(&json!([{ "kind": "noise", "points": [[0, 0], [1, 0]] }])).is_err());
    }
}
