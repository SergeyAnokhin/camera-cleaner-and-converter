//! "What has been done": a short feed built from what the program already records (decisions, quarantine
//! batches, finished stages, packages for Claude Code). No new table: the feed can never disagree with the data.

use crate::web::{ApiResult, Shared};
use crate::{exchange, web::with_db};
use axum::extract::{Query, State};
use axum::routing::get;
use axum::{Json, Router};
use rusqlite::Connection;
use serde_json::{json, Value};
use std::collections::HashMap;

pub fn routes() -> Router<Shared> {
    Router::new().route("/api/events", get(events))
}

fn gib(bytes: i64) -> String {
    let g = bytes as f64 / 1_073_741_824.0;
    if g >= 10.0 {
        format!("{g:.0} ГиБ")
    } else if g >= 0.1 {
        format!("{g:.1} ГиБ").replace('.', ",")
    } else {
        format!("{:.0} МиБ", bytes as f64 / 1_048_576.0)
    }
}

fn stage_name(kind: &str) -> Option<&'static str> {
    Some(match kind {
        "index" => "индексация архива",
        "epochs" => "эпохи камер",
        "motion" => "движение",
        "detect" => "поиск людей и зверей",
        "blocks" => "поиск блоков мусора",
        "convert" => "пережатие в H.265",
        _ => return None,
    })
}

/// Newest first: `(time, icon, text)`.
pub fn collect(conn: &Connection, cfg: &crate::config::Config, limit: usize) -> rusqlite::Result<Vec<(i64, &'static str, String)>> {
    let mut out: Vec<(i64, &'static str, String)> = Vec::new();
    let mut st = conn.prepare("SELECT at, action, clips, bytes FROM decisions ORDER BY at DESC LIMIT ?1")?;
    for r in st.query_map([limit as i64], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, i64>(2)?, r.get::<_, i64>(3)?)))?.flatten() {
        let (at, action, clips, bytes) = r;
        out.push(match action.as_str() {
            "approve" => (at, "✅", format!("одобрен блок: {}, {} клипов", gib(bytes), clips)),
            "approve_except" => (at, "✅", format!("одобрен блок с исключениями: {}", gib(bytes))),
            "reject" => (at, "🚫", "блок отклонён: клипы остаются".to_string()),
            _ => (at, "⏳", "блок отложен".to_string()),
        });
    }
    let mut st = conn.prepare("SELECT state, dry, bytes, moved, done_at, restored_at, purged_at, created, kind FROM quarantine_batches ORDER BY created DESC LIMIT ?1")?;
    type Batch = (String, i64, i64, i64, Option<i64>, Option<i64>, Option<i64>, i64, String);
    for b in st.query_map([limit as i64], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?, r.get(7)?, r.get(8)?)))?.flatten() {
        let b: Batch = b;
        if b.1 != 0 {
            out.push((b.7, "🧪", "пробный прогон переноса (ничего не тронуто)".to_string()));
            continue;
        }
        let what = if b.8 == "convert" { "оригиналы пережатых клипов" } else { "клипы блока" };
        if let Some(t) = b.4 {
            out.push((t, "🗑️", format!("в карантин перенесено: {what}, {} клипов, {}", b.3, gib(b.2))));
        }
        if let Some(t) = b.5 {
            out.push((t, "↩️", format!("возвращено из карантина: {} клипов", b.3)));
        }
        if let Some(t) = b.6 {
            out.push((t, "🧹", format!("удалено окончательно: {}", gib(b.2))));
        }
    }
    let mut st = conn.prepare("SELECT kind, finished, state FROM runs WHERE finished IS NOT NULL ORDER BY finished DESC LIMIT ?1")?;
    for r in st.query_map([limit as i64], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?, r.get::<_, String>(2)?)))?.flatten() {
        if let (Some(name), "done") = (stage_name(&r.0), r.2.as_str()) {
            out.push((r.1, "⚙️", format!("этап завершён: {name}")));
        }
    }
    for p in exchange::list(cfg) {
        let kind = match p["kind"].as_str() {
            Some("report") => "отчёт по архиву",
            Some("boundaries") => "границы эпох",
            _ => "роли и зоны",
        };
        if let Some(t) = p["created"].as_i64() {
            out.push((t, "📤", format!("пакет для Claude Code подготовлен: {kind}")));
        }
        if let Some(t) = exchange::imported_at(cfg, p["id"].as_str().unwrap_or("")) {
            out.push((t, "📥", format!("ответ Claude Code принят в черновики: {kind}")));
        }
    }
    out.extend(crate::boundaries::feed(conn, cfg));
    out.extend(crate::applybatch::events(conn));
    out.sort_by_key(|e| std::cmp::Reverse(e.0));
    out.truncate(limit);
    Ok(out)
}

async fn events(State(app): State<Shared>, Query(q): Query<HashMap<String, String>>) -> ApiResult {
    let limit = q.get("limit").and_then(|s| s.parse::<usize>().ok()).unwrap_or(15).clamp(1, 100);
    let cfg = app.cfg.read().unwrap().clone();
    let list = with_db(&app, move |conn| collect(conn, &cfg, limit)).await?;
    let v: Vec<Value> = list.into_iter().map(|(at, ic, text)| json!({ "at": at, "ic": ic, "text": text })).collect();
    Ok(Json(json!({ "events": v })))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes_read_naturally() {
        assert_eq!(gib(4_509_715_661), "4,2 ГиБ");
        assert_eq!(gib(34_570_946_077), "32 ГиБ");
        assert_eq!(gib(52_428_800), "50 МиБ");
    }

    #[test]
    fn the_feed_merges_sources_newest_first_and_hides_nothing_done() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE decisions (id INTEGER PRIMARY KEY, at INTEGER, action TEXT, clips INTEGER, bytes INTEGER);
             CREATE TABLE quarantine_batches (id INTEGER PRIMARY KEY, state TEXT, dry INTEGER, bytes INTEGER, moved INTEGER, done_at INTEGER, restored_at INTEGER, purged_at INTEGER, created INTEGER, kind TEXT);
             CREATE TABLE runs (id INTEGER PRIMARY KEY, kind TEXT, finished INTEGER, state TEXT);
             INSERT INTO decisions VALUES (1, 100, 'approve', 12, 4509715661), (2, 300, 'reject', 3, 10);
             INSERT INTO quarantine_batches VALUES (1,'purged',0,4509715661,12,150,NULL,400,90,'block'), (2,'dry',1,0,0,NULL,NULL,NULL,500,'block');
             INSERT INTO runs VALUES (1,'index',200,'done'), (2,'index',250,'error'), (3,'unknown_kind',260,'done');",
        )
        .unwrap();
        let mut cfg = crate::config::Config::default();
        cfg.storage.cache = std::env::temp_dir().join(format!("camclean-ev-{}", std::process::id())).display().to_string();
        let list = collect(&conn, &cfg, 20).unwrap();
        let times: Vec<i64> = list.iter().map(|e| e.0).collect();
        assert_eq!(times, vec![500, 400, 300, 200, 150, 100]);
        assert!(list.iter().any(|e| e.2.contains("4,2 ГиБ")));
        assert!(list.iter().all(|e| !e.2.contains("unknown_kind")), "an unfamiliar stage is not shown, a failed one is not 'done'");
        assert_eq!(collect(&conn, &cfg, 2).unwrap().len(), 2);
    }
}
