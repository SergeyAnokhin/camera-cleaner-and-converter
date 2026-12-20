//! HTTP handlers of stage M5: «История и обучение» (overview, epoch report, forecasts, new
//! versions of an epoch's method on the user's button, rollback, re-run of what changed).

use crate::web::{bad, internal, with_db, ApiResult, Shared};
use crate::{db, learn};
use axum::extract::{Path, State};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::{json, Map, Value};
use std::path::PathBuf;

pub fn routes() -> Router<Shared> {
    Router::new()
        .route("/api/learn", get(overview))
        .route("/api/learn/epoch/{id}", get(epoch))
        .route("/api/learn/forecast", post(forecast))
        .route("/api/learn/apply", post(apply))
        .route("/api/learn/rollback", post(rollback))
        .route("/api/learn/rerun", post(rerun))
}

fn str_err(e: String) -> rusqlite::Error {
    rusqlite::Error::ToSqlConversionFailure(e.into())
}

/// Errors of the learning code are messages for the user, not database failures.
async fn run<T: Send + 'static>(app: &Shared, f: impl FnOnce(&mut rusqlite::Connection, &crate::config::Config) -> Result<T, String> + Send + 'static) -> Result<T, crate::web::ApiErr> {
    let cfg = app.cfg.read().unwrap().clone();
    let path = PathBuf::from(&cfg.storage.db);
    tokio::task::spawn_blocking(move || {
        let mut conn = db::open(&path).map_err(|e| e.to_string())?;
        f(&mut conn, &cfg)
    })
    .await
    .map_err(internal)?
    .map_err(bad)
}

async fn overview(State(app): State<Shared>) -> ApiResult {
    let cfg = app.cfg.read().unwrap().clone();
    Ok(Json(with_db(&app, move |conn| learn::overview(conn, &cfg).map_err(str_err)).await?))
}

async fn epoch(State(app): State<Shared>, Path(id): Path<i64>) -> ApiResult {
    Ok(Json(run(&app, move |conn, cfg| learn::epoch_report(conn, cfg, id)).await?))
}

fn body(v: &Value) -> Result<(i64, Map<String, Value>, Option<String>), crate::web::ApiErr> {
    let id = v.get("epoch_id").and_then(Value::as_i64).ok_or_else(|| bad("нужен epoch_id"))?;
    let set = v.get("set").and_then(Value::as_object).cloned().unwrap_or_default();
    let zones = v.get("zones").filter(|z| !z.is_null()).map(|z| if let Some(s) = z.as_str() { s.to_string() } else { z.to_string() });
    if set.is_empty() && zones.is_none() {
        return Err(bad("Нечего менять"));
    }
    Ok((id, set, zones))
}

async fn forecast(State(app): State<Shared>, Json(v): Json<Value>) -> ApiResult {
    let (id, set, zones) = body(&v)?;
    Ok(Json(run(&app, move |conn, cfg| learn::forecast_change(conn, cfg, id, &set, zones.as_deref())).await?))
}

/// Writes a new version of the epoch's method: only from the user's button.
async fn apply(State(app): State<Shared>, Json(v): Json<Value>) -> ApiResult {
    let (id, set, zones) = body(&v)?;
    let origin = v.get("origin").and_then(Value::as_str).unwrap_or("manual").to_string();
    let note: String = v.get("note").and_then(Value::as_str).unwrap_or("").chars().take(300).collect();
    let res = run(&app, move |conn, cfg| learn::apply(conn, cfg, id, &set, zones.as_deref(), &origin, &note)).await?;
    Ok(Json(maybe_start(&app, id, res, v.get("rerun").and_then(Value::as_bool).unwrap_or(true))))
}

async fn rollback(State(app): State<Shared>, Json(v): Json<Value>) -> ApiResult {
    let id = v.get("epoch_id").and_then(Value::as_i64).ok_or_else(|| bad("нужен epoch_id"))?;
    let ver = v.get("ver").and_then(Value::as_i64).ok_or_else(|| bad("нужна версия"))?;
    let res = run(&app, move |conn, cfg| learn::rollback(conn, cfg, id, ver)).await?;
    Ok(Json(maybe_start(&app, id, res, v.get("rerun").and_then(Value::as_bool).unwrap_or(true))))
}

/// A change that needs video or AI starts its re-run at once when the analysis job is free.
fn maybe_start(app: &Shared, epoch_id: i64, mut res: Value, wanted: bool) -> Value {
    if res["background"] != true || !wanted {
        return res;
    }
    if crate::stage_api::busy_analysis(app).is_err() {
        res["started"] = json!(false);
        res["note"] = json!("Анализ сейчас занят: пересчёт запустите позже кнопкой «Пересчитать»");
        return res;
    }
    let (cfg, job) = (app.cfg.read().unwrap().clone(), app.sjob.clone());
    let db_path = PathBuf::from(&cfg.storage.db);
    match learn::start_rerun(job, cfg, db_path, epoch_id, false) {
        Ok(run) => {
            res["started"] = json!(true);
            res["run_id"] = json!(run);
        }
        Err(e) => {
            res["started"] = json!(false);
            res["note"] = json!(e);
        }
    }
    res
}

async fn rerun(State(app): State<Shared>, Json(v): Json<Value>) -> ApiResult {
    crate::stage_api::busy_analysis(&app)?;
    let id = v.get("epoch_id").and_then(Value::as_i64).ok_or_else(|| bad("нужен epoch_id"))?;
    // The cloud is asked only when the user ticks it (and the settings and the epoch allow it).
    let cloud = v.get("cloud").and_then(Value::as_bool).unwrap_or(false);
    let (cfg, job) = (app.cfg.read().unwrap().clone(), app.sjob.clone());
    let db_path = PathBuf::from(&cfg.storage.db);
    let run_id = tokio::task::spawn_blocking(move || learn::start_rerun(job, cfg, db_path, id, cloud)).await.map_err(internal)?.map_err(bad)?;
    Ok(Json(json!({ "ok": true, "run_id": run_id })))
}
