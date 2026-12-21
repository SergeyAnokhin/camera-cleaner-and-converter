//! HTTP handlers of the "no people in the frame" check and its sheet (see `emptygate.rs`): the status of an epoch, the
//! check itself, the frames for the sheet, the user's confirmation. Nothing here sends anything anywhere: the senders
//! (`exchange`, `boundaries`, `zones_api`) ask `emptygate::gate_for_epoch` themselves at the moment of sending.
//! Every POST needs the `X-Camclean` header like the rest of the API, so a web page cannot confirm a sheet by itself.

use crate::web::{bad, internal, ApiResult, Shared};
use crate::{db, emptygate};
use axum::extract::{Path, State};
use axum::http::{header, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::Value;

pub fn routes() -> Router<Shared> {
    Router::new()
        .route("/api/empty/{epoch}", get(status))
        .route("/api/empty/{epoch}/check", post(check))
        .route("/api/empty/{epoch}/approve", post(approve))
        .route("/api/empty/{epoch}/frame/{day}", get(frame))
}

async fn status(State(app): State<Shared>, Path(epoch): Path<i64>) -> ApiResult {
    let cfg = app.cfg.read().unwrap().clone();
    let v = crate::web::with_db(&app, move |conn| Ok(emptygate::status_json(conn, &cfg, epoch))).await?;
    Ok(Json(v))
}

/// Looks at the epoch's frames with the local model (up to a couple of minutes on this PC) and returns the new status.
async fn check(State(app): State<Shared>, Path(epoch): Path<i64>) -> ApiResult {
    let cfg = app.cfg.read().unwrap().clone();
    let v = tokio::task::spawn_blocking(move || -> Result<Value, String> {
        let conn = db::open(std::path::Path::new(&cfg.storage.db)).map_err(|e| e.to_string())?;
        emptygate::run_epoch(&conn, &cfg, epoch)?;
        Ok(emptygate::status_json(&conn, &cfg, epoch))
    })
    .await
    .map_err(internal)?
    .map_err(bad)?;
    Ok(Json(v))
}

/// "Отправить" on the sheet: these days (what the user left after taking some off) are confirmed.
async fn approve(State(app): State<Shared>, Path(epoch): Path<i64>, Json(v): Json<Value>) -> ApiResult {
    let days: Vec<i64> = v.get("days").and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_i64).collect()).unwrap_or_default();
    let cfg = app.cfg.read().unwrap().clone();
    let out = tokio::task::spawn_blocking(move || -> Result<Value, String> {
        let conn = db::open(std::path::Path::new(&cfg.storage.db)).map_err(|e| e.to_string())?;
        emptygate::approve(&conn, &cfg, epoch, &days)?;
        Ok(emptygate::status_json(&conn, &cfg, epoch))
    })
    .await
    .map_err(internal)?
    .map_err(bad)?;
    Ok(Json(out))
}

/// A frame of the sheet: only one that passed the check and is unchanged (what the user sees is what would go out).
async fn frame(State(app): State<Shared>, Path((epoch, day)): Path<(i64, i64)>) -> Response {
    let cfg = app.cfg.read().unwrap().clone();
    let r = tokio::task::spawn_blocking(move || -> Result<Vec<u8>, String> {
        let conn = db::open(std::path::Path::new(&cfg.storage.db)).map_err(|e| e.to_string())?;
        emptygate::sheet_frame(&conn, &cfg, epoch, day)
    })
    .await;
    match r {
        Ok(Ok(b)) => ([(header::CONTENT_TYPE, HeaderValue::from_static("image/jpeg")), (header::CACHE_CONTROL, HeaderValue::from_static("no-store"))], b).into_response(),
        Ok(Err(e)) => (StatusCode::NOT_FOUND, e).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}
