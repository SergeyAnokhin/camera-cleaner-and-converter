//! The way of one camera, from a folder of files to a clean archive: eight stages in a row, how far
//! each one is, what to do next, and an autopilot that does everything a person is not needed for.
//!
//! Cameras are independent: one is taken to the end, then the next. Each stage goes through up to
//! three levels, cheapest first: ∑ mathematics on this PC, 🤖 an AI (a pack for Gemini, OpenRouter or a
//! Claude Code chat), 👤 the user, who only confirms. The autopilot stops where the user's word is
//! needed: at "Места" and at "Мусор".
//!
//! Everything here is a view of what is already in the database, so nothing is lost by closing the
//! program, and any stage can be done again (`redo`): it forgets results, never files on the share.

use crate::analysis::{self, EpochCtx, MotionOpts, Scope};
use crate::config::Config;
use crate::monthly::{wait_other, Handles};
use crate::packs::{self, spread};
use crate::people::Gate;
use crate::stage::{StageJob, Unit};
use crate::{backup, blocks, db, detect, epochs, films, indexer, learn, motion, profiles, sys};
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;

fn e2s(e: rusqlite::Error) -> String {
    e.to_string()
}

pub fn camera_id(conn: &Connection, name: &str) -> Result<i64, String> {
    conn.query_row("SELECT id FROM cameras WHERE name=?1", [name], |r| r.get(0)).map_err(|_| "камера не найдена".to_string())
}

fn epochs_of(conn: &Connection, camera: i64) -> rusqlite::Result<Vec<analysis::EpochInfo>> {
    Ok(analysis::role_epochs(conn, None)?.into_iter().filter(|e| e.camera_id == camera).collect())
}

// ---------------------------------------------------------------- how far everything is

/// Counters of one camera, all read from the database.
#[derive(Default, Debug)]
struct Facts {
    files: i64,
    bytes: i64,
    first: Option<i64>,
    last: Option<i64>,
    days: i64,
    frames: i64,
    frames_left: i64,
    places: i64,
    places_ok: i64,
    /// Places with a suggestion of an AI that wait for the user.
    places_ai: i64,
    clips_need: i64,
    clips_done: i64,
    /// Results computed under other zones or roles: they will be counted again.
    clips_stale: i64,
    profiles_left: i64,
    look_need: i64,
    look_done: i64,
    found: i64,
    unsure: i64,
    blocks: i64,
    decided: i64,
    approved: i64,
    approved_bytes: i64,
    freed: i64,
    open_bytes: i64,
    built: bool,
    films: i64,
    packed: i64,
    packed_bytes: i64,
}

fn facts(conn: &Connection, cfg: &Config, id: i64) -> rusqlite::Result<Facts> {
    let mut f = Facts::default();
    (f.files, f.bytes, f.first, f.last) = conn.query_row("SELECT files,bytes,first_ts,last_ts FROM cameras WHERE id=?1", [id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?;
    let (total, todo) = epochs::pending_days(conn, cfg, id, false)?;
    f.days = total;
    f.frames_left = todo.len() as i64;
    f.frames = total - f.frames_left;
    let rows = profiles::load_epochs(conn, id)?;
    f.places = rows.len() as i64;
    f.places_ok = rows.iter().enumerate().filter(|(i, e)| !e.role.is_empty() && (e.confirmed || *i == 0)).count() as i64;
    f.places_ai = conn.query_row("SELECT count(*) FROM epochs WHERE camera_id=?1 AND ai<>'' AND (confirmed=0 OR role='')", [id], |r| r.get(0))?;
    let model = detect::model_status(cfg).unwrap_or_default();
    for e in epochs_of(conn, id)? {
        if !analysis::needs_analysis(&e.role) {
            continue;
        }
        let ctx = EpochCtx::load(conn, &e.method.mp(), &e)?;
        let (t0, t1) = e.ts_range();
        let one = |sql: &str, h: &str| conn.query_row(sql, params![id, t0, t1, h], |r| r.get::<_, i64>(0));
        f.clips_need += one("SELECT count(*) FROM files WHERE camera_id=?1 AND missing=0 AND ts>=?2 AND ts<?3 AND ?4=?4", "")?;
        let done = one("SELECT count(*) FROM motion m JOIN files f ON f.camera_id=m.camera_id AND f.path=m.path AND f.missing=0 WHERE m.camera_id=?1 AND m.ts>=?2 AND m.ts<?3 AND m.hash=?4", &ctx.hash)?;
        f.clips_done += done;
        f.clips_stale += one("SELECT count(*) FROM motion WHERE camera_id=?1 AND ts>=?2 AND ts<?3 AND hash<>?4", &ctx.hash)?;
        f.profiles_left += !ctx.has_profile as i64;
        if detect::wants_detect(&e.role) && done > 0 {
            let dp = e.method.dp();
            let hash = detect::hash_for(&model, &dp, &ctx.hash);
            let left = detect::pending(conn, &e, &ctx.hash, &hash, true, &dp)?.len() as i64;
            let have = one("SELECT count(*) FROM detect WHERE camera_id=?1 AND ts>=?2 AND ts<?3 AND hash=?4", &hash)?;
            f.look_need += left + have;
            f.look_done += have;
            f.found += one("SELECT count(*) FROM detect WHERE camera_id=?1 AND ts>=?2 AND ts<?3 AND hash=?4 AND verdict IN ('person','animal')", &hash)?;
            f.unsure += one("SELECT count(*) FROM detect WHERE camera_id=?1 AND ts>=?2 AND ts<?3 AND hash=?4 AND verdict='unsure'", &hash)?;
        }
    }
    let mut st = conn.prepare("SELECT status, count(*), coalesce(sum(bytes),0) FROM blocks WHERE camera_id=?1 GROUP BY status")?;
    for r in st.query_map([id], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?, r.get::<_, i64>(2)?)))? {
        let (s, n, b) = r?;
        f.blocks += n;
        match s.as_str() {
            "new" | "later" => f.open_bytes += b,
            "approved" => {
                f.approved = n;
                f.approved_bytes = b;
                f.decided += n;
            }
            "quarantined" | "purged" => {
                f.freed += b;
                f.decided += n;
            }
            _ => f.decided += n,
        }
    }
    f.built = f.blocks > 0 || db::kv_get(conn, &format!("flow_built:{id}")).is_some();
    f.films = conn.query_row("SELECT count(*) FROM films WHERE camera_id=?1", [id], |r| r.get(0))?;
    (f.packed, f.packed_bytes) = conn.query_row("SELECT count(*), coalesce(sum(size-coalesce(new_size,size)),0) FROM convert_files WHERE camera_id=?1 AND state='done'", [id], |r| Ok((r.get(0)?, r.get(1)?)))?;
    Ok(f)
}

fn pct(done: i64, need: i64) -> i64 {
    if need <= 0 {
        return 0;
    }
    // Never "100 %" while something is left, never "0 %" when something is done.
    let p = done.clamp(0, need) * 100 / need;
    if done > 0 { p.max(1) } else { 0 }
}

/// One stop of the way. `state`: done | ready (the autopilot can go on) | you (the user's turn) | locked.
#[allow(clippy::too_many_arguments)]
fn stop(id: &str, icon: &str, title: &str, pct: i64, state: &str, sub: String, levels: &str, optional: bool) -> Value {
    json!({ "id": id, "icon": icon, "title": title, "pct": pct, "state": state, "sub": sub, "levels": levels, "optional": optional })
}

fn gb(b: i64) -> String {
    let g = b as f64 / 1024f64.powi(3);
    if g >= 1.0 { format!("{g:.1} ГБ") } else { format!("{:.0} МБ", b as f64 / 1024f64.powi(2)) }
}

fn stops(f: &Facts) -> Vec<Value> {
    let files = f.files > 0;
    let frames = files && f.frames_left == 0 && f.days > 0;
    let places = f.places > 0 && f.places_ok == f.places;
    let motion = places && f.clips_done >= f.clips_need && f.profiles_left == 0;
    let look = motion && f.look_done >= f.look_need;
    let junk = look && f.built && f.blocks > 0 && f.decided == f.blocks;
    let clean = look && f.built && f.blocks == 0;
    let st = |done: bool, open: bool, you: bool| if done { "done" } else if !open { "locked" } else if you { "you" } else { "ready" };
    vec![
        stop("files", "📂", "Файлы", if files { 100 } else { 0 }, st(files, true, false), if files { format!("{} · {}", f.files, gb(f.bytes)) } else { "нет списка".into() }, "math", false),
        stop("frames", "🖼️", "Кадры", pct(f.frames, f.days), st(frames, files, false), format!("{}/{} дней", f.frames, f.days), "math", false),
        stop(
            "places", "📍", "Места", if f.places == 0 { 0 } else { pct(f.places_ok, f.places) }, st(places, frames, f.places > 0),
            if f.places == 0 { "—".into() } else if places { format!("{}", f.places) } else if f.places_ai > 0 { format!("🤖 {} ждут вас", f.places_ai) } else { format!("{}/{}", f.places_ok, f.places) },
            "math,ai,you", false,
        ),
        stop("motion", "🏃", "Движение", if motion { 100 } else { pct(f.clips_done, f.clips_need).min(99) }, st(motion, places, false), if f.clips_need == 0 { "—".into() } else { format!("{}/{}", f.clips_done, f.clips_need) }, "math", false),
        stop(
            "beings", "🦊", "Люди и звери", if look { 100 } else { pct(f.look_done, f.look_need).min(99) }, st(look, motion, false),
            if f.look_done == 0 { "—".into() } else if f.unsure > 0 { format!("{} · ❓ {}", f.found, f.unsure) } else { format!("{} найдено", f.found) },
            "math,ai", false,
        ),
        stop(
            "junk", "🗂️", "Мусор", if clean { 100 } else { pct(f.decided, f.blocks) }, st(junk || clean, look || f.blocks > 0, f.built && f.blocks > f.decided),
            if clean { "мусора нет".into() } else if f.blocks == 0 { "—".into() } else { format!("{}/{} карточек", f.decided, f.blocks) },
            "math,ai,you", false,
        ),
        stop("film", "🎬", "Фильм", if f.films > 0 { 100 } else { 0 }, st(f.films > 0, frames, false), if f.films > 0 { format!("{}", f.films) } else { "—".into() }, "math", true),
        stop("convert", "🎞️", "Сжатие", 0, if junk || clean { "you" } else { "locked" }, if f.packed > 0 { format!("−{}", gb(f.packed_bytes)) } else { "H.265".into() }, "math,you", true),
    ]
}

/// The one thing to do now. `kind`: auto (one button starts the autopilot) | open (a screen) | move | done.
fn next(f: &Facts, cfg: &Config, live: bool) -> Value {
    let n = |id: &str, kind: &str, label: &str, why: String| json!({ "id": id, "kind": kind, "label": label, "why": why });
    if f.files == 0 {
        return n("files", "auto", "Начать", "Программа прочитает список файлов и возьмёт по кадру в день".into());
    }
    if f.frames_left > 0 || f.places == 0 {
        return n("frames", "auto", if f.frames == 0 { "Начать" } else { "Продолжить" }, format!("Осталось взять кадров: {}. Потом программа сама разложит их по местам", f.frames_left));
    }
    if f.places_ok < f.places {
        let left = f.places - f.places_ok;
        let ai = f.places_ai > 0;
        if !ai && db_ai_possible(cfg) {
            return n("places", "auto", "Спросить ИИ", format!("Мест без имени: {left}. ИИ предложит имена и зоны, вы проверите"));
        }
        return n("places", "open", if ai { "Проверить места" } else { "Назвать места" }, if ai { format!("🤖 предложил имена и зоны: {left}. Посмотрите и нажмите «Всё верно»") } else { format!("Где стояла камера? Мест: {left}") });
    }
    if f.profiles_left > 0 || f.clips_done < f.clips_need {
        return n("motion", "auto", if f.clips_done > 0 { "Продолжить" } else { "Искать движение" }, format!("Осталось клипов: {}. Можно закрывать и продолжать когда угодно", f.clips_need - f.clips_done));
    }
    if f.look_done < f.look_need {
        return n("beings", "auto", "Искать людей и зверей", format!("Осталось клипов: {}", f.look_need - f.look_done));
    }
    if !f.built {
        return n("junk", "auto", "Собрать мусор", "Клипы без событий склеятся в карточки".into());
    }
    if f.decided < f.blocks {
        return n("junk", "open", "Разобрать карточки", format!("Осталось {}, это {}", f.blocks - f.decided, gb(f.open_bytes)));
    }
    if f.approved > 0 && live {
        return n("junk", "move", "Перенести в карантин", format!("Одобрено {} блоков, {}. Из карантина всё можно вернуть", f.approved, gb(f.approved_bytes)));
    }
    if f.films == 0 && f.days >= 5 {
        return n("film", "auto", "Снять фильм", "Один кадр в день: жизнь места за минуту".into());
    }
    let why = if f.approved > 0 { format!("Решения сохранены ({}). Учебный режим: файлы не тронуты. Боевой режим включается в Настройках", gb(f.approved_bytes)) } else { "Берите следующую".into() };
    n("done", "done", "Готово", why)
}

fn db_ai_possible(cfg: &Config) -> bool {
    packs::executor_ready(cfg, &cfg.ai.executor).is_ok() && detect::model_status(cfg).is_ok()
}

/// Everything the page of a camera shows.
pub fn camera(conn: &Connection, cfg: &Config, id: i64) -> rusqlite::Result<Value> {
    let f = facts(conn, cfg, id)?;
    let name: String = conn.query_row("SELECT name FROM cameras WHERE id=?1", [id], |r| r.get(0))?;
    let list = stops(&f);
    let need: Vec<&Value> = list.iter().filter(|s| s["optional"] != true).collect();
    let total = need.iter().map(|s| s["pct"].as_i64().unwrap_or(0)).sum::<i64>() / need.len() as i64;
    // The day whose picture stands for the camera: the newest one in colour.
    let face: Option<i64> = conn
        .query_row("SELECT day FROM epoch_days WHERE camera_id=?1 AND state=1 ORDER BY (sat>=?2 AND bright>=?3) DESC, day DESC LIMIT 1", params![id, profiles::IR_SAT as f64, profiles::DARK_BRIGHT as f64], |r| r.get(0))
        .optional()?;
    Ok(json!({
        "id": id, "name": name, "files": f.files, "bytes": f.bytes, "first": f.first, "last": f.last, "face": face, "pct": total,
        "stops": list, "next": next(&f, cfg, cfg.cleanup.is_live()),
        "found": f.found, "unsure": f.unsure, "stale": f.clips_stale, "open_bytes": f.open_bytes, "approved": f.approved, "approved_bytes": f.approved_bytes, "freed": f.freed, "films": f.films,
    }))
}

// ---------------------------------------------------------------- places

/// The epochs of a camera with what the AI suggests and the cells of their zones.
pub fn places(conn: &Connection, id: i64) -> rusqlite::Result<Value> {
    let mut tl = profiles::timeline(conn, id)?;
    if let Some(list) = tl["epochs"].as_array_mut() {
        for e in list {
            let (ai, confirmed): (String, i64) = conn.query_row("SELECT ai, confirmed FROM epochs WHERE id=?1", [e["id"].as_i64()], |r| Ok((r.get(0)?, r.get(1)?)))?;
            let (walk, noise) = packs::cells_of(&e["zones"]);
            e["ai"] = serde_json::from_str(&ai).unwrap_or(Value::Null);
            e["walk"] = json!(walk);
            e["noise"] = json!(noise);
            e["ok"] = json!(confirmed == 1 && e["role"] != "");
        }
    }
    tl["curve"] = Value::Null;
    Ok(tl)
}

/// The user's word about places: names, roles, areas, "this is the previous place again".
pub fn save_places(conn: &Connection, items: &[Value]) -> Result<i64, String> {
    conn.execute_batch("BEGIN IMMEDIATE").map_err(e2s)?;
    let r = (|| {
        let mut n = 0;
        let list = |v: &Value| -> Option<Vec<String>> { v.as_array().map(|a| a.iter().filter_map(Value::as_str).map(String::from).collect()) };
        for it in items {
            let id = it["id"].as_i64().ok_or("место без номера")?;
            if it["same"] == true {
                continue;
            }
            let zones = match (list(&it["walk"]), list(&it["noise"])) {
                (Some(w), Some(q)) => Some(profiles::parse_zones(&packs::zones_of(&w, &q))?),
                _ => None,
            };
            let role = it["role"].as_str().unwrap_or("").to_string();
            if role.is_empty() {
                return Err("у места не выбран тип".into());
            }
            profiles::update(conn, id, profiles::Edit { name: it["name"].as_str().map(String::from), role: Some(role), note: None, no_cloud: it["no_cloud"].as_bool(), cloud_ok: None, zones })?;
            profiles::confirm(conn, id)?;
            n += 1;
        }
        for it in items.iter().filter(|i| i["same"] == true) {
            profiles::merge_into_previous(conn, it["id"].as_i64().unwrap_or(0))?;
            n += 1;
        }
        Ok(n)
    })();
    conn.execute_batch(if r.is_ok() { "COMMIT" } else { "ROLLBACK" }).map_err(e2s)?;
    r
}

// ---------------------------------------------------------------- cards

/// Blocks as cards: twelve moments each (the ones that moved the most first), the AI's words.
pub fn deck(conn: &Connection, camera: Option<i64>, limit: usize) -> rusqlite::Result<Value> {
    let mut st = conn.prepare(
        "SELECT b.id, c.name, b.camera_id, e.name, b.role, b.kind, b.t0, b.t1, b.clips, b.bytes, b.reason, b.status, b.unsure, b.pending_detect, b.ai, b.risk, b.keep_clips
         FROM blocks b JOIN cameras c ON c.id=b.camera_id LEFT JOIN epochs e ON e.id=b.epoch_id
         WHERE b.status IN ('new','later') AND (?1 IS NULL OR b.camera_id=?1) ORDER BY (b.status='later'), b.bytes DESC LIMIT ?2",
    )?;
    let mut cards: Vec<Value> = st
        .query_map(params![camera, limit as i64], |r| {
            Ok(json!({ "id": r.get::<_, i64>(0)?, "camera": r.get::<_, String>(1)?, "camera_id": r.get::<_, i64>(2)?, "place": r.get::<_, Option<String>>(3)?, "role": r.get::<_, String>(4)?, "kind": r.get::<_, String>(5)?,
                "t0": r.get::<_, i64>(6)?, "t1": r.get::<_, i64>(7)?, "clips": r.get::<_, i64>(8)?, "bytes": r.get::<_, i64>(9)?, "reason": r.get::<_, String>(10)?, "status": r.get::<_, String>(11)?,
                "unsure": r.get::<_, i64>(12)?, "pending": r.get::<_, i64>(13)?, "ai": serde_json::from_str::<Value>(&r.get::<_, String>(14)?).unwrap_or(Value::Null), "risk": r.get::<_, String>(15)?, "keep": r.get::<_, i64>(16)? }))
        })?
        .collect::<Result<_, _>>()?;
    let mut cl = conn.prepare(
        "SELECT bc.path, bc.ts, coalesce(m.peak,1.0), coalesce(m.zblob_max, m.blob_max, 0), bc.marked, coalesce(d.verdict,'') FROM block_clips bc
         LEFT JOIN motion m ON m.camera_id=bc.camera_id AND m.path=bc.path AND m.state=1
         LEFT JOIN detect d ON d.camera_id=bc.camera_id AND d.path=bc.path AND d.state=1
         WHERE bc.block_id=?1 AND bc.keep=0 ORDER BY bc.marked DESC, (coalesce(d.verdict,'') IN ('person','animal')) DESC, (coalesce(d.verdict,'')='unsure') DESC, 4 DESC",
    )?;
    for c in &mut cards {
        let all: Vec<Value> = cl
            .query_map([c["id"].as_i64()], |r| Ok(json!({ "path": r.get::<_, String>(0)?, "ts": r.get::<_, i64>(1)?, "t": r.get::<_, f64>(2)?, "blob": r.get::<_, f64>(3)?, "marked": r.get::<_, i64>(4)? == 1, "verdict": r.get::<_, String>(5)? })))?
            .collect::<Result<_, _>>()?;
        let marked = all.iter().filter(|m| m["marked"] == true).count();
        let hot = all.len().min(6.max(marked).min(12));
        let mut rest = all[hot..].to_vec();
        rest.sort_by_key(|m| m["ts"].as_i64());
        let mut m = all[..hot].to_vec();
        m.extend(spread(rest.len(), 12 - hot).into_iter().map(|i| rest[i].clone()));
        c["moments"] = json!(m);
        c["marked"] = json!(marked);
    }
    let (open, bytes): (i64, i64) = conn.query_row("SELECT count(*), coalesce(sum(bytes),0) FROM blocks WHERE status IN ('new','later') AND (?1 IS NULL OR camera_id=?1)", [camera], |r| Ok((r.get(0)?, r.get(1)?)))?;
    let (done, done_bytes): (i64, i64) = conn.query_row("SELECT count(*), coalesce(sum(CASE WHEN status<>'rejected' AND status<>'restored' THEN bytes ELSE 0 END),0) FROM blocks WHERE status NOT IN ('new','later') AND (?1 IS NULL OR camera_id=?1)", [camera], |r| Ok((r.get(0)?, r.get(1)?)))?;
    let (appr, appr_bytes): (i64, i64) = conn.query_row("SELECT count(*), coalesce(sum(bytes),0) FROM blocks WHERE status='approved' AND (?1 IS NULL OR camera_id=?1)", [camera], |r| Ok((r.get(0)?, r.get(1)?)))?;
    Ok(json!({ "cards": cards, "open": open, "open_bytes": bytes, "done": done, "done_bytes": done_bytes, "approved": appr, "approved_bytes": appr_bytes, "reasons": blocks::REJECT_REASONS.iter().map(|r| json!({ "id": r.0, "label": r.1 })).collect::<Vec<_>>() }))
}

// ---------------------------------------------------------------- doing a stage again

/// Forgets the results of a stage of one camera, so that it is done afresh. The database only: files on
/// the share are never touched, blocks already moved keep their history, answers of AI models stay paid
/// for. What the user typed in is copied to a backup first.
pub fn redo(conn: &Connection, cfg: &Config, id: i64, stage: &str) -> Result<String, String> {
    if !["frames", "places", "motion", "beings", "junk"].contains(&stage) {
        return Err("этот этап просто запускается ещё раз".into());
    }
    let _ = backup::write(conn, cfg, "redo");
    let run = |sql: &str| conn.execute(sql, [id]).map_err(e2s);
    conn.execute_batch("BEGIN IMMEDIATE").map_err(e2s)?;
    let r = (|| -> Result<String, String> {
        Ok(match stage {
            "frames" => {
                run("DELETE FROM epoch_days WHERE camera_id=?1")?;
                "Кадры будут взяты заново; места и имена остались"
            }
            "places" => {
                run("DELETE FROM epoch_rejects WHERE camera_id=?1")?;
                run("DELETE FROM epochs WHERE camera_id=?1")?;
                profiles::regenerate(conn, id, profiles::sens_get(conn, id)).map_err(e2s)?;
                "Границы мест найдены заново, имена и зоны сброшены (копия — в «Мастерской»)"
            }
            "motion" => {
                run("DELETE FROM motion WHERE camera_id=?1")?;
                run("DELETE FROM masks WHERE epoch_id IN (SELECT id FROM epochs WHERE camera_id=?1)")?;
                "Движение будет посчитано заново"
            }
            "beings" => {
                run("DELETE FROM detections WHERE detect_id IN (SELECT id FROM detect WHERE camera_id=?1)")?;
                run("DELETE FROM detect WHERE camera_id=?1")?;
                "Люди и звери будут найдены заново; ваши вердикты и ответы ИИ остались"
            }
            "junk" => {
                run("DELETE FROM decisions WHERE action<>'clip_verdict' AND block_id IN (SELECT id FROM blocks WHERE camera_id=?1 AND status IN ('approved','rejected','later'))")?;
                run("UPDATE blocks SET status='new', decided=NULL, except_marked=0 WHERE camera_id=?1 AND status IN ('approved','rejected','later')")?;
                conn.execute("DELETE FROM kv WHERE key=?1", [format!("flow_built:{id}")]).map_err(e2s)?;
                "Решения сняты, карточки снова открыты. Уже перенесённое в карантин возвращается оттуда"
            }
            _ => return Err("неизвестный этап".into()),
        }
        .to_string())
    })();
    conn.execute_batch(if r.is_ok() { "COMMIT" } else { "ROLLBACK" }).map_err(e2s)?;
    r
}

// ---------------------------------------------------------------- the autopilot

pub struct Opts {
    /// List the files of the camera again even if it is known.
    pub refresh: bool,
    /// Only this stage's part (a button on a stop of the way); everything otherwise.
    pub only: Option<String>,
}

fn unit(name: &str) -> Vec<Unit> {
    vec![Unit { name: name.into(), state: "working".into(), ..Default::default() }]
}

pub fn start(h: Handles, cfg: Config, db_path: PathBuf, id: i64, opts: Opts) -> Result<(), String> {
    analysis::check_ready(&cfg)?;
    let conn = db::open(&db_path).map_err(e2s)?;
    let name: String = conn.query_row("SELECT name FROM cameras WHERE id=?1", [id], |r| r.get(0)).map_err(|_| "камера не найдена".to_string())?;
    h.m.begin("camera", cfg.resources.workers.clamp(1, 8), 0, unit(&name))?;
    h.m.set_extra(json!({ "camera": name, "camera_id": id }));
    std::thread::spawn(move || {
        if cfg.resources.prevent_sleep {
            sys::keep_awake(true);
        }
        let r = run(&h, &cfg, &db_path, id, &name, &opts);
        sys::keep_awake(false);
        let notes = h.m.snapshot().notes;
        if let Ok(c) = db::open(&db_path) {
            let v = json!({ "at": db::now(), "error": r.as_ref().err(), "stopped": h.m.cancelled(), "notes": notes });
            let _ = db::kv_set(&c, &format!("flow_last:{id}"), &v.to_string());
        }
        h.m.end(r);
    });
    Ok(())
}

fn run(h: &Handles, cfg: &Config, db_path: &Path, id: i64, name: &str, opts: &Opts) -> Result<(), String> {
    let m = &h.m;
    let mut conn = db::open(db_path).map_err(e2s)?;
    let wants = |s: &str| opts.only.as_deref().is_none_or(|o| o == s);
    let me = Some(vec![name.to_string()]);
    let count = |conn: &Connection, sql: &str| conn.query_row(sql, [id], |r| r.get::<_, i64>(0)).map_err(e2s);

    // 📂 files
    let files = count(&conn, "SELECT files FROM cameras WHERE id=?1")?;
    if wants("files") && (files == 0 || opts.refresh) {
        m.restep("📂 Файлы", unit("список файлов"));
        indexer::start(h.index.clone(), cfg.clone(), db_path.to_path_buf(), me.clone())?;
        wait_other(m, &|| h.index.snapshot().running, &|| h.index.cancel.store(true, Ordering::SeqCst), &|| "читаю папки камеры…".into());
        let e = h.index.snapshot().error;
        if !e.is_empty() {
            return Err(format!("Файлы: {e}"));
        }
        if count(&conn, "SELECT files FROM cameras WHERE id=?1")? == 0 {
            return Err("У камеры нет клипов".into());
        }
    }
    if m.cancelled() {
        return Ok(());
    }

    // 🖼️ one frame per day, then the boundaries of places (mathematics)
    if wants("frames") && !epochs::pending_days(&conn, cfg, id, false).map_err(e2s)?.1.is_empty() {
        m.restep("🖼️ Кадры", unit("по кадру в день"));
        epochs::start(h.epochs.clone(), cfg.clone(), db_path.to_path_buf(), me, false)?;
        wait_other(m, &|| h.epochs.snapshot().running, &|| h.epochs.cancel.store(true, Ordering::SeqCst), &|| {
            let s = h.epochs.snapshot();
            m.state.lock().unwrap().todo = s.todo;
            m.state.lock().unwrap().done = s.done;
            format!("{}/{}", s.done, s.todo)
        });
        let e = h.epochs.snapshot().error;
        if !e.is_empty() {
            return Err(format!("Кадры: {e}"));
        }
    }
    if m.cancelled() {
        return Ok(());
    }
    if count(&conn, "SELECT count(*) FROM epochs WHERE camera_id=?1")? == 0 && count(&conn, "SELECT count(*) FROM epoch_days WHERE camera_id=?1 AND state=1")? > 0 {
        profiles::regenerate(&conn, id, profiles::sens_get(&conn, id)).map_err(e2s)?;
    }

    // 📍 places: names and areas from an AI, then the user's word
    let mut gate: Option<Gate> = None;
    let f = facts(&conn, cfg, id).map_err(e2s)?;
    if f.places_ok < f.places {
        let fresh = count(&conn, "SELECT count(*) FROM epochs WHERE camera_id=?1 AND ai='' AND (confirmed=0 OR role='')")?;
        if wants("places") && (fresh > 0 || opts.only.is_some()) {
            ai_step(m, cfg, &conn, id, "scenes", "📍 Места", &mut gate)?;
        }
        if opts.only.is_none() {
            m.note("👤 Дальше нужны вы: проверьте места".into());
        }
        return Ok(());
    }

    // 🏃 motion: noise masks first, then every clip
    let eps: Vec<analysis::EpochInfo> = epochs_of(&conn, id).map_err(e2s)?.into_iter().filter(|e| analysis::needs_analysis(&e.role)).collect();
    let units = |list: &[analysis::EpochInfo]| -> Vec<Unit> { list.iter().map(|e| Unit { name: e.label(), id: e.id, state: "queued".into(), ..Default::default() }).collect() };
    let mut changed = false;
    if wants("motion") {
        let mut bare = Vec::new();
        for e in &eps {
            if !EpochCtx::load(&conn, &e.method.mp(), e).map_err(e2s)?.has_profile {
                bare.push(e.clone());
            }
        }
        if !bare.is_empty() {
            for e in bare.iter_mut() {
                e.pend = e.end;
                db::kv_set(&conn, &format!("prof_end:{}", e.id), &e.end.to_string()).map_err(e2s)?;
            }
            m.restep("🏃 Движение: что шумит", units(&bare));
            analysis::run_profile(m, cfg, db_path, &motion::Params::default(), &bare).map_err(|e| format!("Профиль: {e}"))?;
            changed = true;
        }
        if m.cancelled() {
            return Ok(());
        }
        // The masks are part of the epoch's fingerprint: read it again after they have been built.
        let eps = epochs_of(&conn, id).map_err(e2s)?.into_iter().filter(|e| analysis::needs_analysis(&e.role)).collect::<Vec<_>>();
        if !eps.is_empty() {
            m.restep("🏃 Движение", units(&eps));
            analysis::run_motion(m, cfg, db_path, &motion::Params::default(), eps, &MotionOpts { scope: Scope::All, limit: None, only_stale: false, since: None }).map_err(|e| format!("Движение: {e}"))?;
            changed |= m.snapshot().done > 0;
        }
    }
    if m.cancelled() {
        return Ok(());
    }

    // 🦊 people and animals: the local detector, then an AI for the doubtful ones
    if wants("beings") {
        match detect::model_status(cfg) {
            Err(e) => m.note(format!("⚠️ Поиск людей и зверей пропущен: {e}")),
            Ok(model) => {
                db::kv_set(&conn, "detect_model_id", &model).map_err(e2s)?;
                let eps: Vec<_> = epochs_of(&conn, id).map_err(e2s)?.into_iter().filter(|e| detect::wants_detect(&e.role)).collect();
                if !eps.is_empty() {
                    m.restep("🦊 Люди и звери", units(&eps));
                    detect::run_detect(m, cfg, db_path, &model, eps.clone(), &detect::DetOpts { limit: None, samples: true, only_stale: false, since: None }).map_err(|e| format!("Люди и звери: {e}"))?;
                    changed |= m.snapshot().done > 0;
                    if !m.cancelled() && facts(&conn, cfg, id).map_err(e2s)?.unsure > 0 {
                        ai_step(m, cfg, &conn, id, "clips", "🦊 Спорные клипы", &mut gate)?;
                    }
                    for e in &eps {
                        changed |= learn::ai_apply_epoch(&conn, e).map_err(e2s)? > 0;
                    }
                }
            }
        }
    }
    if m.cancelled() {
        return Ok(());
    }

    // 🗂️ junk: cards from the clips nothing was found in, a second look of an AI, then the user
    if wants("junk") {
        let key = format!("flow_built:{id}");
        if changed || opts.only.is_some() || db::kv_get(&conn, &key).is_none() {
            m.restep("🗂️ Мусор", unit("собираю карточки"));
            blocks::build(&mut conn, Some(&[id]))?;
            db::kv_set(&conn, &key, &db::now().to_string()).map_err(e2s)?;
        }
        if count(&conn, "SELECT count(*) FROM blocks WHERE camera_id=?1 AND status IN ('new','later') AND ai='' AND kind<>'whole'")? > 0 && !m.cancelled() {
            ai_step(m, cfg, &conn, id, "blocks", "🗂️ Второй взгляд на мусор", &mut gate)?;
        }
    }
    if m.cancelled() {
        return Ok(());
    }

    // 🎬 a film of the days, once
    if wants("film") && (opts.only.is_some() || count(&conn, "SELECT count(*) FROM films WHERE camera_id=?1")? == 0) {
        m.restep("🎬 Фильм", unit("один кадр в день"));
        if let Err(e) = films::make(m, cfg, &conn, id, films::What::Days { hd: false }) {
            m.note(format!("🎬 {e}"));
        }
    }
    if opts.only.is_none() && count(&conn, "SELECT count(*) FROM blocks WHERE camera_id=?1 AND status IN ('new','later')")? > 0 {
        m.note("👤 Дальше нужны вы: разберите карточки".into());
    }
    Ok(())
}

/// Prepares the packs of a kind and, when the settings allow it, asks the chosen model. Whatever goes
/// wrong is a note, not an end: the user can always do the same by hand or in a Claude Code chat.
fn ai_step(m: &StageJob, cfg: &Config, conn: &Connection, id: i64, kind: &str, label: &str, gate: &mut Option<Gate>) -> Result<(), String> {
    m.restep(&format!("{label}: готовлю кадры"), unit("проверка на людей на этом ПК"));
    let gate = gate.get_or_insert_with(|| Gate::open(cfg));
    let made = match packs::build(m, cfg, conn, id, kind, gate) {
        Ok(x) => x,
        Err(e) => {
            m.note(format!("🤖 {e}"));
            return Ok(());
        }
    };
    if !made.note.is_empty() {
        m.note(format!("🤖 {}", made.note));
    }
    if made.locked > 0 {
        m.note(format!("🔒 Осталось на этом ПК (может быть человек): {} кадров", made.locked));
    }
    if made.packs.is_empty() || m.cancelled() {
        return Ok(());
    }
    let ex = cfg.ai.executor.as_str();
    if let Err(why) = packs::executor_ready(cfg, ex) {
        m.note(format!("📦 Пакетов для ИИ: {} ({} картинок). {why}: дайте их Claude Code или решите сами", made.packs.len(), made.images));
        return Ok(());
    }
    m.restep(&format!("{label}: спрашиваю ИИ"), unit(ex));
    m.add_todo(made.packs.len() as u64);
    for p in made.packs {
        if m.cancelled() {
            break;
        }
        let r = packs::ask(cfg, conn, p, ex);
        m.tick(0, r.is_ok(), None);
        if let Err(e) = r {
            m.note(format!("🤖 {ex}: {e}"));
            break;
        }
    }
    Ok(())
}

// ---------------------------------------------------------------- the travel kit

/// Cameras that fit into `gib`: small ones first, so that as many as possible come along.
pub fn travel(conn: &Connection, gib: f64) -> rusqlite::Result<Value> {
    let mut rows: Vec<(String, i64, i64, Option<i64>, Option<i64>)> = conn.prepare("SELECT name,files,bytes,first_ts,last_ts FROM cameras WHERE files>0 ORDER BY bytes")?.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)))?.collect::<Result<_, _>>()?;
    rows.sort_by_key(|r| r.2);
    let cap = (gib.clamp(0.1, 100_000.0) * 1024f64.powi(3)) as i64;
    let mut sum = 0;
    let list: Vec<Value> = rows
        .into_iter()
        .map(|(name, files, bytes, a, b)| {
            // A camera with a handful of clips teaches nothing about the method.
            let take = files >= 50 && sum + bytes <= cap;
            if take {
                sum += bytes;
            }
            json!({ "name": name, "files": files, "bytes": bytes, "first": a, "last": b, "take": take })
        })
        .collect();
    Ok(json!({ "cameras": list, "bytes": sum, "cap": cap }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state<'a>(v: &'a [Value], id: &str) -> &'a str {
        v.iter().find(|s| s["id"] == id).unwrap()["state"].as_str().unwrap()
    }

    #[test]
    fn the_way_opens_step_by_step_and_always_names_one_next_thing() {
        let mut cfg = Config::default();
        cfg.ai.cloud = "off".into();
        let mut f = Facts::default();
        assert_eq!((state(&stops(&f), "files"), state(&stops(&f), "junk")), ("ready", "locked"));
        assert_eq!(next(&f, &cfg, false)["kind"], "auto");
        f = Facts { files: 100, days: 10, frames: 4, frames_left: 6, ..f };
        assert_eq!((state(&stops(&f), "frames"), state(&stops(&f), "places")), ("ready", "locked"));
        f = Facts { frames: 10, frames_left: 0, places: 2, ..f };
        assert_eq!((state(&stops(&f), "places"), next(&f, &cfg, false)["label"].as_str()), ("you", Some("Назвать места")));
        f.places_ai = 2;
        assert_eq!(next(&f, &cfg, false)["label"], "Проверить места");
        f = Facts { places_ok: 2, places_ai: 0, clips_need: 100, clips_done: 99, ..f };
        let s = stops(&f);
        assert_eq!((state(&s, "motion"), next(&f, &cfg, false)["id"].as_str()), ("ready", Some("motion")));
        f = Facts { clips_done: 100, look_need: 7, look_done: 0, ..f };
        assert_eq!(next(&f, &cfg, false)["id"], "beings");
        f = Facts { look_done: 7, ..f };
        assert_eq!(next(&f, &cfg, false)["label"], "Собрать мусор");
        f = Facts { built: true, blocks: 3, decided: 1, ..f };
        assert_eq!((state(&stops(&f), "junk"), next(&f, &cfg, false)["kind"].as_str()), ("you", Some("open")));
        f = Facts { decided: 3, approved: 2, films: 1, ..f };
        assert_eq!((next(&f, &cfg, false)["kind"].as_str(), next(&f, &cfg, true)["kind"].as_str()), (Some("done"), Some("move")), "files move in the live mode only");
        assert_eq!((pct(999, 1000), pct(1, 1000), pct(0, 5), pct(5, 5)), (99, 1, 0, 100));
    }

    #[test]
    fn the_users_word_is_written_and_a_repeated_place_joins_the_previous_one() {
        let conn = db::open_memory();
        conn.execute("INSERT INTO cameras(id,name,files,bytes,first_ts,last_ts) VALUES(1,'c',5,50,8640000,12960000)", []).unwrap();
        for (id, d, o) in [(1, 100, "first"), (2, 120, "auto"), (3, 140, "auto")] {
            conn.execute("INSERT INTO epochs(id,camera_id,start_day,origin,created,updated) VALUES(?1,1,?2,?3,0,0)", params![id, d, o]).unwrap();
        }
        let bad = [json!({ "id": 1, "name": "Двор", "role": "garden" }), json!({ "id": 2, "name": "x", "role": "" })];
        assert!(save_places(&conn, &bad).is_err());
        let role: String = conn.query_row("SELECT role FROM epochs WHERE id=1", [], |r| r.get(0)).unwrap();
        assert_eq!(role, "", "all or nothing");
        let ok = [json!({ "id": 1, "name": "Двор", "role": "garden", "walk": ["B2", "C2"], "noise": ["A1"] }), json!({ "id": 2, "same": true }), json!({ "id": 3, "name": "Детская", "role": "nursery" })];
        assert_eq!(save_places(&conn, &ok).unwrap(), 3);
        let rows = profiles::load_epochs(&conn, 1).unwrap();
        assert_eq!(rows.iter().map(|e| (e.id, e.role.as_str(), e.confirmed)).collect::<Vec<_>>(), [(1, "garden", true), (3, "nursery", true)]);
        assert!(rows[0].zones.contains("plausible") && rows[0].zones.contains("noise"));
    }

    #[test]
    fn doing_a_stage_again_never_touches_what_has_moved() {
        let conn = db::open_memory();
        let mut cfg = Config::default();
        let tmp = std::env::temp_dir().join(format!("camclean-redo-{}", std::process::id()));
        cfg.storage.backups = tmp.display().to_string();
        conn.execute("INSERT INTO cameras(id,name) VALUES(1,'c')", []).unwrap();
        for (id, s) in [(1, "approved"), (2, "quarantined"), (3, "rejected")] {
            conn.execute("INSERT INTO blocks(id,camera_id,epoch_id,role,kind,t0,t1,clips,bytes,reason,status,params,method,created) VALUES(?1,1,1,'garden','calm',0,1,1,1,'t',?2,'p','b1',0)", params![id, s]).unwrap();
        }
        redo(&conn, &cfg, 1, "junk").unwrap();
        let st: Vec<String> = conn.prepare("SELECT status FROM blocks ORDER BY id").unwrap().query_map([], |r| r.get(0)).unwrap().map(|x| x.unwrap()).collect();
        assert_eq!(st, ["new", "quarantined", "new"]);
        assert!(redo(&conn, &cfg, 1, "convert").is_err());
        assert_eq!(std::fs::read_dir(&tmp).unwrap().count(), 2, "a copy is made before anything is forgotten");
        let _ = std::fs::remove_dir_all(tmp);
    }

    #[test]
    fn the_travel_kit_takes_small_cameras_first_and_keeps_to_the_limit() {
        let conn = db::open_memory();
        let g = 1i64 << 30;
        for (i, (n, files, b)) in [("big", 1000, 50 * g), ("mid", 1000, 6 * g), ("small", 1000, 3 * g), ("stub", 3, 1)].iter().enumerate() {
            conn.execute("INSERT INTO cameras(id,name,files,bytes) VALUES(?1,?2,?3,?4)", params![i as i64 + 1, n, files, b]).unwrap();
        }
        let v = travel(&conn, 10.0).unwrap();
        let take: Vec<&str> = v["cameras"].as_array().unwrap().iter().filter(|c| c["take"] == true).map(|c| c["name"].as_str().unwrap()).collect();
        assert_eq!((take, v["bytes"].as_i64()), (vec!["small", "mid"], Some(9 * g)));
    }
}
