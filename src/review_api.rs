//! HTTP handlers of the queue "На проверку ИИ": the list, the frames, a run through Gemini (or the
//! local model), an analysis posted by Claude from a chat, dismissing, and the manifest for a chat.

use crate::providers::{Gemini, Ollama, Provider};
use crate::web::{bad, internal, with_db, ApiErr, ApiResult, Shared};
use crate::{db, review};
use axum::extract::{Path, Query, State};
use axum::http::{header, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use rusqlite::params;
use serde_json::{json, Value};
use std::collections::HashMap;

pub fn routes() -> Router<Shared> {
    Router::new()
        .route("/api/review", get(list))
        .route("/api/review/frame/{id}", get(frame))
        .route("/api/review/frames", post(frames))
        .route("/api/review/analyze", post(analyze))
        .route("/api/review/export", post(export))
        .route("/api/review/{id}/analysis", post(post_analysis))
        .route("/api/review/{id}/state", post(set_state))
}

/// The queue (new clips are collected first: cheap, and only from what the detector and the AI already said).
async fn list(State(app): State<Shared>, Query(q): Query<HashMap<String, String>>) -> ApiResult {
    let cfg = app.cfg.read().unwrap().clone();
    let state = match q.get("state").map(String::as_str) {
        Some("dismissed") => "dismissed",
        Some("all") => "all",
        _ => "new",
    };
    let limit: i64 = q.get("limit").and_then(|s| s.parse().ok()).unwrap_or(60).clamp(1, 200);
    let offset: i64 = q.get("offset").and_then(|s| s.parse().ok()).unwrap_or(0).max(0);
    let v = with_db(&app, move |conn| {
        let added = review::collect(conn, 300)?;
        let mut v = review::list(conn, &cfg, state, limit, offset)?;
        v["added"] = json!(added);
        v["dir"] = json!(review::dir(&cfg).display().to_string());
        Ok(v)
    })
    .await?;
    Ok(Json(v))
}

async fn frame(State(app): State<Shared>, Path(id): Path<i64>) -> Response {
    let cfg = app.cfg.read().unwrap().clone();
    let _permit = app.thumb_sem.acquire().await;
    let r = tokio::task::spawn_blocking(move || -> Result<Vec<u8>, String> {
        let conn = db::open(std::path::Path::new(&cfg.storage.db)).map_err(|e| e.to_string())?;
        let p = review::make_frame(&cfg, &conn, id)?;
        std::fs::read(p).map_err(|e| e.to_string())
    })
    .await;
    match r {
        Ok(Ok(b)) => ([(header::CONTENT_TYPE, HeaderValue::from_static("image/jpeg")), (header::CACHE_CONTROL, HeaderValue::from_static("private, max-age=3600"))], b).into_response(),
        Ok(Err(e)) => (StatusCode::NOT_FOUND, e).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}

/// Makes the frames that are missing (at most `limit` per call: the clips are read from the share).
/// `only_leaving`: only items whose frame may leave the PC (for the folder a chat session works through).
fn make_missing(cfg: &crate::config::Config, conn: &rusqlite::Connection, limit: usize, only_leaving: bool) -> Result<(usize, usize, Vec<String>), String> {
    let ids: Vec<i64> = conn
        .prepare("SELECT id FROM review_queue WHERE state='new' ORDER BY prio, ts DESC")
        .and_then(|mut s| s.query_map([], |r| r.get(0)).and_then(|r| r.collect::<Result<Vec<_>, _>>()))
        .map_err(|e| e.to_string())?;
    let allowed = |id: i64| !only_leaving || review::item_info(conn, id).ok().flatten().is_some_and(|(epoch, _, person)| review::leave_refusal(conn, cfg, epoch, person).is_none());
    let missing: Vec<i64> = ids.into_iter().filter(|id| !review::frame_file(cfg, *id).exists() && allowed(*id)).collect();
    let (mut made, mut errors) = (0, Vec::new());
    for id in missing.iter().take(limit) {
        match review::make_frame(cfg, conn, *id) {
            Ok(_) => made += 1,
            Err(e) => errors.push(format!("{id}: {e}")),
        }
    }
    let left = missing.len().saturating_sub(made + errors.len());
    Ok((made, left, errors))
}

async fn frames(State(app): State<Shared>, body: Option<Json<Value>>) -> ApiResult {
    let limit = body.and_then(|Json(v)| v.get("limit").and_then(Value::as_u64)).unwrap_or(20).clamp(1, 60) as usize;
    let cfg = app.cfg.read().unwrap().clone();
    let r = tokio::task::spawn_blocking(move || -> Result<Value, String> {
        let conn = db::open(std::path::Path::new(&cfg.storage.db)).map_err(|e| e.to_string())?;
        let (made, left, errors) = make_missing(&cfg, &conn, limit, false)?;
        Ok(json!({ "ok": true, "made": made, "left": left, "errors": errors }))
    })
    .await
    .map_err(internal)?
    .map_err(bad)?;
    Ok(Json(r))
}

/// Frames and `queue.json` for a chat: "разбери очередь в cache/review".
async fn export(State(app): State<Shared>) -> ApiResult {
    let cfg = app.cfg.read().unwrap().clone();
    let r = tokio::task::spawn_blocking(move || -> Result<Value, String> {
        let conn = db::open(std::path::Path::new(&cfg.storage.db)).map_err(|e| e.to_string())?;
        let (made, left, errors) = make_missing(&cfg, &conn, 40, true)?;
        let path = review::write_manifest(&conn, &cfg)?;
        Ok(json!({ "ok": true, "made": made, "left": left, "errors": errors, "manifest": path.display().to_string(), "dir": review::dir(&cfg).display().to_string() }))
    })
    .await
    .map_err(internal)?
    .map_err(bad)?;
    Ok(Json(r))
}

/// Runs up to 10 queued clips through a model. "auto" and "gemini" use the cloud only for items that
/// may leave the PC (the usual gate: cloud on, epoch allowed, no person, key, budget); the others
/// are skipped, never quietly sent to the slow local model. "ollama" runs on this PC for anything.
async fn analyze(State(app): State<Shared>, Json(v): Json<Value>) -> ApiResult {
    let ids: Vec<i64> = v.get("ids").and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_i64).collect()).unwrap_or_default();
    if ids.is_empty() || ids.len() > 10 {
        return Err(bad("нужно от 1 до 10 номеров (ids)"));
    }
    let want = v.get("provider").and_then(Value::as_str).unwrap_or("auto").to_string();
    if !["auto", "gemini", "ollama"].contains(&want.as_str()) {
        return Err(bad("provider: auto, gemini или ollama"));
    }
    let cfg = app.cfg.read().unwrap().clone();
    let res = tokio::task::spawn_blocking(move || -> Result<Value, String> {
        let conn = db::open(std::path::Path::new(&cfg.storage.db)).map_err(|e| e.to_string())?;
        let mut out = Vec::new();
        let mut gemini: Option<Result<Gemini, String>> = None;
        let mut ollama: Option<Result<Ollama, String>> = None;
        for id in ids {
            let item = |ok: bool, text: String| json!({ "id": id, "ok": ok, "text": text });
            let Some((epoch, role, person)) = review::item_info(&conn, id).map_err(|e| e.to_string())? else {
                out.push(item(false, "нет такого элемента".into()));
                continue;
            };
            let blocker = crate::zones_api::cloud_blocker(&conn, &cfg, epoch).or_else(|| review::leave_refusal(&conn, &cfg, epoch, person));
            let cloud = match want.as_str() {
                "ollama" => false,
                _ => match &blocker {
                    None => true,
                    Some(b) => {
                        out.push(item(false, format!("пропущено: в облако нельзя ({b})")));
                        continue;
                    }
                },
            };
            let frame = match review::make_frame(&cfg, &conn, id) {
                Ok(p) => std::fs::read(p).map_err(|e| e.to_string()),
                Err(e) => Err(e),
            };
            let jpeg = match frame {
                Ok(j) => j,
                Err(e) => {
                    out.push(item(false, format!("кадр не получен: {e}")));
                    continue;
                }
            };
            let p: &dyn Provider = if cloud {
                match gemini.get_or_insert_with(|| Gemini::connect(&cfg)) {
                    Ok(g) => g,
                    Err(e) => {
                        out.push(item(false, e.clone()));
                        continue;
                    }
                }
            } else {
                match ollama.get_or_insert_with(|| Ollama::connect(&cfg.ai.ollama)) {
                    Ok(o) => o,
                    Err(e) => {
                        out.push(item(false, e.clone()));
                        continue;
                    }
                }
            };
            let logged = crate::ailog::Logged { inner: p, cfg: &cfg, kind: "review" };
            let r = review::analyze(&conn, &logged, id, &jpeg, &role);
            if cloud {
                // Counted in the budget like every cloud request; `clips` = 0 marks a question that is not about a grid.
                let (state, cost, err) = match &r {
                    Ok(_) => ("ok", conn.query_row("SELECT cost_eur FROM review_analysis ORDER BY id DESC LIMIT 1", [], |x| x.get::<_, f64>(0)).unwrap_or(0.0), None),
                    Err(e) => ("error", 0.0, Some(e.clone())),
                };
                let _ = conn.execute(
                    "INSERT INTO ai_requests(provider,model,state,clips,hash,est_eur,cost_eur,err,at) VALUES('gemini',?1,?2,0,?3,?4,?4,?5,?6)",
                    params![p.model(), state, format!("review:{}:{id}", review::PROMPT_VER), cost, err, db::now()],
                );
            }
            match r {
                Ok(a) => out.push(json!({ "id": id, "ok": true, "provider": p.id(), "cls": a.cls, "text": a.description })),
                Err(e) => out.push(item(false, e)),
            }
        }
        Ok(json!({ "ok": true, "results": out }))
    })
    .await
    .map_err(internal)?
    .map_err(bad)?;
    Ok(Json(res))
}

/// An analysis made elsewhere (Claude in a chat, by the manifest). Validated like a model's answer.
async fn post_analysis(State(app): State<Shared>, Path(id): Path<i64>, Json(v): Json<Value>) -> ApiResult {
    let a = review::parse_analysis(&v).ok_or_else(|| bad("нужен class (person, predator, wild, pet, poultry, bird, noise, nothing, unclear)"))?;
    let source = match v.get("source").and_then(Value::as_str) {
        Some("claude") | None => "claude",
        Some(_) => return Err(bad("source: можно только claude")),
    };
    let n = with_db(&app, move |conn| {
        if review::item_info(conn, id)?.is_none() {
            return Ok(None);
        }
        Ok(Some(review::store(conn, id, source, "claude", &a, None)?))
    })
    .await?;
    match n {
        Some(n) => Ok(Json(json!({ "ok": true, "analysis": n }))),
        None => Err(ApiErr(StatusCode::NOT_FOUND, "нет такого элемента очереди".into())),
    }
}

async fn set_state(State(app): State<Shared>, Path(id): Path<i64>, Json(v): Json<Value>) -> ApiResult {
    let state = match v.get("state").and_then(Value::as_str) {
        Some("dismissed") => "dismissed",
        Some("new") => "new",
        _ => return Err(bad("state: new или dismissed")),
    };
    with_db(&app, move |conn| conn.execute("UPDATE review_queue SET state=?2 WHERE id=?1", params![id, state])).await?;
    Ok(Json(json!({ "ok": true })))
}
