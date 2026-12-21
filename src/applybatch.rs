//! "Разобрать ответы Claude": the answers of Claude Code (`result.json` of the `boundaries` and `epochs` packages) as one
//! feed of cards, and the batch that applies the ones the user looked at.
//!
//! Rules:
//! * nothing is applied by itself. A card is applied only when the user marked it (✓) **and had looked at it** (`viewed`): the
//!   server refuses an item that was never opened, whatever the button said. A card preselected by the app is only a hint;
//! * before a batch that changes anything the app writes a `pre-apply` copy (`backup.rs`); if that fails, nothing is applied;
//! * the changes are made one camera at a time, in one transaction per camera: merges (the previous epoch survives and takes
//!   over what it lacks, `profiles::merge_keep`), then moves of dates, then roles and names, then zones. A merged boundary is
//!   remembered in `epoch_rejects` so it is not suggested again. Zones are a **version of the method** (`origin = zones`, the note
//!   says whose) with a pending re-run record; the re-run itself starts only when the user agrees;
//! * a batch can be taken back from its copy (`rollback`), the epochs only: the index, the motion and the detector stay; the
//!   epochs that were removed or moved come back under their old ids, so the results computed for them are valid again;
//! * every answer of the user (accepted, changed, rejected, skipped) is written to `claude_decisions`: the statistics that will say
//!   whether confident answers deserve trust. There is no "trust Claude automatically" here.

use crate::boundaries::{self, BRow};
use crate::config::Config;
use crate::exchange::{self, day_iso, dir_of, read_json};
use crate::{alarm, backup, db, learn, method, profiles};
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::path::Path;

/// From this confidence a card whose proposal the measure supports is preselected.
pub const SURE: f64 = 0.7;
const MAX_ITEMS: usize = 300;
const MAX_DECIDED_SHOWN: usize = 40;

fn e2s(e: rusqlite::Error) -> String {
    e.to_string()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Kind {
    Boundary,
    Epoch,
}

impl Kind {
    fn name(self) -> &'static str {
        match self {
            Kind::Boundary => "boundary",
            Kind::Epoch => "epoch",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mark {
    Accept,
    Reject,
    Skip,
}

/// One thing the user decided about on the screen.
#[derive(Clone, Debug)]
pub struct Req {
    pub package: String,
    pub kind: Kind,
    /// The epoch id of the proposal (for a boundary: the epoch that starts at it).
    pub id: i64,
    pub mark: Mark,
    /// The card was opened or marked by the user.
    pub viewed: bool,
    /// The user chose another action than Claude's (`keep` or `merge`); empty = Claude's.
    pub action: Option<String>,
}

impl Req {
    pub fn from_json(v: &Value) -> Result<Req, String> {
        let kind = match v["kind"].as_str() {
            Some("boundary") => Kind::Boundary,
            Some("epoch") => Kind::Epoch,
            _ => return Err("kind: boundary или epoch".into()),
        };
        let mark = match v["mark"].as_str() {
            Some("accept") => Mark::Accept,
            Some("reject") => Mark::Reject,
            Some("skip") => Mark::Skip,
            _ => return Err("mark: accept, reject или skip".into()),
        };
        Ok(Req {
            package: v["package"].as_str().ok_or("нет имени пакета")?.to_string(),
            kind,
            id: v["id"].as_i64().ok_or("нет id")?,
            mark,
            viewed: v["viewed"].as_bool().unwrap_or(false),
            action: v["action"].as_str().filter(|a| !a.is_empty()).map(str::to_string),
        })
    }

    fn key(&self) -> String {
        format!("{}:{}:{}", self.kind.name(), self.package, self.id)
    }
}

// ---------------------------------------------------------------- the hand-made numbers

/// The numbers the screen shows before and after a batch: epochs (the budget is about 30), zones, confirmed boundaries, roles,
/// and how the share of alarms of the epochs with zones is spread over the lights.
pub fn epoch_stats(conn: &Connection) -> Value {
    let rows: Vec<(i64, String, String, i64, String)> = conn
        .prepare("SELECT id, role, zones, confirmed, origin FROM epochs")
        .and_then(|mut st| st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)))?.collect::<Result<_, _>>())
        .unwrap_or_default();
    let (mut zones_total, mut with_zones, mut confirmed, mut roles) = (0usize, 0usize, 0usize, 0usize);
    let mut lights: HashMap<String, usize> = HashMap::new();
    for (id, role, zones, conf, origin) in &rows {
        let n = serde_json::from_str::<Value>(zones).ok().and_then(|v| v.as_array().map(Vec::len)).unwrap_or(0);
        zones_total += n;
        if n > 0 {
            with_zones += 1;
            let l = alarm::summary(conn, *id, None)["light"].as_str().unwrap_or("none").to_string();
            *lights.entry(l).or_default() += 1;
        }
        if *conf != 0 && origin != "first" {
            confirmed += 1;
        }
        if !role.is_empty() {
            roles += 1;
        }
    }
    json!({ "epochs": rows.len(), "zones": zones_total, "with_zones": with_zones, "confirmed": confirmed, "roles": roles, "alarm": lights })
}

// ---------------------------------------------------------------- decisions

fn record(conn: &Connection, batch: Option<i64>, package: &str, kind: Kind, item: i64, proposed: &str, outcome: &str, cause: &str, confidence: Option<f64>) -> Result<(), String> {
    conn.execute(
        "INSERT INTO claude_decisions(at,batch_id,package,kind,item,proposed,outcome,cause,confidence) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9)",
        params![db::now(), batch, package, kind.name(), item, proposed, outcome, cause, confidence],
    )
    .map_err(e2s)?;
    Ok(())
}

/// The latest answer of the user about a proposal: `accepted`, `changed`, `rejected`, `skipped` (`None` = never).
fn decided(conn: &Connection, package: &str, kind: Kind, item: i64) -> Option<String> {
    conn.query_row("SELECT outcome FROM claude_decisions WHERE package=?1 AND kind=?2 AND item=?3 ORDER BY id DESC LIMIT 1", params![package, kind.name(), item], |r| r.get(0)).optional().ok().flatten()
}

/// What the user decided so far, as the card state: `new`, `skipped`, `accepted`, `rejected`.
fn state_of(outcome: Option<&str>) -> &'static str {
    match outcome {
        Some("accepted" | "changed") => "accepted",
        Some("rejected") => "rejected",
        Some("skipped") => "skipped",
        _ => "new",
    }
}

/// How the decisions of the user went: per outcome, per cause and per band of confidence.
pub fn stats(conn: &Connection) -> Value {
    let rows: Vec<(String, String, String, Option<f64>)> = conn
        .prepare("SELECT outcome, cause, kind, confidence FROM claude_decisions")
        .and_then(|mut st| st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?.collect::<Result<_, _>>())
        .unwrap_or_default();
    let idx = |o: &str| match o {
        "accepted" => 0,
        "changed" => 1,
        "rejected" => 2,
        _ => 3,
    };
    let mut total = [0usize; 4];
    let mut by_cause: HashMap<String, [usize; 4]> = HashMap::new();
    let bands = ["меньше 50 %", "50–69 %", "70–89 %", "90 % и выше", "без оценки"];
    let mut by_band = [[0usize; 4]; 5];
    for (outcome, cause, kind, conf) in &rows {
        let i = idx(outcome);
        total[i] += 1;
        let c = if cause.is_empty() { if kind == "epoch" { "answer".to_string() } else { "unclear".to_string() } } else { cause.clone() };
        by_cause.entry(c).or_default()[i] += 1;
        let b = match conf {
            None => 4,
            Some(c) if *c < 0.5 => 0,
            Some(c) if *c < 0.7 => 1,
            Some(c) if *c < 0.9 => 2,
            Some(_) => 3,
        };
        by_band[b][i] += 1;
    }
    let row = |name: &str, a: &[usize; 4]| json!({ "name": name, "accepted": a[0], "changed": a[1], "rejected": a[2], "skipped": a[3] });
    let mut causes: Vec<_> = by_cause.iter().collect();
    causes.sort_by_key(|(k, v)| (std::cmp::Reverse(v.iter().sum::<usize>()), (*k).clone()));
    json!({
        "total": row("все", &total),
        "by_cause": causes.into_iter().map(|(k, v)| row(k, v)).collect::<Vec<_>>(),
        "by_confidence": bands.iter().zip(by_band.iter()).filter(|(_, a)| a.iter().sum::<usize>() > 0).map(|(n, a)| row(n, a)).collect::<Vec<_>>(),
    })
}

// ---------------------------------------------------------------- the feed

fn camera_name(conn: &Connection, id: i64) -> String {
    conn.query_row("SELECT name FROM cameras WHERE id=?1", [id], |r| r.get(0)).unwrap_or_else(|_| "камера".into())
}

/// Should the card come ticked? Only when the measure supports Claude's word. A kept boundary where the measure says the view
/// moved stays unticked (the zones have to be drawn again: look first); a move of a date is never ticked.
pub fn preselect_boundary(action: &str, confidence: f64, shift_kind: Option<&str>) -> bool {
    match action {
        "keep" => confidence >= SURE && shift_kind != Some("moved"),
        "merge" => confidence >= SURE && matches!(shift_kind, Some("nudge" | "same")),
        _ => false,
    }
}

fn input_boundary(input: &Value, id: i64) -> Value {
    for c in input["cameras"].as_array().into_iter().flatten() {
        for b in c["boundaries"].as_array().into_iter().flatten() {
            if b["id"].as_i64() == Some(id) {
                return b.clone();
            }
        }
    }
    Value::Null
}

fn pic_name(dir: &Path, name: &str) -> Option<String> {
    dir.join("frames").join(name).is_file().then(|| name.to_string())
}

fn boundary_cards(conn: &Connection, cfg: &Config, pkg: &str, seen: &mut HashSet<(Kind, i64)>, out: &mut Vec<Value>) -> Result<(), String> {
    let dir = dir_of(cfg, pkg)?;
    let Some(result) = read_json(&dir.join("result.json")) else { return Ok(()) };
    let input = read_json(&dir.join("input.json")).unwrap_or(Value::Null);
    let sent = boundaries::sent_of(&dir);
    let cams = boundaries::cams_of(&dir);
    let old = boundaries::decisions(&dir);
    let (parsed, _) = boundaries::parse_result(&result, &sent);
    for a in parsed.rows {
        let Some((label, day, lo, hi)) = sent.boundaries.get(&a.id).cloned() else { continue };
        if !seen.insert((Kind::Boundary, a.id)) {
            continue; // a newer package (the second round) already speaks about this boundary
        }
        let Some(&cid) = cams.get(&label) else { continue };
        let mut outcome = decided(conn, pkg, Kind::Boundary, a.id);
        if outcome.is_none() {
            // the old buttons of the answer screen decide too
            outcome = match old.get(a.id.to_string()).and_then(|d| d["state"].as_str()) {
                Some("accepted") => Some("accepted".to_string()),
                Some("rejected") => Some("rejected".to_string()),
                _ => None,
            };
        }
        let state = state_of(outcome.as_deref());
        let current: Option<i64> = conn.query_row("SELECT start_day FROM epochs WHERE id=?1 AND camera_id=?2", params![a.id, cid], |r| r.get(0)).ok();
        if state == "new" && current != Some(day) {
            continue; // the boundary is not where it was when the package was made
        }
        let b = input_boundary(&input, a.id);
        let shift_kind = b["shift"]["kind"].as_str().map(str::to_string);
        let cause_text = boundaries::CAUSES.iter().find(|c| c.0 == a.cause).map(|c| c.1);
        out.push(json!({
            "key": format!("boundary:{pkg}:{}", a.id), "kind": "boundary", "package": pkg, "id": a.id, "camera_id": cid, "camera": camera_name(conn, cid), "day": day, "date": day_iso(day),
            "action": a.action, "move_to": a.move_to.map(day_iso), "cause": a.cause, "cause_text": cause_text, "confidence": a.confidence, "note": a.note,
            "shift": b["shift"], "similarity": b["similarity"], "before": b["before"], "after": b["after"], "epoch_before": b["epoch_before"], "epoch_after": b["epoch_after"],
            "move_window": [day_iso(lo), day_iso(hi)],
            "pics": { "before": pic_name(&dir, &format!("b{}_before.jpg", a.id)), "after": pic_name(&dir, &format!("b{}_after.jpg", a.id)), "ghost": pic_name(&dir, &format!("b{}_ghost.jpg", a.id)) },
            "preselect": state == "new" && preselect_boundary(&a.action, a.confidence, shift_kind.as_deref()),
            "state": state,
        }));
    }
    Ok(())
}

/// The epoch's own fields against an answer: nothing to apply when the answer says what the epoch already is.
fn same_as_epoch(conn: &Connection, a: &exchange::Answer) -> bool {
    let row: Option<(String, String, String)> = conn.query_row("SELECT role,name,zones FROM epochs WHERE id=?1", [a.id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).optional().ok().flatten();
    let Some((role, name, zones)) = row else { return false };
    let zones_same = a.zones.as_array().is_none_or(Vec::is_empty) || serde_json::from_str::<Value>(&zones).ok().as_ref() == Some(&a.zones);
    (a.role.is_empty() || a.role == role) && (a.name.is_empty() || a.name == name) && zones_same
}

fn epoch_cards(conn: &Connection, cfg: &Config, pkg: &str, seen: &mut HashSet<(Kind, i64)>, out: &mut Vec<Value>) -> Result<(), String> {
    let dir = dir_of(cfg, pkg)?;
    let Some(result) = read_json(&dir.join("result.json")) else { return Ok(()) };
    let (rows, _) = exchange::parse_result(&result, &exchange::sent_ids(&dir));
    for a in rows {
        if !seen.insert((Kind::Epoch, a.id)) {
            continue;
        }
        let Some((cid, start, role, name, zones)): Option<(i64, i64, String, String, String)> =
            conn.query_row("SELECT camera_id,start_day,role,name,zones FROM epochs WHERE id=?1", [a.id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))).ok()
        else {
            continue;
        };
        let outcome = decided(conn, pkg, Kind::Epoch, a.id);
        let state = state_of(outcome.as_deref());
        if state == "new" && same_as_epoch(conn, &a) {
            continue; // nothing to decide: the epoch is already as the answer says
        }
        let zones_now: Value = serde_json::from_str(&zones).unwrap_or(json!([]));
        let has_zones = a.zones.as_array().is_some_and(|z| !z.is_empty());
        let (before, after) = (alarm::summary(conn, a.id, None), if has_zones { alarm::summary(conn, a.id, Some(&a.zones.to_string())) } else { Value::Null });
        let light = after["light"].as_str().unwrap_or("none");
        let red = matches!(light, "red" | "bad");
        let bg = ["e{}_bg.jpg", "e{}_2.jpg", "e{}_1.jpg"].iter().find_map(|t| pic_name(&dir, &t.replace("{}", &a.id.to_string())));
        out.push(json!({
            "key": format!("epoch:{pkg}:{}", a.id), "kind": "epoch", "package": pkg, "id": a.id, "camera_id": cid, "camera": camera_name(conn, cid), "day": start, "date": day_iso(start),
            "role": a.role, "name": a.name, "note": a.note, "zones": a.zones, "expected_alarm": a.expected_alarm,
            "current": { "role": role, "name": name, "zones": zones_now },
            "alarm_before": before, "alarm_after": after, "bg": bg,
            "warn": if red { Some(format!("после этих зон срабатывает {} клипов: {}", after["share"].as_f64().map(|s| format!("{:.0} %", s * 100.0)).unwrap_or_default(), after["text"].as_str().unwrap_or(""))) } else { None },
            // an answer with a role and zones that do not make the alarms worse; an answer that only names the place
            "preselect": state == "new" && !a.role.is_empty() && !red,
            "state": state,
        }));
    }
    Ok(())
}

/// Frames Claude asked for in the second round: only where no package answers the request yet.
fn need_banner(conn: &Connection, cfg: &Config, pkgs: &[Value]) -> Vec<Value> {
    let mut out = Vec::new();
    for p in pkgs {
        let (Some(id), Some("boundaries")) = (p["id"].as_str(), p["kind"].as_str()) else { continue };
        if p["state"] == "waiting" || pkgs.iter().any(|c| c["parent"].as_str() == Some(id)) {
            continue;
        }
        let Ok(need) = boundaries::need_of(cfg, id) else { continue };
        let dates: usize = need.iter().map(|n| n.1.len()).sum();
        if dates == 0 {
            continue;
        }
        let names: HashMap<String, i64> = boundaries::cams_of(&dir_of(cfg, id).unwrap_or_default());
        let cams: Vec<String> = need.iter().map(|n| names.get(&n.0).map(|c| camera_name(conn, *c)).unwrap_or_else(|| n.0.clone())).collect();
        out.push(json!({ "package": id, "dates": dates, "cameras": cams }));
    }
    out
}

/// Answers that cannot be read: a `result.json` that is not JSON, or one without a single usable record. The screen names
/// them instead of showing an empty feed that looks like "nothing came".
fn problems(cfg: &Config, pkgs: &[Value]) -> Vec<Value> {
    let mut out = Vec::new();
    for p in pkgs {
        let (Some(id), Some(kind)) = (p["id"].as_str(), p["kind"].as_str()) else { continue };
        if p["state"] == "waiting" || !matches!(kind, "boundaries" | "epochs") {
            continue;
        }
        let Ok(dir) = dir_of(cfg, id) else { continue };
        if !dir.join("result.json").is_file() {
            continue;
        }
        let why = match read_json(&dir.join("result.json")) {
            None => Some("result.json не читается как JSON (или он слишком большой)".to_string()),
            Some(result) => {
                let n = if kind == "boundaries" { boundaries::parse_result(&result, &boundaries::sent_of(&dir)).0.rows.len() } else { exchange::parse_result(&result, &exchange::sent_ids(&dir)).0.len() };
                (n == 0).then(|| "в ответе нет ни одной записи, которую можно разобрать (проверьте id и поля)".to_string())
            }
        };
        if let Some(why) = why {
            out.push(json!({ "package": id, "kind": kind, "why": why }));
        }
    }
    out
}

/// The last batch (the one that may be taken back) and the list of the latest ones.
fn batch_json(r: &rusqlite::Row) -> rusqlite::Result<Value> {
    Ok(json!({
        "id": r.get::<_, i64>(0)?, "at": r.get::<_, i64>(1)?, "backup": r.get::<_, String>(2)?, "state": r.get::<_, String>(3)?,
        "summary": serde_json::from_str::<Value>(&r.get::<_, String>(4)?).unwrap_or(Value::Null),
        "before": serde_json::from_str::<Value>(&r.get::<_, String>(5)?).unwrap_or(Value::Null),
        "after": serde_json::from_str::<Value>(&r.get::<_, String>(6)?).unwrap_or(Value::Null),
        "rolled_at": r.get::<_, Option<i64>>(7)?,
    }))
}

fn batches(conn: &Connection, limit: usize) -> Vec<Value> {
    let Ok(mut st) = conn.prepare("SELECT id, at, backup, state, summary, stats_before, stats_after, rolled_at FROM apply_batches ORDER BY id DESC LIMIT ?1") else { return Vec::new() };
    let rows = st.query_map([limit as i64], batch_json).map(|r| r.flatten().collect::<Vec<_>>()).unwrap_or_default();
    rows
}

/// Cards of every answered package, grouped by camera and ordered by time, newest package first for the same proposal.
pub fn feed(conn: &Connection, cfg: &Config) -> Result<Value, String> {
    let pkgs = exchange::list(cfg);
    let mut seen = HashSet::new();
    let mut cards = Vec::new();
    for p in &pkgs {
        let (Some(id), Some(kind)) = (p["id"].as_str(), p["kind"].as_str()) else { continue };
        if p["state"] == "waiting" {
            continue;
        }
        match kind {
            "boundaries" => boundary_cards(conn, cfg, id, &mut seen, &mut cards)?,
            "epochs" => epoch_cards(conn, cfg, id, &mut seen, &mut cards)?,
            _ => {}
        }
    }
    // decided cards stay at the bottom, the latest ones only
    let (mut open, mut done): (Vec<Value>, Vec<Value>) = cards.into_iter().partition(|c| matches!(c["state"].as_str(), Some("new" | "skipped")));
    let order = |a: &Value, b: &Value| (a["camera"].as_str(), a["day"].as_i64(), a["kind"].as_str()).cmp(&(b["camera"].as_str(), b["day"].as_i64(), b["kind"].as_str()));
    open.sort_by(order);
    done.sort_by(order);
    done.truncate(MAX_DECIDED_SHOWN);
    let list = batches(conn, 5);
    let last = list.iter().find(|b| b["state"] == "applied").cloned();
    Ok(json!({
        "cards": open, "decided": done, "need": need_banner(conn, cfg, &pkgs), "problems": problems(cfg, &pkgs),
        "now": epoch_stats(conn), "last_batch": last, "batches": list, "stats": stats(conn),
    }))
}

// ---------------------------------------------------------------- applying

struct PlanB {
    package: String,
    row: BRow,
    claude_action: String,
    cid: i64,
    day: i64,
    mark: Mark,
}

struct PlanE {
    package: String,
    ans: exchange::Answer,
    cid: i64,
    mark: Mark,
}

enum Planned {
    B(PlanB),
    E(PlanE),
}

/// Checks one request against the package as it is on the disk now and against the epochs as they are now.
fn resolve(conn: &Connection, cfg: &Config, r: &Req) -> Result<Planned, String> {
    if r.mark == Mark::Accept && !r.viewed {
        return Err("карточку ни разу не открывали: принять её нельзя".into());
    }
    let dir = dir_of(cfg, &r.package)?;
    match exchange::kind_of(cfg, &r.package).as_deref() {
        Some("boundaries") if r.kind == Kind::Boundary => {}
        Some("epochs") if r.kind == Kind::Epoch => {}
        _ => return Err("такого предложения нет в этом пакете".into()),
    }
    let result = read_json(&dir.join("result.json")).ok_or("ответа (result.json) нет")?;
    if matches!(decided(conn, &r.package, r.kind, r.id).as_deref(), Some("accepted" | "changed" | "rejected")) {
        return Err("по этой карточке решение уже принято".into());
    }
    match r.kind {
        Kind::Boundary => {
            let sent = boundaries::sent_of(&dir);
            let (parsed, _) = boundaries::parse_result(&result, &sent);
            let mut row = parsed.rows.into_iter().find(|x| x.id == r.id).ok_or("такой границы нет в принятом ответе (чужой номер или строка отброшена)")?;
            let (label, day, ..) = sent.boundaries.get(&r.id).cloned().ok_or("такой границы не было в пакете")?;
            let cid = *boundaries::cams_of(&dir).get(&label).ok_or("камера пакета не найдена")?;
            let now: Option<i64> = conn.query_row("SELECT start_day FROM epochs WHERE id=?1 AND camera_id=?2", params![r.id, cid], |x| x.get(0)).ok();
            if r.mark == Mark::Accept && now != Some(day) {
                return Err("граница уже изменилась или убрана после подготовки пакета".into());
            }
            let claude_action = row.action.clone();
            if let Some(a) = &r.action {
                // the user may choose to keep a boundary Claude wants to remove, or the other way round; a date comes from Claude only
                if !(a == "keep" || a == "merge" || *a == claude_action) {
                    return Err(format!("действие «{a}» выбрать нельзя"));
                }
                if r.mark == Mark::Accept && a != &claude_action {
                    row.action = a.clone();
                    row.move_to = None;
                }
            }
            Ok(Planned::B(PlanB { package: r.package.clone(), row, claude_action, cid, day, mark: r.mark }))
        }
        Kind::Epoch => {
            let (rows, _) = exchange::parse_result(&result, &exchange::sent_ids(&dir));
            let ans = rows.into_iter().find(|x| x.id == r.id).ok_or("такой эпохи нет в принятом ответе (чужой номер или строка отброшена)")?;
            let cid: i64 = conn.query_row("SELECT camera_id FROM epochs WHERE id=?1", [r.id], |x| x.get(0)).map_err(|_| "эпоха уже не существует")?;
            Ok(Planned::E(PlanE { package: r.package.clone(), ans, cid, mark: r.mark }))
        }
    }
}

/// Work inside a transaction that may fail without undoing the rest: a savepoint per item.
fn item<T>(conn: &Connection, f: impl FnOnce() -> Result<T, String>) -> Result<T, String> {
    conn.execute_batch("SAVEPOINT item").map_err(e2s)?;
    match f() {
        Ok(v) => {
            conn.execute_batch("RELEASE item").map_err(e2s)?;
            Ok(v)
        }
        Err(e) => {
            let _ = conn.execute_batch("ROLLBACK TO item; RELEASE item");
            Err(e)
        }
    }
}

#[derive(Default)]
struct Done {
    merged: Vec<(i64, i64, i64)>,
    moved: Vec<(i64, i64, i64, i64)>,
    kept: usize,
    role_epochs: Vec<i64>,
    zone_epochs: Vec<i64>,
    warnings: Vec<String>,
    /// (key, why): accepted items that could not be applied.
    failed: Vec<(String, String)>,
    /// keys of the accepted items that were applied.
    ok: HashSet<String>,
    touched: HashSet<i64>,
}

fn label(conn: &Connection, id: i64) -> String {
    let row: Option<(i64, i64)> = conn.query_row("SELECT camera_id,start_day FROM epochs WHERE id=?1", [id], |r| Ok((r.get(0)?, r.get(1)?))).ok();
    row.map(|(c, d)| format!("{}, эпоха с {}", camera_name(conn, c), day_iso(d))).unwrap_or_else(|| format!("эпоха {id}"))
}

fn apply_boundary(conn: &Connection, cfg: &Config, p: &PlanB, d: &mut Done) -> Result<(), String> {
    match p.row.action.as_str() {
        "merge" => {
            let name = label(conn, p.row.id);
            let (_, survivor, took, lost) = profiles::merge_keep(conn, p.row.id)?;
            if took.contains(&"зоны") {
                // the zones came over from the removed epoch: a version of the survivor's method, like any zone change
                let _ = method::note_zones(conn, survivor, "[]", cfg.ai.min_conf)?;
            }
            if !lost.is_empty() {
                d.warnings.push(format!("{name}: при склейке у оставшейся эпохи сохранены её {}; у убранной было другое", lost.join(", ")));
            }
            d.merged.push((p.row.id, p.cid, p.day));
        }
        "move" => {
            let to = p.row.move_to.ok_or("в ответе нет даты")?;
            profiles::move_start(conn, p.row.id, to)?;
            d.moved.push((p.row.id, p.cid, p.day, to));
        }
        _ => d.kept += 1,
    }
    conn.execute("DELETE FROM boundary_drafts WHERE camera_id=?1 AND boundary_day=?2", params![p.cid, p.day]).map_err(e2s)?;
    Ok(())
}

fn apply_epoch(conn: &Connection, cfg: &Config, p: &PlanE, d: &mut Done) -> Result<(), String> {
    let id = p.ans.id;
    let exists: i64 = conn.query_row("SELECT count(*) FROM epochs WHERE id=?1", [id], |r| r.get(0)).map_err(e2s)?;
    if exists == 0 {
        return Err("эпоха склеена с предыдущей раньше в этой же пачке".into());
    }
    let (role_now, name_now): (String, String) = conn.query_row("SELECT role,name FROM epochs WHERE id=?1", [id], |r| Ok((r.get(0)?, r.get(1)?))).map_err(e2s)?;
    let want_role = (!p.ans.role.is_empty() && p.ans.role != role_now).then(|| p.ans.role.clone());
    let want_name = (!p.ans.name.is_empty() && p.ans.name != name_now).then(|| p.ans.name.clone());
    if want_role.is_some() || want_name.is_some() {
        profiles::update(conn, id, profiles::Edit { name: want_name, role: want_role, note: None, no_cloud: None, cloud_ok: None, zones: None })?;
        d.role_epochs.push(id);
    }
    if p.ans.zones.as_array().is_some_and(|z| !z.is_empty()) {
        if let Some(ver) = learn::zones_version(conn, cfg, id, &p.ans.zones.to_string(), "от Claude Code")? {
            conn.execute("UPDATE epochs SET inherited=0 WHERE id=?1", [id]).map_err(e2s)?;
            d.zone_epochs.push(id);
            let a = alarm::summary(conn, id, None);
            if matches!(a["light"].as_str(), Some("red" | "bad")) {
                d.warnings.push(format!("{}: зоны применены (версия {ver}), но срабатывает {:.0} % клипов: {}. Сузьте зону до дорожки", label(conn, id), a["share"].as_f64().unwrap_or(0.0) * 100.0, a["text"].as_str().unwrap_or("")));
            }
        }
    }
    profiles::clear_draft(conn, id);
    Ok(())
}

fn apply_camera(conn: &Connection, cfg: &Config, cid: i64, bs: &[&PlanB], es: &[&PlanE], d: &mut Done) {
    let fail_all = |d: &mut Done, why: String, bs: &[&PlanB], es: &[&PlanE]| {
        for b in bs {
            d.failed.push((format!("boundary:{}:{}", b.package, b.row.id), why.clone()));
        }
        for e in es {
            d.failed.push((format!("epoch:{}:{}", e.package, e.ans.id), why.clone()));
        }
    };
    if let Err(e) = conn.execute_batch("BEGIN IMMEDIATE") {
        return fail_all(d, e.to_string(), bs, es);
    }
    let mut mine = Done::default();
    // merges first, then the moves of dates (both in time order), then roles and names and zones
    let mut order: Vec<&&PlanB> = bs.iter().collect();
    order.sort_by_key(|b| (match b.row.action.as_str() { "merge" => 0, "move" => 1, _ => 2 }, b.day));
    for b in order {
        let key = format!("boundary:{}:{}", b.package, b.row.id);
        match item(conn, || {
            let mut one = Done::default();
            apply_boundary(conn, cfg, b, &mut one)?;
            Ok(one)
        }) {
            Ok(one) => {
                mine.merged.extend(one.merged);
                mine.moved.extend(one.moved);
                mine.kept += one.kept;
                mine.warnings.extend(one.warnings);
                mine.ok.insert(key);
            }
            Err(why) => mine.failed.push((key, why)),
        }
    }
    for e in es {
        let key = format!("epoch:{}:{}", e.package, e.ans.id);
        match item(conn, || {
            let mut one = Done::default();
            apply_epoch(conn, cfg, e, &mut one)?;
            Ok(one)
        }) {
            Ok(one) => {
                mine.role_epochs.extend(one.role_epochs);
                mine.zone_epochs.extend(one.zone_epochs);
                mine.warnings.extend(one.warnings);
                mine.ok.insert(key);
            }
            Err(why) => mine.failed.push((key, why)),
        }
    }
    match conn.execute_batch("COMMIT") {
        Ok(()) => {
            d.merged.extend(mine.merged);
            d.moved.extend(mine.moved);
            d.kept += mine.kept;
            d.role_epochs.extend(mine.role_epochs);
            d.zone_epochs.extend(mine.zone_epochs);
            d.warnings.extend(mine.warnings);
            d.failed.extend(mine.failed);
            d.ok.extend(mine.ok);
            d.touched.insert(cid);
        }
        Err(e) => {
            let _ = conn.execute_batch("ROLLBACK");
            fail_all(d, format!("камера не записана: {e}"), bs, es);
        }
    }
}

fn boundary_file_state(dir: &Path, epoch_id: i64, state: &str, p: &PlanB, batch: i64) -> Result<(), String> {
    let mut d = boundaries::decisions(dir);
    d[epoch_id.to_string()] = json!({ "state": state, "action": p.row.action, "at": db::now(), "camera_id": p.cid, "day": p.day, "move_to": p.row.move_to, "batch": batch });
    exchange::write(dir, "decisions.json", &d.to_string())
}

/// Takes the marked cards of the user: the ones to apply, the ones rejected, the ones put off.
pub fn apply(conn: &Connection, cfg: &Config, reqs: &[Req]) -> Result<Value, String> {
    if reqs.is_empty() {
        return Err("нечего применять: не отмечено ни одной карточки".into());
    }
    if reqs.len() > MAX_ITEMS {
        return Err(format!("слишком много карточек за раз (не больше {MAX_ITEMS})"));
    }
    let mut seen = HashSet::new();
    let mut plan: Vec<Planned> = Vec::new();
    let mut refused: Vec<(String, String)> = Vec::new();
    for r in reqs {
        if !seen.insert(r.key()) {
            continue;
        }
        match resolve(conn, cfg, r) {
            Ok(p) => plan.push(p),
            Err(why) => refused.push((r.key(), why)),
        }
    }
    let accepts = |p: &Planned| match p {
        Planned::B(b) => b.mark == Mark::Accept,
        Planned::E(e) => e.mark == Mark::Accept,
    };
    let changes = plan.iter().any(|p| match p {
        Planned::B(b) => b.mark == Mark::Accept && b.row.action != "keep",
        Planned::E(e) => e.mark == Mark::Accept,
    });
    if plan.is_empty() {
        return Err(format!("ничего не применено: {}", refused.first().map(|r| r.1.clone()).unwrap_or_default()));
    }
    let stats_before = epoch_stats(conn);
    // the way back: a copy before the first change; no copy, no change
    let backup_name = if changes {
        let (path, _) = backup::write(conn, cfg, "pre-apply").map_err(|e| format!("не удалось сделать копию перед пачкой, ничего не применено: {e}"))?;
        path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
    } else {
        String::new()
    };
    let mut cams: Vec<i64> = plan.iter().filter(|p| accepts(p)).map(|p| match p { Planned::B(b) => b.cid, Planned::E(e) => e.cid }).collect();
    cams.sort_unstable();
    cams.dedup();
    let mut done = Done::default();
    for cid in &cams {
        let bs: Vec<&PlanB> = plan.iter().filter_map(|p| match p { Planned::B(b) if b.cid == *cid && b.mark == Mark::Accept => Some(b), _ => None }).collect();
        let es: Vec<&PlanE> = plan.iter().filter_map(|p| match p { Planned::E(e) if e.cid == *cid && e.mark == Mark::Accept => Some(e), _ => None }).collect();
        apply_camera(conn, cfg, *cid, &bs, &es, &mut done);
    }
    let mut export_errors = Vec::new();
    for cid in &done.touched {
        if let Err(e) = profiles::export_camera(conn, cfg, *cid) {
            export_errors.push(format!("{}: файл профиля не записан ({e})", camera_name(conn, *cid)));
        }
    }
    // counters
    let (mut rejected, mut skipped) = (0usize, 0usize);
    for p in &plan {
        match p {
            Planned::B(b) if b.mark == Mark::Reject => rejected += 1,
            Planned::E(e) if e.mark == Mark::Reject => rejected += 1,
            Planned::B(b) if b.mark == Mark::Skip => skipped += { let _ = b; 1 },
            Planned::E(e) if e.mark == Mark::Skip => skipped += { let _ = e; 1 },
            _ => {}
        }
    }
    let applied_n = done.ok.len();
    let summary = json!({
        "merged": done.merged.len(), "moved": done.moved.len(), "kept": done.kept, "roles": done.role_epochs.iter().collect::<HashSet<_>>().len(),
        "zones": done.zone_epochs.len(), "rejected": rejected, "skipped": skipped, "refused": refused.len(), "errors": done.failed.len(), "applied": applied_n,
    });
    let stats_after = epoch_stats(conn);
    let runs: Vec<i64> = done.zone_epochs.iter().filter_map(|id| conn.query_row("SELECT max(id) FROM learn_runs WHERE epoch_id=?1 AND state='pending'", [id], |r| r.get::<_, Option<i64>>(0)).ok().flatten()).collect();
    let items = json!({
        "merged": done.merged.iter().map(|(id, cam, day)| json!({ "id": id, "camera_id": cam, "start_day": day })).collect::<Vec<_>>(),
        "moved": done.moved.iter().map(|(id, cam, from, to)| json!({ "id": id, "camera_id": cam, "from": from, "to": to })).collect::<Vec<_>>(),
        "runs": runs, "zone_epochs": done.zone_epochs,
    });
    let fp = if backup_name.is_empty() { String::new() } else { backup::epochs_fingerprint(conn, cfg).unwrap_or_default() };
    conn.execute(
        "INSERT INTO apply_batches(at,backup,state,summary,items,stats_before,stats_after,after_fp) VALUES(?1,?2,'applied',?3,?4,?5,?6,?7)",
        params![db::now(), backup_name, summary.to_string(), items.to_string(), stats_before.to_string(), stats_after.to_string(), fp],
    )
    .map_err(e2s)?;
    let batch = conn.last_insert_rowid();
    // the answers of the user: applied ones, rejected ones, put off ones; an accepted item that failed is not an answer
    let failed_keys: HashSet<&String> = done.failed.iter().map(|f| &f.0).collect();
    for p in &plan {
        match p {
            Planned::B(b) => {
                let key = format!("boundary:{}:{}", b.package, b.row.id);
                let dir = dir_of(cfg, &b.package)?;
                let outcome = match b.mark {
                    Mark::Accept if done.ok.contains(&key) => Some(if b.row.action == b.claude_action { "accepted" } else { "changed" }),
                    Mark::Accept => None,
                    Mark::Reject => Some("rejected"),
                    Mark::Skip => Some("skipped"),
                };
                let Some(outcome) = outcome else { continue };
                record(conn, Some(batch), &b.package, Kind::Boundary, b.row.id, &b.claude_action, outcome, &b.row.cause, Some(b.row.confidence))?;
                if matches!(outcome, "accepted" | "changed" | "rejected") {
                    if outcome == "rejected" {
                        conn.execute("DELETE FROM boundary_drafts WHERE camera_id=?1 AND boundary_day=?2", params![b.cid, b.day]).map_err(e2s)?;
                    }
                    boundary_file_state(&dir, b.row.id, if outcome == "rejected" { "rejected" } else { "accepted" }, b, batch)?;
                }
            }
            Planned::E(e) => {
                let key = format!("epoch:{}:{}", e.package, e.ans.id);
                let outcome = match e.mark {
                    Mark::Accept if done.ok.contains(&key) => Some("accepted"),
                    Mark::Accept => None,
                    Mark::Reject => Some("rejected"),
                    Mark::Skip => Some("skipped"),
                };
                let Some(outcome) = outcome else { continue };
                record(conn, Some(batch), &e.package, Kind::Epoch, e.ans.id, "answer", outcome, "", None)?;
                if outcome == "rejected" {
                    profiles::clear_draft(conn, e.ans.id);
                }
            }
        }
    }
    let _ = failed_keys;
    let mut warnings = done.warnings.clone();
    warnings.extend(export_errors);
    Ok(json!({
        "ok": true, "batch": batch, "summary": summary, "before": stats_before, "after": stats_after, "backup": backup_name, "can_rollback": !backup_name.is_empty(),
        "refused": refused.iter().map(|(k, w)| json!({ "key": k, "why": w })).collect::<Vec<_>>(),
        "failed": done.failed.iter().map(|(k, w)| json!({ "key": k, "why": w })).collect::<Vec<_>>(),
        "warnings": warnings, "recount": done.zone_epochs,
    }))
}

// ---------------------------------------------------------------- the way back

/// Takes the last batch back from its `pre-apply` copy. Only the epochs, their roles, names, zones, methods and removed
/// boundaries come back (`backup::restore`); the index, the motion and the detector are not touched. Epochs removed or moved by
/// the batch return under their old ids, so what was computed for them is theirs again.
/// When somebody changed the epochs after the batch, `force` is needed: the copy would undo that too.
pub fn rollback(conn: &Connection, cfg: &Config, batch_id: i64, force: bool) -> Result<Value, String> {
    let row: Option<(String, String, String, String, String)> = conn
        .query_row("SELECT backup, state, items, after_fp, stats_before FROM apply_batches WHERE id=?1", [batch_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)))
        .optional()
        .map_err(e2s)?;
    let (name, state, items, fp, before) = row.ok_or("такой пачки нет")?;
    if state != "applied" {
        return Err("эта пачка уже откатана".into());
    }
    if name.is_empty() {
        return Err("эта пачка ничего не меняла: откатывать нечего".into());
    }
    let newer: i64 = conn.query_row("SELECT count(*) FROM apply_batches WHERE id>?1 AND state='applied' AND backup<>''", [batch_id], |r| r.get(0)).map_err(e2s)?;
    if newer > 0 {
        return Err("после этой пачки была ещё одна: откатывайте по порядку, сначала последнюю".into());
    }
    if !force && !fp.is_empty() && backup::epochs_fingerprint(conn, cfg)? != fp {
        return Ok(json!({ "ok": false, "needs_force": true, "message": "После пачки вы меняли эпохи (границы, роли, зоны). Откат вернёт их такими, какими они были до пачки, и эти правки пропадут." }));
    }
    let doc = backup::read_named(cfg, &name).map_err(|e| format!("копия перед пачкой не читается: {e}"))?;
    let items: Value = serde_json::from_str(&items).unwrap_or(Value::Null);
    let stats_now = epoch_stats(conn);
    // restore writes its own `pre-restore` copy first, so even this can be undone
    let out = backup::restore(conn, cfg, &doc, false)?;
    // the epochs that the batch removed or moved were put back as new rows: they get their old ids back
    conn.execute_batch("BEGIN IMMEDIATE").map_err(e2s)?;
    let mut touched = HashSet::new();
    let fix = |old: i64, cam: i64, start: i64| -> Result<(), String> {
        let new: Option<i64> = conn.query_row("SELECT id FROM epochs WHERE camera_id=?1 AND start_day=?2", params![cam, start], |r| r.get(0)).optional().map_err(e2s)?;
        let taken: i64 = conn.query_row("SELECT count(*) FROM epochs WHERE id=?1", [old], |r| r.get(0)).map_err(e2s)?;
        if let Some(new) = new.filter(|n| *n != old && taken == 0) {
            // a merge deletes the epoch but leaves its method history behind; the copy has brought the whole history back
            // under the new row, so the orphans under the old id would only collide with it
            conn.execute("DELETE FROM method_versions WHERE epoch_id=?1", [old]).map_err(e2s)?;
            conn.execute("UPDATE epochs SET id=?1 WHERE id=?2", params![old, new]).map_err(e2s)?;
            conn.execute("UPDATE method_versions SET epoch_id=?1 WHERE epoch_id=?2", params![old, new]).map_err(e2s)?;
        }
        Ok(())
    };
    let result = (|| {
        for m in items["merged"].as_array().into_iter().flatten() {
            if let (Some(id), Some(cam), Some(day)) = (m["id"].as_i64(), m["camera_id"].as_i64(), m["start_day"].as_i64()) {
                fix(id, cam, day)?;
                touched.insert(cam);
            }
        }
        for m in items["moved"].as_array().into_iter().flatten() {
            if let (Some(id), Some(cam), Some(from)) = (m["id"].as_i64(), m["camera_id"].as_i64(), m["from"].as_i64()) {
                fix(id, cam, from)?;
                touched.insert(cam);
            }
        }
        // the re-run records the batch left waiting are void now
        for run in items["runs"].as_array().into_iter().flatten().filter_map(Value::as_i64) {
            conn.execute("DELETE FROM learn_runs WHERE id=?1 AND state='pending'", [run]).map_err(e2s)?;
        }
        conn.execute("UPDATE apply_batches SET state='rolled_back', rolled_at=?2 WHERE id=?1", params![batch_id, db::now()]).map_err(e2s)?;
        // the cards come back: the answers of this batch are open again
        conn.execute("DELETE FROM claude_decisions WHERE batch_id=?1 AND outcome IN ('accepted','changed')", [batch_id]).map_err(e2s)?;
        Ok::<(), String>(())
    })();
    match result {
        Ok(()) => conn.execute_batch("COMMIT").map_err(e2s)?,
        Err(e) => {
            let _ = conn.execute_batch("ROLLBACK");
            return Err(format!("копия возвращена, но ids эпох не выровнены: {e}"));
        }
    }
    forget_files(cfg, batch_id);
    let cams: Vec<i64> = conn.prepare("SELECT id FROM cameras").and_then(|mut st| st.query_map([], |r| r.get(0))?.collect::<Result<_, _>>()).unwrap_or_default();
    for c in cams {
        let _ = profiles::export_camera(conn, cfg, c);
    }
    let _ = (&before, &stats_now, &out);
    Ok(json!({ "ok": true, "batch": batch_id, "before": stats_now, "after": epoch_stats(conn), "restored": { "epochs_changed": out.report.epochs_changed, "epochs_added": out.report.epochs_added, "epochs_removed": out.report.epochs_removed }, "safety_copy": out.report.safety_copy }))
}

/// The answers of a batch go back to "not decided" in the package folders too (the old per-boundary marks of that batch).
fn forget_files(cfg: &Config, batch_id: i64) {
    for p in exchange::list(cfg) {
        let Some(id) = p["id"].as_str() else { continue };
        let Ok(dir) = dir_of(cfg, id) else { continue };
        let mut d = boundaries::decisions(&dir);
        let Some(map) = d.as_object_mut() else { continue };
        let before = map.len();
        map.retain(|_, v| v["batch"].as_i64() != Some(batch_id) || v["state"] == "rejected");
        if map.len() != before {
            let _ = exchange::write(&dir, "decisions.json", &d.to_string());
        }
    }
}

// ---------------------------------------------------------------- the feed "что сделано"

/// One line per batch (and one for taking it back): `(time, icon, text)`.
pub fn events(conn: &Connection) -> Vec<(i64, &'static str, String)> {
    let mut out = Vec::new();
    for b in batches(conn, 30) {
        let s = &b["summary"];
        let n = |k: &str| s[k].as_i64().unwrap_or(0);
        let mut parts = vec![format!("склеено {}", n("merged")), format!("сдвинуто {}", n("moved")), format!("зон применено {}", n("zones"))];
        if n("kept") > 0 {
            parts.push(format!("оставлено {}", n("kept")));
        }
        if n("roles") > 0 {
            parts.push(format!("ролей и названий {}", n("roles")));
        }
        parts.push(format!("пропущено {}", n("skipped")));
        if n("rejected") > 0 {
            parts.push(format!("отклонено {}", n("rejected")));
        }
        out.push((b["at"].as_i64().unwrap_or(0), "📦", format!("применены ответы Claude Code: {}", parts.join(", "))));
        if let Some(t) = b["rolled_at"].as_i64() {
            out.push((t, "↩️", "пачка ответов Claude Code откатана: эпохи возвращены из копии".to_string()));
        }
    }
    out
}

/// A package file the screen shows (frames of the package only; a fixed shape of names).
pub fn pic_ok(name: &str) -> bool {
    let digits = |s: &str| !s.is_empty() && s.len() <= 12 && s.bytes().all(|b| b.is_ascii_digit());
    if let Some(rest) = name.strip_prefix('b') {
        return rest.split_once('_').is_some_and(|(n, t)| digits(n) && matches!(t, "before.jpg" | "after.jpg" | "ghost.jpg"));
    }
    if let Some(rest) = name.strip_prefix('e') {
        return rest.split_once('_').is_some_and(|(n, t)| digits(n) && matches!(t, "bg.jpg" | "overlay.jpg" | "1.jpg" | "2.jpg" | "3.jpg"));
    }
    false
}

/// The answer rows of a package that waits for a second round (used by tests and the screen).
#[allow(dead_code)]
pub fn open_count(conn: &Connection, cfg: &Config) -> usize {
    feed(conn, cfg).map(|v| v["cards"].as_array().map_or(0, Vec::len)).unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    const D0: i64 = 19_000;

    struct Fx {
        conn: Connection,
        cfg: Config,
        root: PathBuf,
    }

    impl Drop for Fx {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    /// A real database (all migrations) in a temporary folder, one camera with four epochs of 100 days:
    /// 1 = first, 2 = garden with zones, 3 = no role, 4 = coop.
    fn fx(tag: &str) -> Fx {
        let root = std::env::temp_dir().join(format!("camclean-ab-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let mut cfg = Config::default();
        cfg.storage.db = root.join("db.sqlite").display().to_string();
        cfg.storage.cache = root.join("cache").display().to_string();
        cfg.storage.backups = root.join("backup").display().to_string();
        cfg.storage.profiles = root.join("profiles").display().to_string();
        let conn = db::open(Path::new(&cfg.storage.db)).unwrap();
        conn.execute("INSERT INTO cameras(id,name,files) VALUES(1,'secret-name',10)", []).unwrap();
        for d in 0..400 {
            conn.execute("INSERT INTO rollup(camera_id,day,hour,clips,bytes) VALUES(1,?1,1,1,1)", [D0 + d]).unwrap();
        }
        let zone = r#"[{"kind":"plausible","points":[[0.1,0.5],[0.9,0.5],[0.9,0.9],[0.1,0.9]]}]"#;
        conn.execute_batch(&format!(
            "INSERT INTO epochs(id,camera_id,start_day,role,name,zones,confirmed,origin,created,updated) VALUES
               (1,1,{},'garden','двор','{zone}',1,'first',0,0),
               (2,1,{},'garden','двор после','[]',0,'auto',0,0),
               (3,1,{},'',     '',          '[]',0,'auto',0,0),
               (4,1,{},'coop', 'курятник',  '[]',1,'manual',0,0);",
            D0,
            D0 + 100,
            D0 + 200,
            D0 + 300
        ))
        .unwrap();
        Fx { conn, cfg, root }
    }

    /// A package folder as the bridge makes it, with the answer.
    fn package(f: &Fx, id: &str, kind: &str, ids: &[i64], result: Value) {
        let dir = exchange::root(&f.cfg).join(id);
        std::fs::create_dir_all(dir.join("frames")).unwrap();
        if kind == "boundaries" {
            let bs: Vec<Value> = ids.iter().map(|i| json!({ "id": i, "date": day_iso(D0 + (i - 1) * 100), "move_window": [day_iso(D0 + (i - 1) * 100 - 50), day_iso(D0 + (i - 1) * 100 + 50)], "shift": { "kind": "nudge" } })).collect();
            let input = json!({ "cameras": [ { "camera": "cam1", "span": [day_iso(D0), day_iso(D0 + 399)], "boundaries": bs } ] });
            std::fs::write(dir.join("input.json"), input.to_string()).unwrap();
            std::fs::write(dir.join("meta.json"), json!({ "id": id, "kind": kind, "created": 5, "cams": { "cam1": 1 } }).to_string()).unwrap();
        } else {
            let input = json!({ "epochs": ids.iter().map(|i| json!({ "id": i })).collect::<Vec<_>>() });
            std::fs::write(dir.join("input.json"), input.to_string()).unwrap();
            std::fs::write(dir.join("meta.json"), json!({ "id": id, "kind": kind, "created": 5 }).to_string()).unwrap();
        }
        std::fs::write(dir.join("result.json"), result.to_string()).unwrap();
    }

    fn req(pkg: &str, kind: Kind, id: i64, mark: Mark, viewed: bool) -> Req {
        Req { package: pkg.into(), kind, id, mark, viewed, action: None }
    }

    fn epochs_of(f: &Fx) -> Vec<(i64, i64, String)> {
        f.conn.prepare("SELECT id,start_day,role FROM epochs ORDER BY start_day").unwrap().query_map([], |r| Ok((r.get(0).unwrap(), r.get(1).unwrap(), r.get(2).unwrap()))).unwrap().flatten().collect()
    }

    fn num(f: &Fx, sql: &str) -> i64 {
        f.conn.query_row(sql, [], |r| r.get(0)).unwrap()
    }

    #[test]
    fn preselection_follows_the_measure() {
        assert!(!preselect_boundary("keep", 0.95, Some("moved")), "keep where the view moved is looked at first");
        assert!(preselect_boundary("keep", 0.8, Some("unmatched")) && preselect_boundary("keep", 0.7, None));
        assert!(!preselect_boundary("keep", 0.6, Some("same")), "not sure enough");
        assert!(preselect_boundary("merge", 0.7, Some("nudge")) && preselect_boundary("merge", 0.9, Some("same")));
        assert!(!preselect_boundary("merge", 0.69, Some("same")) && !preselect_boundary("merge", 0.95, Some("moved")) && !preselect_boundary("merge", 0.95, Some("unmatched")) && !preselect_boundary("merge", 0.95, None));
        assert!(!preselect_boundary("move", 0.99, Some("moved")), "a date is never ticked for the user");
    }

    #[test]
    fn picture_names_are_a_fixed_shape() {
        for ok in ["b12_before.jpg", "b12_after.jpg", "b3_ghost.jpg", "e7_bg.jpg", "e7_2.jpg", "e7_overlay.jpg"] {
            assert!(pic_ok(ok), "{ok}");
        }
        for bad in ["", "../b1_before.jpg", "b1_before.png", "b_before.jpg", "e1_walk.png", "b1/../x.jpg", "x1_bg.jpg", "b1_before.jpg/x", "e1_4.jpg"] {
            assert!(!pic_ok(bad), "{bad}");
        }
    }

    #[test]
    fn a_merge_keeps_the_survivor_and_gives_it_what_it_lacks() {
        let f = fx("merge");
        // epoch 3 (no role) merges into 2 (garden, no zones): nothing of 2 is lost, 2 is not touched but for gaps
        f.conn.execute("UPDATE epochs SET zones=?1, name='тропа', note='заметка' WHERE id=3", [r#"[{"kind":"noise","points":[[0,0],[1,0],[1,1]]}]"#]).unwrap();
        f.conn.execute("UPDATE epochs SET role='coop' WHERE id=3", []).unwrap();
        let (cam, survivor, took, lost) = profiles::merge_keep(&f.conn, 3).unwrap();
        assert_eq!((cam, survivor), (1, 2));
        assert_eq!(took, vec!["заметка", "зоны"], "2 has a role and a name of its own; zones and a note it lacked");
        assert_eq!(lost, vec!["роль", "название"], "different role and name: the survivor's wins, the loss is named");
        let (role, name, zones, confirmed): (String, String, String, i64) = f.conn.query_row("SELECT role,name,zones,confirmed FROM epochs WHERE id=2", [], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))).unwrap();
        assert_eq!((role.as_str(), name.as_str()), ("garden", "двор после"));
        assert!(zones.contains("noise"));
        assert_eq!(confirmed, 0, "the survivor's own confirmation, not the removed one's");
        assert_eq!(num(&f, "SELECT count(*) FROM epochs WHERE id=3"), 0);
        assert_eq!(num(&f, &format!("SELECT count(*) FROM epoch_rejects WHERE camera_id=1 AND day={}", D0 + 200)), 1, "the removed boundary is not suggested again");
        // a ban on the cloud of the removed epoch stays on the survivor
        f.conn.execute("UPDATE epochs SET no_cloud=1 WHERE id=4", []).unwrap();
        profiles::merge_keep(&f.conn, 4).unwrap();
        assert_eq!(num(&f, "SELECT no_cloud FROM epochs WHERE id=2"), 1);
        assert!(profiles::merge_keep(&f.conn, 1).is_err(), "the first epoch has no boundary to remove");
    }

    #[test]
    fn two_epochs_with_zones_and_a_role_merge_into_one_with_both_kept() {
        let f = fx("merge2");
        // the removed epoch 4 (coop) has zones, the survivor 3 has neither role nor zones: it takes both over
        let z = r#"[{"kind":"plausible","points":[[0.2,0.5],[0.8,0.5],[0.8,0.9]]}]"#;
        f.conn.execute("UPDATE epochs SET zones=?1 WHERE id=4", [z]).unwrap();
        let (_, survivor, took, lost) = profiles::merge_keep(&f.conn, 4).unwrap();
        assert_eq!(survivor, 3);
        assert_eq!(took, vec!["роль", "название", "зоны"]);
        assert!(lost.is_empty());
        let (role, name, zones): (String, String, String) = f.conn.query_row("SELECT role,name,zones FROM epochs WHERE id=3", [], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).unwrap();
        assert_eq!((role.as_str(), name.as_str()), ("coop", "курятник"));
        assert_eq!(serde_json::from_str::<Value>(&zones).unwrap(), serde_json::from_str::<Value>(z).unwrap());
    }

    #[test]
    fn a_batch_merges_moves_and_takes_zones_as_a_version() {
        let f = fx("batch");
        let z = json!([{ "kind": "plausible", "points": [[0.1,0.5],[0.9,0.5],[0.9,0.9],[0.1,0.9]] }, { "kind": "noise", "points": [[0,0],[1,0],[1,0.3]] }]);
        package(&f, "p10-boundaries", "boundaries", &[2, 3, 4], json!({ "boundaries": [
            { "id": 2, "action": "move", "move_to": day_iso(D0 + 120), "cause": "camera_moved", "confidence": 0.6 },
            { "id": 3, "action": "merge", "cause": "object_changed", "confidence": 0.9 },
            { "id": 4, "action": "keep", "cause": "camera_moved", "confidence": 0.8 } ] }));
        package(&f, "p11-epochs", "epochs", &[2, 3], json!({ "epochs": [
            { "id": 2, "role": "garden", "name": "двор у ворот", "zones": z, "note": "уверен" },
            { "id": 3, "role": "coop", "name": "потерянное" } ] }));
        let before = epochs_of(&f);
        let r = apply(&f.conn, &f.cfg, &[
            req("p10-boundaries", Kind::Boundary, 2, Mark::Accept, true),
            req("p10-boundaries", Kind::Boundary, 3, Mark::Accept, true),
            req("p10-boundaries", Kind::Boundary, 4, Mark::Reject, true),
            req("p11-epochs", Kind::Epoch, 2, Mark::Accept, true),
            req("p11-epochs", Kind::Epoch, 3, Mark::Accept, true),
        ])
        .unwrap();
        assert_eq!(r["summary"]["merged"], 1);
        assert_eq!(r["summary"]["moved"], 1);
        assert_eq!(r["summary"]["zones"], 1);
        assert_eq!(r["summary"]["rejected"], 1);
        assert_eq!(r["summary"]["errors"], 1, "epoch 3 was merged away in the same batch: its answer is not applied");
        assert!(r["failed"][0]["why"].as_str().unwrap().contains("склеена"), "{}", r["failed"]);
        let after = epochs_of(&f);
        assert_eq!(after.len(), before.len() - 1);
        assert_eq!(num(&f, "SELECT start_day FROM epochs WHERE id=2"), D0 + 120, "the date moved inside the window");
        // zones are a version of the method with the note that says whose they are
        let (origin, note, ver): (String, String, i64) = f.conn.query_row("SELECT origin,note,ver FROM method_versions WHERE epoch_id=2 AND ver>0", [], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).unwrap();
        assert_eq!((origin.as_str(), note.as_str(), ver), ("zones", "от Claude Code", 1));
        assert_eq!(num(&f, "SELECT method_ver FROM epochs WHERE id=2"), 1);
        assert_eq!(f.conn.query_row::<String, _, _>("SELECT name FROM epochs WHERE id=2", [], |r| r.get(0)).unwrap(), "двор у ворот");
        // the re-run waits (nothing recomputed): a pending record, started only when the user agrees
        assert_eq!(num(&f, "SELECT count(*) FROM learn_runs WHERE epoch_id=2 AND state='pending'"), 1);
        assert_eq!(r["recount"], json!([2]));
        // one copy before the batch, with the way back
        assert!(r["backup"].as_str().unwrap().starts_with("camclean-pre-apply-"));
        assert!(Path::new(&f.cfg.storage.backups).join(r["backup"].as_str().unwrap()).is_file());
        // the decisions of the user are counted
        assert_eq!(num(&f, "SELECT count(*) FROM claude_decisions WHERE outcome='accepted'"), 3);
        assert_eq!(num(&f, "SELECT count(*) FROM claude_decisions WHERE outcome='rejected'"), 1);
        assert_eq!(r["before"]["epochs"], 4);
        assert_eq!(r["after"]["epochs"], 3);
        // the rejected boundary is not shown again, the removed one is not suggested again
        let feed = feed(&f.conn, &f.cfg).unwrap();
        assert!(feed["cards"].as_array().unwrap().is_empty(), "{feed}");
        assert_eq!(num(&f, &format!("SELECT count(*) FROM epoch_rejects WHERE day={}", D0 + 200)), 1);
        // one line in "Что сделано" per batch, not one per boundary
        let ev = events(&f.conn);
        assert_eq!(ev.len(), 1);
        assert!(ev[0].2.contains("склеено 1") && ev[0].2.contains("сдвинуто 1") && ev[0].2.contains("зон применено 1"), "{}", ev[0].2);
        assert!(boundaries::feed(&f.conn, &f.cfg).is_empty());
    }

    #[test]
    fn only_looked_at_cards_are_applied() {
        let f = fx("viewed");
        package(&f, "p20-boundaries", "boundaries", &[2, 3], json!({ "boundaries": [
            { "id": 2, "action": "merge", "cause": "light_or_season", "confidence": 0.9 },
            { "id": 3, "action": "merge", "cause": "light_or_season", "confidence": 0.9 } ] }));
        let r = apply(&f.conn, &f.cfg, &[req("p20-boundaries", Kind::Boundary, 2, Mark::Accept, false), req("p20-boundaries", Kind::Boundary, 3, Mark::Accept, true)]).unwrap();
        assert_eq!(r["summary"]["merged"], 1, "the card nobody opened is not accepted");
        assert_eq!(r["refused"].as_array().unwrap().len(), 1);
        assert!(r["refused"][0]["why"].as_str().unwrap().contains("не открывали"));
        assert_eq!(num(&f, "SELECT count(*) FROM epochs WHERE id=2"), 1, "epoch 2 is still there");
        assert_eq!(num(&f, "SELECT count(*) FROM epochs WHERE id=3"), 0);
        // only never-opened items: nothing is applied and no copy is made
        let backups_before = backup::list(&f.cfg).len();
        let e = apply(&f.conn, &f.cfg, &[req("p20-boundaries", Kind::Boundary, 2, Mark::Accept, false)]).unwrap_err();
        assert!(e.contains("не открывали"), "{e}");
        assert_eq!(backup::list(&f.cfg).len(), backups_before);
        // putting a card off or rejecting it needs no look... and changes nothing
        let r = apply(&f.conn, &f.cfg, &[req("p20-boundaries", Kind::Boundary, 2, Mark::Skip, false)]).unwrap();
        assert_eq!((r["summary"]["skipped"].as_i64(), r["can_rollback"].as_bool()), (Some(1), Some(false)));
        let c = feed(&f.conn, &f.cfg).unwrap();
        assert_eq!(c["cards"][0]["state"], "skipped", "a card put off stays in the feed");
    }

    #[test]
    fn a_foreign_id_or_a_boundary_that_moved_is_not_applied() {
        let f = fx("foreign");
        package(&f, "p30-boundaries", "boundaries", &[2], json!({ "boundaries": [
            { "id": 2, "action": "merge", "cause": "unclear", "confidence": 0.9 },
            { "id": 4, "action": "merge", "cause": "unclear", "confidence": 0.9 },
            { "id": 777, "action": "merge", "cause": "unclear", "confidence": 0.9 } ] }));
        let r = apply(&f.conn, &f.cfg, &[
            req("p30-boundaries", Kind::Boundary, 4, Mark::Accept, true),
            req("p30-boundaries", Kind::Boundary, 777, Mark::Accept, true),
            req("p31-boundaries", Kind::Boundary, 2, Mark::Accept, true),
            req("../x", Kind::Boundary, 2, Mark::Accept, true),
            req("p30-boundaries", Kind::Epoch, 2, Mark::Accept, true),
        ]);
        let e = r.unwrap_err();
        assert!(e.contains("ничего не применено"), "{e}");
        assert_eq!(epochs_of(&f).len(), 4, "no foreign id changed anything");
        assert_eq!(backup::list(&f.cfg).len(), 0, "and no copy was made for nothing");
        // the boundary moved by hand after the package was made: the answer is stale
        f.conn.execute("UPDATE epochs SET start_day=start_day+5 WHERE id=2", []).unwrap();
        let e = apply(&f.conn, &f.cfg, &[req("p30-boundaries", Kind::Boundary, 2, Mark::Accept, true)]).unwrap_err();
        assert!(e.contains("изменилась"), "{e}");
        // an epoch answer of a package that is not an epochs package
        package(&f, "p32-epochs", "epochs", &[2], json!({ "epochs": [ { "id": 3, "role": "coop" }, { "id": 2, "role": "garden", "name": "двор!" } ] }));
        let e = apply(&f.conn, &f.cfg, &[req("p32-epochs", Kind::Epoch, 3, Mark::Accept, true)]).unwrap_err();
        assert!(e.contains("нет в принятом ответе"), "an epoch the package did not carry: {e}");
    }

    #[test]
    fn a_batch_is_taken_back_from_the_copy_with_the_old_ids() {
        let f = fx("rollback");
        f.conn.execute("UPDATE epochs SET role='coop', name='старое' WHERE id=3", []).unwrap();
        let z = json!([{ "kind": "plausible", "points": [[0.1,0.5],[0.9,0.5],[0.9,0.9]] }]);
        package(&f, "p40-boundaries", "boundaries", &[2, 3, 4], json!({ "boundaries": [
            { "id": 2, "action": "move", "move_to": day_iso(D0 + 130), "cause": "camera_moved", "confidence": 0.5 },
            { "id": 3, "action": "merge", "cause": "object_changed", "confidence": 0.9 },
            { "id": 4, "action": "keep", "cause": "camera_moved", "confidence": 0.9 } ] }));
        package(&f, "p41-epochs", "epochs", &[1], json!({ "epochs": [ { "id": 1, "role": "garden", "name": "новое имя", "zones": z } ] }));
        let snapshot = |f: &Fx| -> Vec<(i64, i64, String, String, String, i64)> {
            f.conn.prepare("SELECT id,start_day,role,name,zones,method_ver FROM epochs ORDER BY start_day").unwrap().query_map([], |r| Ok((r.get(0).unwrap(), r.get(1).unwrap(), r.get(2).unwrap(), r.get(3).unwrap(), r.get(4).unwrap(), r.get(5).unwrap()))).unwrap().flatten().collect()
        };
        // a merge leaves the method history of the removed epoch behind: it must not block the old id coming back
        f.conn.execute("INSERT INTO method_versions(epoch_id,ver,params,zones,diff,note,origin,forecast,at) VALUES(3,1,'{}','[]','[]','','manual','{}',0)", []).unwrap();
        let before = snapshot(&f);
        // index-side data that must survive the way back
        f.conn.execute("INSERT INTO motion(camera_id,path,ts,size,epoch_id,hash,state,at) VALUES(1,'a.mp4',1,1,3,'h',1,0)", []).unwrap();
        let r = apply(&f.conn, &f.cfg, &[
            req("p40-boundaries", Kind::Boundary, 2, Mark::Accept, true),
            req("p40-boundaries", Kind::Boundary, 3, Mark::Accept, true),
            req("p41-epochs", Kind::Epoch, 1, Mark::Accept, true),
        ])
        .unwrap();
        let batch = r["batch"].as_i64().unwrap();
        assert_ne!(snapshot(&f), before);
        assert_eq!(num(&f, "SELECT count(*) FROM learn_runs WHERE state='pending'"), 1);
        // somebody touched the epochs after the batch: the way back asks
        f.conn.execute("UPDATE epochs SET note='моя правка' WHERE id=4", []).unwrap();
        let ask = rollback(&f.conn, &f.cfg, batch, false).unwrap();
        assert_eq!(ask["needs_force"], true);
        assert_ne!(snapshot(&f), before, "nothing was undone yet");
        let back = rollback(&f.conn, &f.cfg, batch, true).unwrap();
        assert_eq!(back["ok"], true);
        assert_eq!(snapshot(&f), before, "the epochs are as they were, with the same ids (the removed and the moved one included)");
        assert_eq!(num(&f, "SELECT count(*) FROM learn_runs WHERE state='pending'"), 0, "the re-run record of the batch is void");
        assert_eq!(num(&f, "SELECT count(*) FROM motion WHERE epoch_id=3"), 1, "the motion rows of the epoch are valid again: not touched");
        assert_eq!(num(&f, "SELECT count(*) FROM method_versions WHERE epoch_id=1 AND ver>0"), 0);
        assert_eq!(num(&f, "SELECT count(*) FROM method_versions WHERE epoch_id=3"), 1, "the history of the merged epoch is back under its own id");
        assert_eq!(num(&f, "SELECT count(*) FROM epoch_rejects"), 0, "the removed boundary may be suggested again");
        assert!(rollback(&f.conn, &f.cfg, batch, true).unwrap_err().contains("уже откатана"));
        // the answers are open again
        let c = feed(&f.conn, &f.cfg).unwrap();
        let open: Vec<String> = c["cards"].as_array().unwrap().iter().map(|x| x["key"].as_str().unwrap().to_string()).collect();
        assert!(open.contains(&"boundary:p40-boundaries:3".to_string()) && open.contains(&"epoch:p41-epochs:1".to_string()), "{open:?}");
        assert!(events(&f.conn).iter().any(|e| e.1 == "↩️"));
    }

    #[test]
    fn batches_are_taken_back_in_order() {
        let f = fx("order");
        package(&f, "p50-boundaries", "boundaries", &[2, 3], json!({ "boundaries": [
            { "id": 2, "action": "merge", "cause": "unclear", "confidence": 0.9 }, { "id": 3, "action": "merge", "cause": "unclear", "confidence": 0.9 } ] }));
        let a = apply(&f.conn, &f.cfg, &[req("p50-boundaries", Kind::Boundary, 2, Mark::Accept, true)]).unwrap()["batch"].as_i64().unwrap();
        std::thread::sleep(std::time::Duration::from_millis(1100)); // the copies are named by the second
        let b = apply(&f.conn, &f.cfg, &[req("p50-boundaries", Kind::Boundary, 3, Mark::Accept, true)]).unwrap()["batch"].as_i64().unwrap();
        assert!(rollback(&f.conn, &f.cfg, a, true).unwrap_err().contains("по порядку"));
        assert_eq!(rollback(&f.conn, &f.cfg, b, true).unwrap()["ok"], true);
        assert_eq!(rollback(&f.conn, &f.cfg, a, true).unwrap()["ok"], true);
        assert_eq!(epochs_of(&f).len(), 4);
    }

    #[test]
    fn two_batches_with_merges_and_moves_go_back_one_after_the_other_without_asking() {
        let f = fx("two-batches");
        let z = json!([{ "kind": "noise", "points": [[0.1,0.1],[0.2,0.1],[0.2,0.2]] }]);
        package(&f, "p60-boundaries", "boundaries", &[2, 3, 4], json!({ "boundaries": [
            { "id": 2, "action": "merge", "cause": "unclear", "confidence": 0.9 },
            { "id": 3, "action": "merge", "cause": "unclear", "confidence": 0.9 },
            { "id": 4, "action": "move", "move_to": day_iso(D0 + 320), "cause": "camera_moved", "confidence": 0.6 } ] }));
        package(&f, "p61-epochs", "epochs", &[1], json!({ "epochs": [ { "id": 1, "role": "garden", "name": "ещё имя", "zones": z } ] }));
        // a score that does not survive the trip through a JSON copy bit for bit must not look like "somebody edited the epochs"
        f.conn.execute("UPDATE epochs SET score=0.026291416957974434 WHERE id IN (1,4)", []).unwrap();
        let a = apply(&f.conn, &f.cfg, &[req("p60-boundaries", Kind::Boundary, 2, Mark::Accept, true)]).unwrap()["batch"].as_i64().unwrap();
        std::thread::sleep(std::time::Duration::from_millis(1100));
        let b = apply(&f.conn, &f.cfg, &[
            req("p60-boundaries", Kind::Boundary, 3, Mark::Accept, true),
            req("p60-boundaries", Kind::Boundary, 4, Mark::Accept, true),
            req("p61-epochs", Kind::Epoch, 1, Mark::Accept, true),
        ])
        .unwrap()["batch"].as_i64().unwrap();
        let rb = rollback(&f.conn, &f.cfg, b, false).unwrap();
        assert_eq!(rb["ok"], true, "{rb}");
        let ra = rollback(&f.conn, &f.cfg, a, false).unwrap();
        assert_eq!(ra["ok"], true, "taking back the later batch must leave the state the earlier batch ended in: {ra}");
        assert_eq!(epochs_of(&f).len(), 4);
    }

    #[test]
    fn an_answer_that_cannot_be_read_is_named_not_swallowed() {
        let f = fx("unreadable");
        package(&f, "p70-boundaries", "boundaries", &[2], json!({ "boundaries": [ { "id": 2, "action": "keep", "cause": "unclear", "confidence": 0.9 } ] }));
        package(&f, "p71-epochs", "epochs", &[1], json!({ "epochs": [] }));
        std::fs::write(exchange::root(&f.cfg).join("p70-boundaries").join("result.json"), "{ not json").unwrap();
        let r = feed(&f.conn, &f.cfg).unwrap();
        let p = r["problems"].as_array().unwrap();
        assert_eq!(p.len(), 2, "{p:?}");
        assert!(p.iter().any(|x| x["package"] == "p70-boundaries" && x["why"].as_str().unwrap().contains("JSON")));
        assert!(p.iter().any(|x| x["package"] == "p71-epochs"), "an answer with no usable record is named too");
        assert!(r["cards"].as_array().unwrap().is_empty());
    }

    #[test]
    fn a_failed_copy_stops_the_batch() {
        let mut f = fx("nocopy");
        // the backups folder is a file: no copy can be written
        std::fs::write(&f.cfg.storage.backups, b"not a folder").unwrap();
        package(&f, "p60-boundaries", "boundaries", &[2], json!({ "boundaries": [ { "id": 2, "action": "merge", "cause": "unclear", "confidence": 0.9 } ] }));
        let e = apply(&f.conn, &f.cfg, &[req("p60-boundaries", Kind::Boundary, 2, Mark::Accept, true)]).unwrap_err();
        assert!(e.contains("копию"), "{e}");
        assert_eq!(epochs_of(&f).len(), 4, "no copy, no change");
        f.cfg.storage.backups = f.root.join("ok-backups").display().to_string();
    }

    #[test]
    fn an_answer_that_changes_nothing_is_not_a_card_and_red_zones_only_warn() {
        let f = fx("cards");
        // 1 is already a garden called "двор"; 2 gets a role; the zone of 4 would fire everywhere (eight clips with walkers everywhere)
        for i in 0..8 {
            f.conn.execute("INSERT INTO scout_clips(epoch_id,path,ts,state,pairs,map,at) VALUES (4,?1,?2,1,50,?3,0)", params![format!("c{i}.mp4"), i, vec![200u8; 576]]).unwrap();
        }
        let z = json!([{ "kind": "plausible", "points": [[0,0],[1,0],[1,1],[0,1]] }]);
        package(&f, "p70-epochs", "epochs", &[1, 2, 4], json!({ "epochs": [
            { "id": 1, "role": "garden", "name": "двор" },
            { "id": 2, "role": "trap", "name": "ловушка" },
            { "id": 4, "role": "coop", "name": "курятник", "zones": z } ] }));
        let c = feed(&f.conn, &f.cfg).unwrap();
        let ids: Vec<i64> = c["cards"].as_array().unwrap().iter().map(|x| x["id"].as_i64().unwrap()).collect();
        assert_eq!(ids, vec![2, 4], "an answer equal to the epoch is not a card");
        let card = |id: i64| c["cards"].as_array().unwrap().iter().find(|x| x["id"] == id).cloned().unwrap();
        assert_eq!(card(2)["preselect"], true);
        assert_eq!(card(4)["preselect"], false, "zones that fire on every clip are not preselected");
        assert!(card(4)["warn"].as_str().is_some());
        assert_eq!(card(4)["alarm_after"]["light"], "bad");
        // applied anyway when the user ticks it: a warning, not a block
        let r = apply(&f.conn, &f.cfg, &[req("p70-epochs", Kind::Epoch, 4, Mark::Accept, true)]).unwrap();
        assert_eq!(r["summary"]["zones"], 1);
        assert!(r["warnings"].as_array().unwrap().iter().any(|w| w.as_str().unwrap().contains("Сузьте зону")), "{}", r["warnings"]);
        assert!(r["after"]["alarm"]["bad"].as_i64().unwrap_or(0) >= 1);
    }

    #[test]
    fn the_cards_are_grouped_by_camera_and_ordered_by_time_and_the_second_round_is_offered() {
        let f = fx("order2");
        f.conn.execute("INSERT INTO cameras(id,name,files) VALUES(2,'aaa-first',10)", []).unwrap();
        f.conn.execute("INSERT INTO rollup(camera_id,day,hour,clips,bytes) VALUES(2,?1,1,1,1),(2,?2,1,1,1)", params![D0, D0 + 399]).unwrap();
        f.conn.execute("INSERT INTO epochs(id,camera_id,start_day,role,origin,created,updated) VALUES (9,2,?1,'garden','first',0,0)", [D0]).unwrap();
        package(&f, "p80-boundaries", "boundaries", &[4, 2, 3], json!({ "boundaries": [
            { "id": 4, "action": "keep", "cause": "camera_moved", "confidence": 0.9 },
            { "id": 2, "action": "keep", "cause": "camera_moved", "confidence": 0.9 },
            { "id": 3, "action": "keep", "cause": "camera_moved", "confidence": 0.9 } ],
            "need_frames": [ { "camera": "cam1", "dates": [day_iso(D0 + 150), day_iso(D0 + 160)], "why": "не видно" } ] }));
        package(&f, "p81-epochs", "epochs", &[9], json!({ "epochs": [ { "id": 9, "role": "trap", "name": "ловушка" } ] }));
        let c = feed(&f.conn, &f.cfg).unwrap();
        let order: Vec<(String, i64)> = c["cards"].as_array().unwrap().iter().map(|x| (x["camera"].as_str().unwrap().to_string(), x["id"].as_i64().unwrap())).collect();
        assert_eq!(order, vec![("aaa-first".to_string(), 9), ("secret-name".to_string(), 2), ("secret-name".to_string(), 3), ("secret-name".to_string(), 4)]);
        assert_eq!(c["need"][0]["dates"], 2);
        assert_eq!(c["need"][0]["package"], "p80-boundaries");
        // a package of the second round answers the request: the banner is gone
        let child = exchange::root(&f.cfg).join("p82-boundaries");
        std::fs::create_dir_all(&child).unwrap();
        std::fs::write(child.join("meta.json"), json!({ "id": "p82-boundaries", "kind": "boundaries", "created": 9, "parent": "p80-boundaries" }).to_string()).unwrap();
        assert!(feed(&f.conn, &f.cfg).unwrap()["need"].as_array().unwrap().is_empty());
    }

    #[test]
    fn the_statistics_count_every_answer_by_cause_and_confidence() {
        let f = fx("stats");
        package(&f, "p90-boundaries", "boundaries", &[2, 3, 4], json!({ "boundaries": [
            { "id": 2, "action": "merge", "cause": "light_or_season", "confidence": 0.95 },
            { "id": 3, "action": "merge", "cause": "light_or_season", "confidence": 0.4 },
            { "id": 4, "action": "keep", "cause": "camera_moved", "confidence": 0.75 } ] }));
        let mut changed = req("p90-boundaries", Kind::Boundary, 3, Mark::Accept, true);
        changed.action = Some("keep".into()); // Claude said merge, the user keeps the boundary
        apply(&f.conn, &f.cfg, &[req("p90-boundaries", Kind::Boundary, 2, Mark::Accept, true), changed, req("p90-boundaries", Kind::Boundary, 4, Mark::Reject, true)]).unwrap();
        let s = stats(&f.conn);
        assert_eq!((s["total"]["accepted"].as_i64(), s["total"]["changed"].as_i64(), s["total"]["rejected"].as_i64()), (Some(1), Some(1), Some(1)));
        let cause = |n: &str| s["by_cause"].as_array().unwrap().iter().find(|r| r["name"] == n).cloned().unwrap();
        assert_eq!((cause("light_or_season")["accepted"].as_i64(), cause("light_or_season")["changed"].as_i64()), (Some(1), Some(1)));
        assert_eq!(cause("camera_moved")["rejected"], 1);
        let band = |n: &str| s["by_confidence"].as_array().unwrap().iter().find(|r| r["name"] == n).cloned().unwrap();
        assert_eq!(band("90 % и выше")["accepted"], 1);
        assert_eq!(band("меньше 50 %")["changed"], 1);
        assert_eq!(band("70–89 %")["rejected"], 1);
        assert_eq!(num(&f, "SELECT count(*) FROM epochs"), 3, "the changed answer kept the boundary: only boundary 2 merged");
        // a "keep" chosen over Claude's "move" is allowed, a date of the user's own is not
        let mut bad = req("p90-boundaries", Kind::Boundary, 4, Mark::Accept, true);
        bad.action = Some("delete".into());
        assert!(apply(&f.conn, &f.cfg, &[bad]).is_err());
    }
}
