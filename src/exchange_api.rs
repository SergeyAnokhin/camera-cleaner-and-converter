//! HTTP handlers of the bridge with Claude Code (see `exchange.rs`): make a package, list packages,
//! read an answer, turn the accepted rows into drafts. Nothing here changes an epoch.

use crate::web::{bad, internal, ApiResult, Shared};
use crate::{db, exchange};
use axum::extract::{Path, State};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::{json, Value};
use std::path::PathBuf;

pub fn routes() -> Router<Shared> {
    Router::new()
        .route("/api/exchange/candidates", get(candidates))
        .route("/api/exchange/list", get(list))
        .route("/api/exchange/create", post(create))
        .route("/api/exchange/{id}", get(detail))
        .route("/api/exchange/{id}/import", post(import))
}

async fn candidates(State(app): State<Shared>) -> ApiResult {
    let cfg = app.cfg.read().unwrap().clone();
    let v = crate::web::with_db(&app, move |conn| exchange::candidates(conn, &cfg)).await?;
    Ok(Json(json!({ "epochs": v })))
}

async fn list(State(app): State<Shared>) -> ApiResult {
    let cfg = app.cfg.read().unwrap().clone();
    let v = tokio::task::spawn_blocking(move || exchange::list(&cfg)).await.map_err(internal)?;
    Ok(Json(json!({ "packages": v })))
}

async fn create(State(app): State<Shared>, Json(v): Json<Value>) -> ApiResult {
    let kind = v.get("kind").and_then(Value::as_str).unwrap_or("epochs").to_string();
    let ids: Vec<i64> = v.get("epoch_ids").and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_i64).collect()).unwrap_or_default();
    let roleless = v.get("include_roleless").and_then(Value::as_bool).unwrap_or(false);
    let cfg = app.cfg.read().unwrap().clone();
    let db_path = PathBuf::from(&cfg.storage.db);
    let res = tokio::task::spawn_blocking(move || -> Result<Value, String> {
        let conn = db::open(&db_path).map_err(|e| e.to_string())?;
        match kind.as_str() {
            "epochs" => exchange::create_epochs(&conn, &cfg, &ids, roleless),
            "report" => exchange::create_report(&conn, &cfg),
            _ => Err("kind: epochs или report".into()),
        }
    })
    .await
    .map_err(internal)?
    .map_err(bad)?;
    Ok(Json(res))
}

async fn detail(State(app): State<Shared>, Path(id): Path<String>) -> ApiResult {
    let cfg = app.cfg.read().unwrap().clone();
    let v = tokio::task::spawn_blocking(move || exchange::detail(&cfg, &id)).await.map_err(internal)?.map_err(bad)?;
    Ok(Json(v))
}

async fn import(State(app): State<Shared>, Path(id): Path<String>, Json(v): Json<Value>) -> ApiResult {
    let ids: Vec<i64> = v.get("epoch_ids").and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_i64).collect()).unwrap_or_default();
    if ids.is_empty() {
        return Err(bad("не выбрано ни одной эпохи"));
    }
    let cfg = app.cfg.read().unwrap().clone();
    let db_path = PathBuf::from(&cfg.storage.db);
    let res = tokio::task::spawn_blocking(move || -> Result<Value, String> {
        let conn = db::open(&db_path).map_err(|e| e.to_string())?;
        exchange::import(&conn, &cfg, &id, &ids)
    })
    .await
    .map_err(internal)?
    .map_err(bad)?;
    Ok(Json(res))
}
