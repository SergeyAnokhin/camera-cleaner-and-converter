//! Epochs of a camera: suggested and confirmed boundaries, names, roles, zones, and the
//! export to `profiles/<camera>.toml`. Everything here works on the database only.

use crate::config::Config;
use crate::{db, scene, shift, timeparse};
use rusqlite::{params, Connection, OptionalExtension};
use serde::Serialize;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

/// (id, emoji, label, one-line meaning). Methods per role: docs/methods.md.
pub const ROLES: &[(&str, &str, &str, &str)] = &[
    ("nursery", "🧸", "Детская", "мягкая чистка: мусор — только длинная статика; в облако уходят только кадры без людей после проверки и вашего подтверждения"),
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

/// May the clips of this epoch (frames picked by motion) go to the cloud? Rooms and the nursery: no, only person-free
/// frames checked locally go (`cloud_policy`); the street needs the user's consent (`cloud_ok`); any epoch can be banned.
/// Same rule as at the moment of sending (`ai::cloud_refusal`).
pub fn cloud_allowed(role: &str, no_cloud: bool, cloud_ok: bool) -> bool {
    crate::ai::cloud_refusal(role, no_cloud, cloud_ok, &[]).is_none()
}

/// `deny`, `allow` or `empty_only` for the epoch screen (the settings' list of banned roles is applied by the caller).
pub fn cloud_policy_name(role: &str, no_cloud: bool, cloud_ok: bool) -> &'static str {
    match crate::ai::cloud_policy(role, no_cloud, cloud_ok, &[]) {
        crate::ai::Policy::Deny(_) => "deny",
        crate::ai::Policy::Allow => "allow",
        crate::ai::Policy::EmptyOnly => "empty_only",
    }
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
    /// Name, role, zones and settings were copied from the previous epoch when this one was created
    /// and the zones have not been looked at on this epoch's own frames yet.
    pub inherited: bool,
}

impl EpochRow {
    /// The user has put something into this epoch; it must survive a re-suggestion.
    fn touched(&self) -> bool {
        // Copied content is not "put in" by the user: a re-suggestion may replace such an epoch, and the
        // previous epoch (which has the same content) covers its days again.
        !self.inherited
            && (!self.name.is_empty() || !self.role.is_empty() || !self.note.is_empty() || self.zones != "[]" || self.no_cloud || self.cloud_ok || self.method_ver > 0 || self.convert != "{}")
    }
}

pub fn load_epochs(conn: &Connection, camera_id: i64) -> rusqlite::Result<Vec<EpochRow>> {
    let mut st = conn.prepare("SELECT id,start_day,name,role,note,zones,no_cloud,confirmed,origin,score,cloud_ok,method,method_ver,convert,inherited FROM epochs WHERE camera_id=?1 ORDER BY start_day")?;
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
            inherited: r.get::<_, i64>(14)? != 0,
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

/// Inserts an epoch starting on `day` that CONTINUES the one before it: the same name, role, note, zones,
/// cloud settings and re-encode quality. A camera that was nudged a little is still the same place, and
/// the user's work on the earlier part (zones drawn, a name given) must not be lost. When something was
/// copied the epoch is marked `inherited`: its zones are shown as "to be checked" until the user looks
/// at them on the epoch's own frames. Returns the new id, 0 when an epoch already starts that day.
fn insert_heir(conn: &Connection, camera_id: i64, day: i64, origin: &str, confirmed: bool, score: Option<f64>) -> rusqlite::Result<i64> {
    type Parent = (String, String, String, String, i64, i64, String);
    let parent: Option<Parent> = conn
        .query_row(
            "SELECT name,role,note,zones,no_cloud,cloud_ok,convert FROM epochs WHERE camera_id=?1 AND start_day<?2 ORDER BY start_day DESC LIMIT 1",
            params![camera_id, day],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?)),
        )
        .optional()?;
    let (name, role, note, zones, no_cloud, cloud_ok, convert) = parent.unwrap_or_else(|| (String::new(), String::new(), String::new(), "[]".into(), 0, 0, "{}".into()));
    let copied = !name.is_empty() || !role.is_empty() || !note.is_empty() || zones != "[]" || no_cloud != 0 || cloud_ok != 0 || convert != "{}";
    let now = db::now();
    let n = conn.execute(
        "INSERT OR IGNORE INTO epochs(camera_id,start_day,name,role,note,zones,no_cloud,cloud_ok,convert,confirmed,origin,score,inherited,created,updated) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?14)",
        params![camera_id, day, name, role, note, zones, no_cloud, cloud_ok, convert, confirmed as i64, origin, score, copied as i64, now],
    )?;
    Ok(if n > 0 { conn.last_insert_rowid() } else { 0 })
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
    let mut added = 0;
    for i in cands {
        let g = &gaps[i];
        if kept.iter().chain(rejected.iter()).any(|&d| (d - g.day).abs() <= NEAR) {
            continue;
        }
        // A new boundary inside an epoch continues it: same name, role and zones (to be checked on the new frames).
        added += (insert_heir(conn, camera_id, g.day, "auto", false, Some(g.across as f64))? > 0) as usize;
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

/// The weakest spot of an epoch: the place inside it where the app's own rule (at the usual sensitivity 3,
/// calibrated on the camera's own noise) would put a boundary, the lowest similarity of them. `span` = the
/// epoch's frames `[first, end)` in the list of compared days; places within the comparison window of its
/// edges are left out (their window reaches into the neighbour epoch). `Null` = no such place, or too few frames.
/// A hit in the middle of an epoch means the camera may have been moved there, and the zones drawn on one frame
/// fit only a part of the epoch. `rejected` = the user removed a suggested boundary there earlier (it is not
/// suggested again; add it by hand with "Добавить границу").
fn weakest_inside(gaps: &[scene::Gap], span: (usize, usize), rejected: &[i64]) -> Value {
    let (max_across, min_drop) = scene::thresholds(gaps, 3);
    let (i0, i1) = span;
    let worst = gaps
        .iter()
        .filter(|g| g.idx >= i0 + scene::WINDOW && g.idx + scene::WINDOW <= i1 && g.across < max_across && g.within - g.across > min_drop)
        .min_by(|a, b| a.across.partial_cmp(&b.across).unwrap_or(std::cmp::Ordering::Equal));
    match worst {
        Some(g) => json!({ "day": g.day, "across": round3(g.across), "adj": round3(g.adj), "rejected": rejected.iter().any(|d| (d - g.day).abs() <= NEAR) }),
        None => Value::Null,
    }
}

fn rejected_days(conn: &Connection, camera_id: i64) -> Vec<i64> {
    conn.prepare("SELECT day FROM epoch_rejects WHERE camera_id=?1").and_then(|mut st| st.query_map([camera_id], |r| r.get(0))?.collect()).unwrap_or_default()
}

/// How exact the zones of an epoch must be: by how much of the camera's recording lives in it.
/// "high": 20 000 clips, or a quarter of the camera's clips when that is at least 8 000; "mid": 3 000 clips, or
/// 5 % of the camera's clips when that is at least 1 000; else "low" (a few hundred clips do not justify exact zones).
pub fn importance(clips: i64, camera_clips: i64) -> &'static str {
    let share = if camera_clips > 0 { clips as f64 / camera_clips as f64 } else { 0.0 };
    if clips >= 20_000 || (share >= 0.25 && clips >= 8_000) {
        "high"
    } else if clips >= 3_000 || (share >= 0.05 && clips >= 1_000) {
        "mid"
    } else {
        "low"
    }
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
    // `expected_alarm` is Claude's own estimate of the alarm share (a table of an older version has no such column)
    let col = if conn.prepare("SELECT expected_alarm FROM epoch_drafts LIMIT 0").is_ok() { "d.expected_alarm" } else { "NULL" };
    let Ok(mut st) = conn.prepare(&format!("SELECT d.epoch_id,d.role,d.name,d.zones,d.source,d.note,d.created,{col} FROM epoch_drafts d JOIN epochs e ON e.id=d.epoch_id WHERE e.camera_id=?1")) else { return out };
    let rows = st.query_map([camera_id], |r| {
        Ok((r.get::<_, i64>(0)?, json!({ "role": r.get::<_, String>(1)?, "name": r.get::<_, String>(2)?, "zones": serde_json::from_str::<Value>(&r.get::<_, String>(3)?).unwrap_or(json!([])), "source": r.get::<_, String>(4)?, "note": r.get::<_, String>(5)?, "created": r.get::<_, i64>(6)?, "expected_alarm": r.get::<_, Option<f64>>(7)? })))
    });
    if let Ok(rows) = rows {
        out.extend(rows.flatten());
    }
    // the share of alarms the draft's zones would give (the "after" next to the epoch's own "before")
    for (id, v) in out.iter_mut() {
        v["alarm_after"] = crate::alarm::summary(conn, *id, Some(&v["zones"].to_string()));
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
    let weak_days: std::collections::HashSet<i64> = infos.iter().filter(|d| d.weak()).map(|d| d.day).collect();
    let (days, skipped) = comparable(infos);
    let gaps = scene::gaps(&days);
    let (thr_across, thr_drop) = scene::thresholds(&gaps, level);

    let rows = load_epochs(conn, camera_id)?;
    let rejects = rejected_days(conn, camera_id);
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
                // how far the camera moved across the boundary (computed by the epochs stage or on request; Null = not yet)
                let (before, after): (Vec<i64>, Vec<i64>) = (days[r.saturating_sub(2)..r].iter().map(|d| d.day).collect(), days[r..(r + 2).min(days.len())].iter().map(|d| d.day).collect());
                b["shift"] = shift::boundary_pick(conn, camera_id, &before, &after).map(|s| shift::json_of(&s, weak_days.contains(&s.day_a) != weak_days.contains(&s.day_b))).unwrap_or(Value::Null);
                b
            } else {
                Value::Null
            }
        };
        epochs.push(json!({
            "id": e.id, "idx": i, "start": start, "end": end, "span_days": end - start + 1, "active_days": active,
            "clips": clips, "bytes": ebytes, "name": e.name, "role": e.role, "note": e.note, "no_cloud": e.no_cloud, "cloud_ok": e.cloud_ok,
            "cloud_allowed": cloud_allowed(&e.role, e.no_cloud, e.cloud_ok), "cloud_policy": cloud_policy_name(&e.role, e.no_cloud, e.cloud_ok), "confirmed": e.confirmed || i == 0, "origin": e.origin,
            "zones": serde_json::from_str::<Value>(&e.zones).unwrap_or(json!([])), "frames": frames, "samples": samples,
            "boundary": boundary, "score": e.score, "draft": drafts.get(&e.id).cloned().unwrap_or(Value::Null),
            "alarm": crate::alarm::summary(conn, e.id, None),
            "inherited": e.inherited, "importance": importance(clips, files), "drift": weakest_inside(&gaps, (idx0, idx1), &rejects),
            "share_clips": if files > 0 { clips as f64 / files as f64 } else { 0.0 },
            "share_days": if total_days > 0 { active as f64 / total_days as f64 } else { 0.0 },
        }));
    }
    let curve: Vec<Value> = gaps.iter().map(|g| json!([g.day, round3(g.across), round3(g.adj)])).collect();
    Ok(json!({
        "camera": { "id": camera_id, "name": name, "files": files, "bytes": bytes, "first_day": first, "last_day": last, "days_total": total_days, "frames_ok": frames_ok, "frames_compared": days.len(), "frames_skipped": skipped, "frames_failed": failed },
        "sens": level, "thresholds": { "across": thr_across, "drop": thr_drop },
        "epochs": epochs, "curve": curve, "roles": role_list(),
    }))
}

/// Every epoch of every camera with video, what is in it (days, clips, volume) and what is still to do with
/// its zones: the list "where is it worth being exact", sorted by clips, biggest first.
pub fn worklist(conn: &Connection) -> rusqlite::Result<Value> {
    let mut out = Vec::new();
    for (camera_id, camera) in crate::epochs::video_cameras(conn)? {
        let files: i64 = conn.query_row("SELECT files FROM cameras WHERE id=?1", [camera_id], |r| r.get(0))?;
        let Some((first, last)) = span(conn, camera_id)? else { continue };
        let rows = load_epochs(conn, camera_id)?;
        let days = comparable(load_days(conn, camera_id).unwrap_or_default()).0; // no frames table / no frames: no drift data
        let gaps = scene::gaps(&days);
        let rejects = rejected_days(conn, camera_id);
        for (i, e) in rows.iter().enumerate() {
            let start = if i == 0 { first.min(e.start_day) } else { e.start_day };
            let end = rows.get(i + 1).map(|n| n.start_day - 1).unwrap_or(last);
            let (active, clips, bytes) = range_stats(conn, camera_id, start, end)?;
            let (idx0, idx1) = (days.partition_point(|m| m.day < start), days.partition_point(|m| m.day <= end));
            let frames = idx1 - idx0;
            let zones: Vec<Value> = serde_json::from_str::<Value>(&e.zones).ok().and_then(|v| v.as_array().cloned()).unwrap_or_default();
            let kind = |k: &str| zones.iter().filter(|z| z["kind"] == k).count();
            // analysed = results of the motion stage exist for the epoch (a table that is missing counts as none)
            let analysed: i64 = conn.query_row("SELECT count(*) FROM motion WHERE epoch_id=?1", [e.id], |r| r.get(0)).unwrap_or(0);
            out.push(json!({
                "id": e.id, "camera": camera, "camera_id": camera_id, "idx": i, "start": start, "end": end, "span_days": end - start + 1, "active_days": active,
                "clips": clips, "bytes": bytes, "name": e.name, "role": e.role, "confirmed": e.confirmed || i == 0, "origin": e.origin,
                "zones": zones.len(), "plausible": kind("plausible"), "noise": kind("noise"), "inherited": e.inherited, "analysed": analysed,
                "importance": importance(clips, files), "share_clips": if files > 0 { clips as f64 / files as f64 } else { 0.0 },
                "drift": weakest_inside(&gaps, (idx0, idx1), &rejects), "frames": frames, "alarm": crate::alarm::summary(conn, e.id, None),
                "needs_zones": matches!(e.role.as_str(), "" | "garden" | "coop" | "trap" | "street" | "other"),
            }));
        }
    }
    out.sort_by(|a, b| b["clips"].as_i64().cmp(&a["clips"].as_i64()));
    Ok(json!({ "epochs": out }))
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
    // What the user really changes on an epoch whose content was copied from the previous one: his own
    // zones make it his epoch (nothing to check any more); another edit keeps it from being replaced by
    // a re-suggestion (it becomes a manual epoch).
    let old: (String, String, String, i64, i64, String, i64, String) = conn
        .query_row("SELECT name,role,note,no_cloud,cloud_ok,zones,inherited,origin FROM epochs WHERE id=?1", [epoch_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?, r.get(7)?)))
        .map_err(db_err)?;
    let changed_zones = e.zones.as_ref().is_some_and(|z| serde_json::from_str::<Value>(&zones_json(z)).ok() != serde_json::from_str::<Value>(&old.5).ok());
    let changed_other = e.name.as_ref().is_some_and(|v| v.trim().chars().take(80).collect::<String>() != old.0)
        || e.role.as_ref().is_some_and(|v| *v != old.1)
        || e.note.as_ref().is_some_and(|v| v.trim().chars().take(500).collect::<String>() != old.2)
        || e.no_cloud.is_some_and(|v| v != (old.3 != 0))
        || e.cloud_ok.is_some_and(|v| v != (old.4 != 0));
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
    if old.6 != 0 {
        if changed_zones {
            conn.execute("UPDATE epochs SET inherited=0 WHERE id=?1", [epoch_id]).map_err(db_err)?;
        } else if changed_other && old.7 == "auto" {
            conn.execute("UPDATE epochs SET origin='manual' WHERE id=?1", [epoch_id]).map_err(db_err)?;
        }
    }
    Ok(camera_id)
}

/// "The zones fit this epoch's frames": the copied zones are the user's now, nothing left to check.
pub fn zones_checked(conn: &Connection, epoch_id: i64) -> Result<i64, String> {
    let camera_id: i64 = conn.query_row("SELECT camera_id FROM epochs WHERE id=?1", [epoch_id], |r| r.get(0)).map_err(|_| "эпоха не найдена".to_string())?;
    conn.execute("UPDATE epochs SET inherited=0, updated=?2 WHERE id=?1", params![epoch_id, db::now()]).map_err(|e| e.to_string())?;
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

/// What a merge keeps. The previous epoch survives with its own id, role, name, note, zones, method and confirmation (the
/// boundary that stays is the one that was there). What it has not got, the removed epoch gives: a role, a name, a note
/// or zones the survivor lacks are copied over, and a ban on the cloud of either epoch stays. When both have a value and
/// they differ, the survivor's wins and the removed one's is named in the result (`lost`), so nothing is lost silently.
/// Returns (camera id, survivor id, what was taken over, what was dropped).
pub fn merge_keep(conn: &Connection, epoch_id: i64) -> Result<(i64, i64, Vec<&'static str>, Vec<&'static str>), String> {
    type Row = (i64, i64, String, String, String, String, String, i64);
    let read = |id: i64| -> Result<Row, String> {
        conn.query_row("SELECT camera_id,start_day,role,name,note,zones,origin,no_cloud FROM epochs WHERE id=?1", [id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?, r.get(7)?)))
            .map_err(|_| "эпоха не найдена".to_string())
    };
    let x = read(epoch_id)?;
    if x.6 == "first" {
        return Err("У первой эпохи нет границы с предыдущей".into());
    }
    let prev: i64 = conn
        .query_row("SELECT id FROM epochs WHERE camera_id=?1 AND start_day<?2 ORDER BY start_day DESC LIMIT 1", params![x.0, x.1], |r| r.get(0))
        .map_err(|_| "у границы нет предыдущей эпохи".to_string())?;
    let p = read(prev)?;
    let (mut took, mut lost) = (Vec::new(), Vec::new());
    let db_err = |e: rusqlite::Error| e.to_string();
    let now = db::now();
    let same = |a: &str, b: &str| a.trim() == b.trim();
    if p.2.is_empty() && !x.2.is_empty() {
        conn.execute("UPDATE epochs SET role=?2, updated=?3 WHERE id=?1", params![prev, x.2, now]).map_err(db_err)?;
        took.push("роль");
    } else if !x.2.is_empty() && !same(&p.2, &x.2) {
        lost.push("роль");
    }
    if p.3.is_empty() && !x.3.is_empty() {
        conn.execute("UPDATE epochs SET name=?2, updated=?3 WHERE id=?1", params![prev, x.3, now]).map_err(db_err)?;
        took.push("название");
    } else if !x.3.is_empty() && !same(&p.3, &x.3) {
        lost.push("название");
    }
    if p.4.is_empty() && !x.4.is_empty() {
        conn.execute("UPDATE epochs SET note=?2, updated=?3 WHERE id=?1", params![prev, x.4, now]).map_err(db_err)?;
        took.push("заметка");
    }
    let (pz, xz) = (p.5 == "[]" || p.5.is_empty(), x.5 == "[]" || x.5.is_empty());
    if pz && !xz {
        conn.execute("UPDATE epochs SET zones=?2, inherited=0, updated=?3 WHERE id=?1", params![prev, x.5, now]).map_err(db_err)?;
        took.push("зоны");
    } else if !pz && !xz && serde_json::from_str::<Value>(&p.5).ok() != serde_json::from_str::<Value>(&x.5).ok() {
        lost.push("зоны");
    }
    if x.7 != 0 {
        conn.execute("UPDATE epochs SET no_cloud=1, updated=?2 WHERE id=?1", params![prev, now]).map_err(db_err)?;
    }
    let cam = merge_into_previous(conn, epoch_id)?;
    Ok((cam, prev, took, lost))
}

/// Adds a boundary on `day` (a manual one, confirmed); the new epoch continues the previous one:
/// name, role, zones and settings are copied (zones are marked "to be checked").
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
    let id = insert_heir(conn, camera_id, day, "manual", true, None).map_err(|e| e.to_string())?;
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
               origin TEXT NOT NULL DEFAULT 'auto', score REAL, created INTEGER NOT NULL, updated INTEGER NOT NULL, method TEXT NOT NULL DEFAULT '{}', method_ver INTEGER NOT NULL DEFAULT 0, convert TEXT NOT NULL DEFAULT '{}', inherited INTEGER NOT NULL DEFAULT 0, UNIQUE (camera_id, start_day));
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

    const ZONES: &str = r#"[{"kind":"plausible","points":[[0.1,0.1],[0.9,0.1],[0.9,0.9]]}]"#;

    fn give_first_epoch_work(conn: &Connection) -> i64 {
        ensure_first(conn, 1).unwrap();
        conn.execute("UPDATE epochs SET name='двор у сарая', role='garden', zones=?1, convert='{\"enabled\":true}' WHERE start_day=100", [ZONES]).unwrap();
        conn.query_row("SELECT id FROM epochs WHERE start_day=100", [], |r| r.get(0)).unwrap()
    }

    #[test]
    fn a_new_boundary_continues_the_epoch_it_cuts_with_name_role_and_zones() {
        let conn = mem();
        give_first_epoch_work(&conn);
        let id = split(&conn, 1, 150).unwrap();
        let e = load_epochs(&conn, 1).unwrap().into_iter().find(|e| e.id == id).unwrap();
        assert_eq!((e.name.as_str(), e.role.as_str()), ("двор у сарая", "garden"), "the same place keeps its name and role");
        assert_eq!(e.zones, ZONES, "zones are carried over, not lost");
        assert_eq!(e.convert, "{\"enabled\":true}", "re-encode quality too");
        assert!(e.inherited && e.confirmed && e.origin == "manual");
        // a third part continues the SECOND one (the closest earlier epoch), not the first
        update(&conn, id, Edit { name: Some("ракурс B".into()), role: None, note: None, no_cloud: None, cloud_ok: None, zones: None }).unwrap();
        let id3 = split(&conn, 1, 180).unwrap();
        let e3 = load_epochs(&conn, 1).unwrap().into_iter().find(|e| e.id == id3).unwrap();
        assert_eq!(e3.name, "ракурс B");
    }

    #[test]
    fn a_suggestion_that_only_copies_is_replaced_by_the_next_one_but_user_work_stays() {
        let conn = mem();
        give_first_epoch_work(&conn);
        // a suggested boundary the way `regenerate` makes it
        let a = insert_heir(&conn, 1, 120, "auto", false, Some(0.3)).unwrap();
        let b = insert_heir(&conn, 1, 160, "auto", false, Some(0.2)).unwrap();
        let rows = load_epochs(&conn, 1).unwrap();
        assert!(rows.iter().filter(|r| r.id == a || r.id == b).all(|r| r.inherited && r.zones == ZONES && !r.touched()), "copied content is not user work");
        // the user draws his own zones on the second one: it is his now and survives
        let own = parse_zones(&json!([{ "kind": "noise", "points": [[0, 0], [1, 0], [1, 1]] }])).unwrap();
        update(&conn, b, Edit { name: None, role: None, note: None, no_cloud: None, cloud_ok: None, zones: Some(own) }).unwrap();
        let rows = load_epochs(&conn, 1).unwrap();
        let rb = rows.iter().find(|r| r.id == b).unwrap();
        assert!(!rb.inherited && rb.touched(), "own zones: protected from a re-suggestion");
        // saving the epoch screen without changing anything does not count as a review
        let ra = rows.iter().find(|r| r.id == a).unwrap();
        update(&conn, a, Edit { name: Some(ra.name.clone()), role: Some(ra.role.clone()), note: Some(ra.note.clone()), no_cloud: Some(false), cloud_ok: Some(false), zones: parse_zones(&serde_json::from_str::<Value>(&ra.zones).unwrap()).ok() }).unwrap();
        let ra = load_epochs(&conn, 1).unwrap().into_iter().find(|r| r.id == a).unwrap();
        assert!(ra.inherited && ra.origin == "auto", "an unchanged save leaves a copied epoch as it was");
        // a renamed copy is taken over by the user: it becomes manual and is kept
        update(&conn, a, Edit { name: Some("после уборки".into()), role: None, note: None, no_cloud: None, cloud_ok: None, zones: None }).unwrap();
        let ra = load_epochs(&conn, 1).unwrap().into_iter().find(|r| r.id == a).unwrap();
        assert_eq!(ra.origin, "manual");
        zones_checked(&conn, a).unwrap();
        assert!(!load_epochs(&conn, 1).unwrap().into_iter().find(|r| r.id == a).unwrap().inherited);
    }

    #[test]
    fn the_worklist_gives_length_clips_and_zone_state_of_every_epoch() {
        let conn = mem();
        give_first_epoch_work(&conn);
        split(&conn, 1, 150).unwrap();
        let w = worklist(&conn).unwrap();
        let list = w["epochs"].as_array().unwrap();
        assert_eq!(list.len(), 2);
        let second = list.iter().find(|e| e["start"] == 150).unwrap();
        assert_eq!((second["span_days"].as_i64(), second["active_days"].as_i64(), second["clips"].as_i64()), (Some(50), Some(50), Some(250)), "days 150..199, 5 clips a day");
        assert_eq!((second["zones"].as_i64(), second["plausible"].as_i64(), second["inherited"].as_bool()), (Some(1), Some(1), Some(true)));
        assert_eq!(second["analysed"], 0, "no motion table: nothing analysed, no error");
        assert!(second["drift"].is_null(), "no frames: nothing to say about the scene");
        assert_eq!(list[0]["clips"].as_i64(), Some(250), "biggest first (ties keep the order)");
    }

    #[test]
    fn the_weakest_spot_inside_an_epoch_points_at_a_moved_camera() {
        // 40 gaps, one per frame; most look alike (0.9), one deep dip at frame 20 (a moved camera)
        let g = |idx: usize, across: f32| scene::Gap { idx, day: 100 + idx as i64, prev_day: 99 + idx as i64, adj: across, across, within: 0.95 };
        let gaps: Vec<scene::Gap> = (1..40).map(|i| g(i, if i == 20 { 0.30 } else { 0.9 })).collect();
        let w = weakest_inside(&gaps, (0, 40), &[]);
        assert_eq!((w["day"].as_i64(), w["across"].as_f64(), w["rejected"].as_bool()), (Some(120), Some(0.3), Some(false)));
        assert_eq!(weakest_inside(&gaps, (0, 40), &[118])["rejected"], true, "a boundary the user removed earlier (within 3 days) is reported as such");
        // a dip within the window of the epoch's start or end belongs to the neighbouring epoch's boundary
        assert!(weakest_inside(&gaps, (19, 40), &[]).is_null(), "idx 20 is within 3 frames of the epoch's first frame 19");
        assert!(weakest_inside(&gaps, (0, 22), &[]).is_null(), "and within 3 frames of its end");
        assert!(weakest_inside(&gaps, (30, 40), &[]).is_null(), "outside the epoch");
        // an even camera has no weak spot, and too few frames say nothing
        let flat: Vec<scene::Gap> = (1..40).map(|i| g(i, 0.9)).collect();
        assert!(weakest_inside(&flat, (0, 40), &[]).is_null());
        assert!(weakest_inside(&[], (0, 0), &[]).is_null());
    }

    #[test]
    fn importance_follows_the_share_of_the_cameras_clips() {
        assert_eq!(importance(34_617, 50_668), "high");
        assert_eq!(importance(5_000, 400_000), "mid", "3000 clips are enough even for a small share");
        assert_eq!(importance(1_300, 5_000), "mid", "a big share of a small camera");
        assert_eq!(importance(500, 5_000), "low", "a few hundred clips are not worth exact zones");
        assert_eq!(importance(9_000, 30_000), "high");
        assert_eq!(importance(40, 50_668), "low");
        assert_eq!(importance(0, 0), "low");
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
    fn clips_of_rooms_and_the_nursery_never_go_to_cloud() {
        assert!(!cloud_allowed("nursery", false, true), "clips of a nursery never go");
        assert_eq!(cloud_policy_name("nursery", false, false), "empty_only");
        assert_eq!(cloud_policy_name("room", false, false), "empty_only");
        assert_eq!(cloud_policy_name("garden", false, false), "allow");
        assert_eq!(cloud_policy_name("garden", true, false), "deny");
        assert!(!cloud_allowed("garden", true, false));
        assert!(cloud_allowed("garden", false, false));
        assert!(!cloud_allowed("room", false, false), "clips of rooms never go");
        assert!(!cloud_allowed("room", false, true), "not even with the old consent flag");
        assert!(!cloud_allowed("street", false, false), "the street needs consent");
        assert!(cloud_allowed("street", false, true));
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
