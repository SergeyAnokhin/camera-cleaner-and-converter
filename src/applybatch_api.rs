//! HTTP handlers of the screen "Разобрать ответы Claude" (see `applybatch.rs`): the feed of cards, the batch, the way back,
//! the re-run after zones, the pictures of a package. Nothing here changes an epoch except `apply` and `rollback`, and `apply`
//! refuses what the user never opened.

use crate::applybatch::{self, Req};
use crate::web::{bad, internal, ApiResult, Shared};
use crate::{db, exchange, learn};
use axum::extract::{Path, State};
use axum::http::{header, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::{json, Value};
use std::path::PathBuf;

pub fn routes() -> Router<Shared> {
    Router::new()
        .route("/api/claude/feed", get(feed))
        .route("/api/claude/apply", post(apply))
        .route("/api/claude/rollback", post(rollback))
        .route("/api/claude/recount", post(recount))
        .route("/api/exchange/{id}/pic/{name}", get(pic))
}

async fn feed(State(app): State<Shared>) -> ApiResult {
    let cfg = app.cfg.read().unwrap().clone();
    let v = tokio::task::spawn_blocking(move || -> Result<Value, String> {
        let conn = db::open(std::path::Path::new(&cfg.storage.db)).map_err(|e| e.to_string())?;
        applybatch::feed(&conn, &cfg)
    })
    .await
    .map_err(internal)?
    .map_err(bad)?;
    Ok(Json(v))
}

/// The cards the user marked. The server asks again about each of them: was it opened, is it from this package, is the boundary where it was.
async fn apply(State(app): State<Shared>, Json(v): Json<Value>) -> ApiResult {
    let reqs: Vec<Req> = v.get("items").and_then(Value::as_array).ok_or_else(|| bad("нет списка карточек"))?.iter().map(Req::from_json).collect::<Result<_, _>>().map_err(bad)?;
    let cfg = app.cfg.read().unwrap().clone();
    let res = tokio::task::spawn_blocking(move || -> Result<Value, String> {
        let conn = db::open(std::path::Path::new(&cfg.storage.db)).map_err(|e| e.to_string())?;
        applybatch::apply(&conn, &cfg, &reqs)
    })
    .await
    .map_err(internal)?
    .map_err(bad)?;
    Ok(Json(res))
}

async fn rollback(State(app): State<Shared>, Json(v): Json<Value>) -> ApiResult {
    let id = v.get("batch").and_then(Value::as_i64).ok_or_else(|| bad("нужен номер пачки"))?;
    let force = v.get("force").and_then(Value::as_bool).unwrap_or(false);
    let cfg = app.cfg.read().unwrap().clone();
    let res = tokio::task::spawn_blocking(move || -> Result<Value, String> {
        let conn = db::open(std::path::Path::new(&cfg.storage.db)).map_err(|e| e.to_string())?;
        applybatch::rollback(&conn, &cfg, id, force)
    })
    .await
    .map_err(internal)?
    .map_err(bad)?;
    Ok(Json(res))
}

/// «Пересчитать движение и блоки сейчас»: the re-run of the epochs whose zones were just applied, one after another in one job.
/// Only on the user's word; when the analysis is busy the records stay pending for the usual button.
async fn recount(State(app): State<Shared>, Json(v): Json<Value>) -> ApiResult {
    let ids: Vec<i64> = v.get("epoch_ids").and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_i64).collect()).unwrap_or_default();
    if ids.is_empty() {
        return Err(bad("нет эпох для пересчёта"));
    }
    crate::stage_api::busy_analysis(&app)?;
    let (cfg, job) = (app.cfg.read().unwrap().clone(), app.sjob.clone());
    let db_path = PathBuf::from(&cfg.storage.db);
    let (runs, left) = tokio::task::spawn_blocking(move || learn::start_rerun_queue(job, cfg, db_path, &ids)).await.map_err(internal)?.map_err(bad)?;
    Ok(Json(json!({ "ok": true, "runs": runs, "left_out": left })))
}

/// A frame of a package (a fixed shape of names, from the `frames` folder of a valid package only).
async fn pic(State(app): State<Shared>, Path((id, name)): Path<(String, String)>) -> Response {
    if !applybatch::pic_ok(&name) {
        return (StatusCode::NOT_FOUND, "no such picture").into_response();
    }
    let cfg = app.cfg.read().unwrap().clone();
    let Ok(dir) = exchange::dir_of(&cfg, &id) else { return (StatusCode::NOT_FOUND, "no such package").into_response() };
    let path = dir.join("frames").join(&name);
    match tokio::task::spawn_blocking(move || std::fs::read(path)).await {
        Ok(Ok(bytes)) => ([(header::CONTENT_TYPE, HeaderValue::from_static("image/jpeg")), (header::CACHE_CONTROL, HeaderValue::from_static("private, max-age=600"))], bytes).into_response(),
        _ => (StatusCode::NOT_FOUND, "no picture").into_response(),
    }
}
