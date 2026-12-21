//! HTTP handlers of the bridge with Claude Code (see `exchange.rs`): make a package, list packages,
//! read an answer, turn the accepted rows into drafts. Nothing here changes an epoch.

use crate::web::{bad, internal, ApiResult, Shared};
use crate::{boundaries, db, exchange, profiles};
use axum::extract::{Path, State};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::{json, Value};
use std::path::PathBuf;

pub fn routes() -> Router<Shared> {
    Router::new()
        .route("/api/exchange/candidates", get(candidates))
        .route("/api/exchange/boundary_candidates", get(boundary_candidates))
        .route("/api/exchange/{id}/boundary/{epoch}/accept", post(boundary_accept))
        .route("/api/exchange/{id}/boundary/{epoch}/reject", post(boundary_reject))
        .route("/api/exchange/list", get(list))
        .route("/api/exchange/create", post(create))
        .route("/api/exchange/{id}", get(detail))
        .route("/api/exchange/{id}/import", post(import))
}

async fn candidates(State(app): State<Shared>, axum::extract::Query(q): axum::extract::Query<std::collections::HashMap<String, String>>) -> ApiResult {
    let cfg = app.cfg.read().unwrap().clone();
    let all = q.get("all").is_some_and(|v| v == "1");
    let v = crate::web::with_db(&app, move |conn| exchange::candidates_all(conn, &cfg, all)).await?;
    Ok(Json(json!({ "epochs": v })))
}

/// Cameras with their boundaries: how many may go into a package of the kind `boundaries`.
async fn boundary_candidates(State(app): State<Shared>) -> ApiResult {
    let cfg = app.cfg.read().unwrap().clone();
    let v = tokio::task::spawn_blocking(move || -> Result<Vec<Value>, String> {
        let conn = db::open(std::path::Path::new(&cfg.storage.db)).map_err(|e| e.to_string())?;
        boundaries::candidates(&conn, &cfg)
    })
    .await
    .map_err(internal)?
    .map_err(bad)?;
    Ok(Json(json!({ "cameras": v })))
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
    let cameras: Vec<i64> = v.get("camera_ids").and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_i64).collect()).unwrap_or_default();
    let parent = v.get("parent").and_then(Value::as_str).map(str::to_string);
    let cfg = app.cfg.read().unwrap().clone();
    let db_path = PathBuf::from(&cfg.storage.db);
    let res = tokio::task::spawn_blocking(move || -> Result<Value, String> {
        let conn = db::open(&db_path).map_err(|e| e.to_string())?;
        match kind.as_str() {
            "epochs" => exchange::create_epochs(&conn, &cfg, &ids, roleless),
            "report" => exchange::create_report(&conn, &cfg),
            "boundaries" => boundaries::create_for(&conn, &cfg, &cameras),
            // the second round: the days Claude asked for in the answer of the package `parent`
            "boundaries_more" => {
                let parent = parent.ok_or("не указан исходный пакет")?;
                let need = boundaries::need_of(&cfg, &parent)?;
                if need.is_empty() {
                    return Err("в ответе нет просьбы о дополнительных кадрах".into());
                }
                boundaries::create_more(&conn, &cfg, &parent, &need)
            }
            _ => Err("kind: epochs, report или boundaries".into()),
        }
    })
    .await
    .map_err(internal)?
    .map_err(bad)?;
    Ok(Json(res))
}

async fn detail(State(app): State<Shared>, Path(id): Path<String>) -> ApiResult {
    let cfg = app.cfg.read().unwrap().clone();
    let v = tokio::task::spawn_blocking(move || -> Result<Value, String> {
        let mut v = exchange::detail(&cfg, &id)?;
        if v["kind"] == "boundaries" {
            let conn = db::open(std::path::Path::new(&cfg.storage.db)).map_err(|e| e.to_string())?;
            boundaries::enrich(&conn, &cfg, &id, &mut v)?;
        } else if v["kind"] == "epochs" {
            let conn = db::open(std::path::Path::new(&cfg.storage.db)).map_err(|e| e.to_string())?;
            exchange::enrich_alarm(&conn, &mut v);
        }
        Ok(v)
    })
    .await
    .map_err(internal)?
    .map_err(bad)?;
    Ok(Json(v))
}

/// "Принять" one boundary of an answer: the existing merge / move (nothing for `keep`), then the profile is exported again.
async fn boundary_accept(State(app): State<Shared>, Path((id, epoch)): Path<(String, i64)>) -> ApiResult {
    let cfg = app.cfg.read().unwrap().clone();
    let res = tokio::task::spawn_blocking(move || -> Result<Value, String> {
        let conn = db::open(std::path::Path::new(&cfg.storage.db)).map_err(|e| e.to_string())?;
        let cam = boundaries::accept(&conn, &cfg, &id, epoch)?;
        let export = match profiles::export_camera(&conn, &cfg, cam) {
            Ok(p) => json!({ "ok": true, "path": p.display().to_string() }),
            Err(e) => json!({ "ok": false, "error": e }),
        };
        Ok(json!({ "ok": true, "export": export }))
    })
    .await
    .map_err(internal)?
    .map_err(bad)?;
    Ok(Json(res))
}

/// "Отклонить": nothing is changed in the epochs, the draft is dropped.
async fn boundary_reject(State(app): State<Shared>, Path((id, epoch)): Path<(String, i64)>) -> ApiResult {
    let cfg = app.cfg.read().unwrap().clone();
    tokio::task::spawn_blocking(move || -> Result<(), String> {
        let conn = db::open(std::path::Path::new(&cfg.storage.db)).map_err(|e| e.to_string())?;
        boundaries::reject(&conn, &cfg, &id, epoch)
    })
    .await
    .map_err(internal)?
    .map_err(bad)?;
    Ok(Json(json!({ "ok": true })))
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
        if exchange::kind_of(&cfg, &id).as_deref() == Some("boundaries") {
            boundaries::import(&conn, &cfg, &id, &ids)
        } else {
            exchange::import(&conn, &cfg, &id, &ids)
        }
    })
    .await
    .map_err(internal)?
    .map_err(bad)?;
    Ok(Json(res))
}
