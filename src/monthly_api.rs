//! HTTP handlers of the "once a month" mode (stage M6): plan, run, state, the card.

use crate::convert::{self, ConvOpts};
use crate::monthly::{self, Handles, MOpts};
use crate::web::{bad, internal, with_db, ApiResult, Shared};
use crate::db;
use axum::extract::State;
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::{json, Value};
use std::path::PathBuf;

pub fn routes() -> Router<Shared> {
    Router::new()
        .route("/api/monthly/plan", get(plan))
        .route("/api/monthly/job", get(job))
        .route("/api/monthly/state", get(state))
        .route("/api/monthly/start", post(start))
        .route("/api/monthly/stop", post(stop))
        .route("/api/monthly/drift-ok", post(drift_ok))
        .route("/api/monthly/convert", post(convert_new))
}

async fn plan(State(app): State<Shared>) -> ApiResult {
    let cfg = app.cfg.read().unwrap().clone();
    let v = tokio::task::spawn_blocking(move || -> Result<Value, String> {
        let conn = db::open(std::path::Path::new(&cfg.storage.db)).map_err(|e| e.to_string())?;
        monthly::plan(&conn, &cfg)
    })
    .await
    .map_err(internal)?
    .map_err(bad)?;
    Ok(Json(v))
}

async fn job(State(app): State<Shared>) -> ApiResult {
    Ok(Json(serde_json::to_value(app.mjob.snapshot()).map_err(internal)?))
}

async fn state(State(app): State<Shared>) -> ApiResult {
    let job = serde_json::to_value(app.mjob.snapshot()).map_err(internal)?;
    let last = with_db(&app, |conn| monthly::last_card(conn)).await?;
    Ok(Json(json!({ "job": job, "last": last })))
}

async fn start(State(app): State<Shared>, body: Option<Json<Value>>) -> ApiResult {
    crate::stage_api::busy_analysis(&app)?;
    if app.ajob.running() {
        return Err(bad("Сейчас идёт перенос в карантин: дождитесь его окончания"));
    }
    let v = body.map(|Json(v)| v).unwrap_or(Value::Null);
    let opts = MOpts { cloud: v.get("cloud").and_then(Value::as_bool).unwrap_or(false), cameras: v.get("cameras").and_then(|c| serde_json::from_value(c.clone()).ok()).filter(|c: &Vec<String>| !c.is_empty()) };
    let cfg = app.cfg.read().unwrap().clone();
    let db_path = PathBuf::from(&cfg.storage.db);
    let h = Handles { index: app.job.clone(), epochs: app.ejob.clone(), m: app.mjob.clone() };
    let run = tokio::task::spawn_blocking(move || monthly::start(h, cfg, db_path, opts)).await.map_err(internal)?.map_err(bad)?;
    Ok(Json(json!({ "ok": true, "run_id": run })))
}

async fn stop(State(app): State<Shared>) -> ApiResult {
    app.mjob.stop();
    Ok(Json(json!({ "ok": true })))
}

/// "Это та же эпоха": the days up to `day` are accepted, the camera takes part in the next run.
async fn drift_ok(State(app): State<Shared>, Json(v): Json<Value>) -> ApiResult {
    let cam = v.get("camera_id").and_then(Value::as_i64).ok_or_else(|| bad("нужен camera_id"))?;
    let day = v.get("day").and_then(Value::as_i64).ok_or_else(|| bad("нужен day"))?;
    let end = day.max((db::now().div_euclid(86400)));
    with_db(&app, move |conn| Ok(monthly::accept_drift(conn, cam, end))).await?.map_err(bad)?;
    Ok(Json(json!({ "ok": true })))
}

/// After the cleanup is approved: re-encode the clips that are new since the last monthly run.
async fn convert_new(State(app): State<Shared>) -> ApiResult {
    crate::convert_api::busy(&app)?;
    let (cfg, job) = (app.cfg.read().unwrap().clone(), app.cjob.clone());
    let db_path = PathBuf::from(&cfg.storage.db);
    let conn = db::open(&db_path).map_err(|e| bad(format!("База данных: {e}")))?;
    let since = monthly::last_since(&conn);
    drop(conn);
    if since.is_empty() {
        return Err(bad("Ещё не было ни одного прогона «Раз в месяц»"));
    }
    let opts = ConvOpts { epochs: None, limit: None, trial: false, since: Some(since) };
    tokio::task::spawn_blocking(move || convert::start(job, cfg, db_path, opts)).await.map_err(internal)?.map_err(bad)?;
    Ok(Json(json!({ "ok": true })))
}
