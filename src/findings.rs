//! Screen "Находки": clips in which the detector found a person or an animal (or could not
//! decide), most important first (docs/methods.md, "Важность того, что в кадре").

use crate::{ai, yolo};
use rusqlite::{types::Value as Sql, Connection};
use serde_json::{json, Value};
use std::collections::HashMap;

/// Importance levels shown in the gallery (the `prio` column of `detect`).
pub const PRIO: &[(i64, &str, &str)] = &[
    (1, "🔴", "хищники и вредители (звери у курятника, ловушки)"),
    (2, "🟠", "люди"),
    (3, "🟡", "домашние и дикие звери, спорное"),
    (4, "⚪", "птицы (не повод оставлять клип)"),
];

pub fn flag_text(flags: &str) -> Vec<&'static str> {
    flags
        .split(',')
        .filter_map(|f| match f {
            "species" => Some("вид зверя неизвестен (в базе YOLO нет лисы, ласки, ежа)"),
            "weak" => Some("слабая уверенность детектора"),
            "night_blob" => Some("ночное пятно на земле в зоне зверей"),
            _ => None,
        })
        .collect()
}

/// Filters of the screen (`camera`, `epoch`, `cls`, `prio`, `birds`, `rooms`, `offset`, `limit`).
struct Filter {
    where_sql: String,
    args: Vec<Sql>,
}

fn base_filter(q: &HashMap<String, String>) -> Filter {
    let mut w = vec!["d.state=1".to_string()];
    let args: Vec<Sql> = Vec::new();
    // Verdicts that are findings; birds only on request.
    let mut verdicts = vec!["d.verdict IN ('person','animal','unsure')".to_string()];
    if q.get("birds").map(|s| s == "1").unwrap_or(false) {
        verdicts.push("d.verdict='bird'".into());
    }
    // Doubtful clips an AI found empty: on request, to check the AI.
    if q.get("ai_none").map(|s| s == "1").unwrap_or(false) {
        verdicts.push("(d.verdict='none' AND d.src NOT IN ('','yolo'))".into());
    }
    w.push(format!("({})", verdicts.join(" OR ")));
    // People in the family rooms are expected: hidden by default.
    if q.get("rooms").map(|s| s != "1").unwrap_or(true) {
        w.push("NOT (d.verdict='person' AND e.role IN ('nursery','room'))".into());
    }
    Filter { where_sql: w.join(" AND "), args }
}

fn with_user_filters(mut f: Filter, q: &HashMap<String, String>, skip: &str) -> Filter {
    if skip != "camera" {
        if let Some(c) = q.get("camera").filter(|s| !s.is_empty()) {
            f.where_sql += " AND c.name=?";
            f.args.push(Sql::Text(c.clone()));
        }
    }
    if skip != "epoch" {
        if let Some(e) = q.get("epoch").and_then(|s| s.parse::<i64>().ok()) {
            f.where_sql += " AND d.epoch_id=?";
            f.args.push(Sql::Integer(e));
        }
    }
    if skip != "cls" {
        match q.get("cls").map(String::as_str) {
            Some("") | None => {}
            Some("unsure") => f.where_sql += " AND d.verdict='unsure'",
            Some("none") => f.where_sql += " AND d.verdict='none'",
            Some(c) => {
                f.where_sql += " AND d.cls=?";
                f.args.push(Sql::Text(c.to_string()));
            }
        }
    }
    if skip != "src" {
        if let Some(c) = q.get("src").filter(|s| !s.is_empty()) {
            f.where_sql += " AND d.src=?";
            f.args.push(Sql::Text(c.clone()));
        }
    }
    if skip != "prio" {
        if let Some(p) = q.get("prio").and_then(|s| s.parse::<i64>().ok()) {
            f.where_sql += " AND d.prio=?";
            f.args.push(Sql::Integer(p));
        }
    }
    f
}

const FROM: &str = "FROM detect d JOIN cameras c ON c.id=d.camera_id LEFT JOIN epochs e ON e.id=d.epoch_id";

fn facet(conn: &Connection, q: &HashMap<String, String>, skip: &str, expr: &str, label: &str) -> rusqlite::Result<Vec<Value>> {
    let f = with_user_filters(base_filter(q), q, skip);
    let sql = format!("SELECT {expr}, {label}, count(*) {FROM} WHERE {} GROUP BY {expr} ORDER BY count(*) DESC LIMIT 60", f.where_sql);
    let mut st = conn.prepare(&sql)?;
    let v = st
        .query_map(rusqlite::params_from_iter(f.args.iter()), |r| Ok(json!({ "key": r.get::<_, Sql>(0).map(sql_json)?, "label": r.get::<_, Option<String>>(1)?, "n": r.get::<_, i64>(2)? })))?
        .collect::<Result<_, _>>();
    v
}

fn sql_json(v: Sql) -> Value {
    match v {
        Sql::Integer(i) => json!(i),
        Sql::Real(f) => json!(f),
        Sql::Text(s) => json!(s),
        _ => Value::Null,
    }
}

pub fn list(conn: &Connection, q: &HashMap<String, String>) -> rusqlite::Result<Value> {
    let limit: i64 = q.get("limit").and_then(|s| s.parse().ok()).unwrap_or(48).clamp(1, 200);
    let offset: i64 = q.get("offset").and_then(|s| s.parse().ok()).unwrap_or(0).max(0);
    let f = with_user_filters(base_filter(q), q, "");
    let total: i64 = conn.query_row(&format!("SELECT count(*) {FROM} WHERE {}", f.where_sql), rusqlite::params_from_iter(f.args.iter()), |r| r.get(0))?;
    // Trophies: wild animals first, then pets, then what nobody has named yet; people last.
    let order = if q.get("trophies").is_some_and(|s| s == "1") {
        "CASE d.verdict WHEN 'animal' THEN d.cls IN ('cat','dog') WHEN 'unsure' THEN 2 ELSE 3 END,"
    } else {
        ""
    };
    // The block a clip sits in (a proposal still open or already in quarantine), and whether it would be deleted.
    let sql = format!(
        "SELECT d.id,d.camera_id,c.name,d.path,d.ts,d.epoch_id,e.name,e.role,d.verdict,d.cls,d.conf,d.t,d.x0,d.y0,d.x1,d.y1,d.prio,d.flags,
                (SELECT b.id || ':' || b.status || ':' || bc.keep FROM block_clips bc JOIN blocks b ON b.id=bc.block_id
                  WHERE bc.camera_id=d.camera_id AND bc.path=d.path AND b.status IN ('new','later','approved','quarantined','rejected') ORDER BY b.id DESC LIMIT 1)
                , d.src, d.ai_note, d.yolo,
                (SELECT a.provider || ':' || a.cls || ':' || coalesce(a.conf,0) || ':' || coalesce(a.species,'') FROM ai_verdicts a
                  WHERE a.camera_id=d.camera_id AND a.path=d.path AND a.provider<>'user' ORDER BY a.id DESC LIMIT 1)
         {FROM} WHERE {} ORDER BY {order} d.prio, d.conf DESC, d.ts DESC LIMIT {limit} OFFSET {offset}",
        f.where_sql
    );
    let mut st = conn.prepare(&sql)?;
    let items: Vec<Value> = st
        .query_map(rusqlite::params_from_iter(f.args.iter()), |r| {
            let flags: String = r.get(17)?;
            let block: Option<String> = r.get(18)?;
            let block = block.map(|b| {
                let mut it = b.split(':');
                (it.next().and_then(|x| x.parse::<i64>().ok()), it.next().unwrap_or("").to_string(), it.next() == Some("0"))
            });
            let cls: Option<String> = r.get(9)?;
            Ok(json!({
                "id": r.get::<_, i64>(0)?, "camera_id": r.get::<_, i64>(1)?, "camera": r.get::<_, String>(2)?, "p": r.get::<_, String>(3)?, "ts": r.get::<_, i64>(4)?,
                "epoch_id": r.get::<_, i64>(5)?, "epoch": r.get::<_, Option<String>>(6)?, "role": r.get::<_, Option<String>>(7)?,
                "verdict": r.get::<_, String>(8)?, "cls": cls.clone(), "cls_ru": cls.as_deref().map(ai::cls_ru),
                "conf": r.get::<_, Option<f64>>(10)?, "t": r.get::<_, Option<f64>>(11)?,
                "box": match (r.get::<_, Option<f64>>(12)?, r.get::<_, Option<f64>>(13)?, r.get::<_, Option<f64>>(14)?, r.get::<_, Option<f64>>(15)?) { (Some(a), Some(b), Some(c), Some(d)) => json!([a, b, c, d]), _ => Value::Null },
                "prio": r.get::<_, i64>(16)?, "flags": flag_text(&flags), "block": block.as_ref().and_then(|b| b.0), "block_status": block.as_ref().map(|b| b.1.clone()), "in_deleted_part": block.as_ref().map(|b| b.2).unwrap_or(false),
                "src": r.get::<_, Option<String>>(19)?.unwrap_or_else(|| "yolo".into()), "ai_note": r.get::<_, Option<String>>(20)?,
                "yolo": r.get::<_, Option<String>>(21)?.and_then(|y| serde_json::from_str::<Value>(&y).ok()).map(|y| json!({ "verdict": y["verdict"], "cls_ru": y["cls"].as_str().map(ai::cls_ru), "conf": y["conf"] })),
                "last_ai": r.get::<_, Option<String>>(22)?.map(|s| {
                    let mut it = s.splitn(4, ':');
                    let (p, c, cf, sp) = (it.next().unwrap_or(""), it.next().unwrap_or(""), it.next().and_then(|x| x.parse::<f64>().ok()), it.next().unwrap_or(""));
                    json!({ "provider": p, "cls": c, "cls_ru": ai::class_label(c), "conf": cf, "species": sp })
                }),
            }))
        })?
        .collect::<Result<_, _>>()?;
    let by_prio = facet(conn, q, "prio", "d.prio", "CAST(d.prio AS TEXT)")?;
    let by_cls = facet(conn, q, "cls", "CASE WHEN d.verdict IN ('unsure','none') THEN d.verdict ELSE d.cls END", "CASE WHEN d.verdict IN ('unsure','none') THEN d.verdict ELSE d.cls END")?;
    let by_src = facet(conn, q, "src", "d.src", "d.src")?;
    let by_camera = facet(conn, q, "camera", "c.name", "c.name")?;
    let by_epoch = facet(conn, q, "epoch", "d.epoch_id", "c.name || ' · ' || coalesce(nullif(e.name,''), 'эпоха')")?;
    Ok(json!({
        "total": total, "offset": offset, "limit": limit, "items": items,
        "facets": { "prio": by_prio, "cls": by_cls, "camera": by_camera, "epoch": by_epoch, "src": by_src },
        "prio": PRIO.iter().map(|p| json!({ "id": p.0, "icon": p.1, "text": p.2 })).collect::<Vec<_>>(),
        "classes": yolo::CLASSES.iter().map(|c| json!({ "id": c.1, "ru": c.2 })).chain(
            ["fox", "weasel", "marten", "rat", "mouse", "hedgehog", "hare", "chicken", "predator", "wild", "pet"].iter().map(|c| json!({ "id": c, "ru": ai::cls_ru(c) }))).collect::<Vec<_>>(),
        "ai_classes": ai::CLASSES.iter().filter(|c| c.0 != "unclear").map(|c| json!({ "id": c.0, "icon": c.1, "ru": c.2 })).collect::<Vec<_>>(),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn db() -> Connection {
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch(
            "CREATE TABLE cameras(id INTEGER PRIMARY KEY, name TEXT);
             CREATE TABLE epochs(id INTEGER PRIMARY KEY, name TEXT, role TEXT);
             CREATE TABLE blocks(id INTEGER PRIMARY KEY, status TEXT);
             CREATE TABLE block_clips(block_id INTEGER, camera_id INTEGER, path TEXT, keep INTEGER);
             CREATE TABLE detect(id INTEGER PRIMARY KEY, camera_id INTEGER, path TEXT, ts INTEGER, epoch_id INTEGER, state INTEGER, verdict TEXT, cls TEXT, conf REAL, t REAL, x0 REAL, y0 REAL, x1 REAL, y1 REAL, prio INTEGER, flags TEXT, src TEXT NOT NULL DEFAULT 'yolo', yolo TEXT, ai_note TEXT);
             CREATE TABLE ai_verdicts(id INTEGER PRIMARY KEY, camera_id INTEGER, path TEXT, provider TEXT, cls TEXT, conf REAL, species TEXT);
             INSERT INTO cameras VALUES (1,'camA'),(2,'camB');
             INSERT INTO epochs VALUES (10,'yard','garden'),(11,'kids','nursery');
             INSERT INTO blocks VALUES (5,'new');
             INSERT INTO block_clips VALUES (5,1,'a/2.mp4',0);
             INSERT INTO detect(id,camera_id,path,ts,epoch_id,state,verdict,cls,conf,t,x0,y0,x1,y1,prio,flags) VALUES
               (1,1,'a/1.mp4',100,10,1,'animal','cat',0.8,3,0.1,0.1,0.2,0.2,1,''),
               (2,1,'a/2.mp4',200,10,1,'person','person',0.7,4,0.3,0.3,0.4,0.6,2,''),
               (3,2,'b/3.mp4',300,11,1,'person','person',0.9,4,0.3,0.3,0.4,0.6,2,''),
               (4,2,'b/4.mp4',400,10,1,'bird','bird',0.9,4,0.3,0.3,0.4,0.6,4,''),
               (5,2,'b/5.mp4',500,10,1,'unsure',NULL,NULL,NULL,NULL,NULL,NULL,NULL,3,'night_blob');
             INSERT INTO detect(id,camera_id,path,ts,epoch_id,state,verdict,cls,conf,prio,flags,src,yolo) VALUES
               (6,1,'a/6.mp4',600,10,1,'none',NULL,0.9,9,'species','ollama','{\"verdict\":\"unsure\",\"cls\":\"sheep\",\"conf\":0.5,\"prio\":1}');
             INSERT INTO ai_verdicts VALUES (1,1,'a/6.mp4','ollama','bird',0.9,'chicken');",
        )
        .unwrap();
        c
    }

    fn q(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs.iter().map(|(a, b)| (a.to_string(), b.to_string())).collect()
    }

    #[test]
    fn the_gallery_is_ordered_by_importance_and_hides_birds_and_family_rooms_by_default() {
        let v = list(&db(), &q(&[])).unwrap();
        let ids: Vec<i64> = v["items"].as_array().unwrap().iter().map(|i| i["id"].as_i64().unwrap()).collect();
        assert_eq!(ids, vec![1, 2, 5], "predator first, then the person, then the doubtful; no bird, no child's room");
        assert_eq!(v["total"], 3);
        let with_all = list(&db(), &q(&[("birds", "1"), ("rooms", "1")])).unwrap();
        assert_eq!(with_all["total"], 5);
    }

    #[test]
    fn filters_narrow_the_list_and_facets_keep_the_other_options() {
        let v = list(&db(), &q(&[("camera", "camA")])).unwrap();
        assert_eq!(v["total"], 2);
        let cams: Vec<_> = v["facets"]["camera"].as_array().unwrap().iter().map(|c| c["key"].as_str().unwrap().to_string()).collect();
        assert!(cams.contains(&"camB".to_string()), "the camera facet ignores the camera filter itself");
        let u = list(&db(), &q(&[("cls", "unsure")])).unwrap();
        assert_eq!(u["total"], 1);
        assert_eq!(u["items"][0]["flags"][0], "ночное пятно на земле в зоне зверей");
    }

    #[test]
    fn clips_an_ai_found_empty_are_shown_on_request_with_their_source() {
        assert_eq!(list(&db(), &q(&[])).unwrap()["total"], 3, "hidden by default");
        let v = list(&db(), &q(&[("ai_none", "1")])).unwrap();
        assert_eq!(v["total"], 4);
        let it = v["items"].as_array().unwrap().iter().find(|i| i["id"] == 6).unwrap();
        assert_eq!(it["src"], "ollama");
        assert_eq!(it["yolo"]["cls_ru"], "овца");
        assert_eq!(it["last_ai"]["cls"], "bird");
        assert_eq!(list(&db(), &q(&[("ai_none", "1"), ("src", "ollama")])).unwrap()["total"], 1);
    }

    #[test]
    fn a_finding_knows_its_block_and_whether_it_is_in_the_deleted_part() {
        let v = list(&db(), &q(&[])).unwrap();
        let person = v["items"].as_array().unwrap().iter().find(|i| i["id"] == 2).unwrap();
        assert_eq!(person["block"], 5);
        assert_eq!(person["in_deleted_part"], true);
        let cat = v["items"].as_array().unwrap().iter().find(|i| i["id"] == 1).unwrap();
        assert!(cat["block"].is_null());
    }
}
