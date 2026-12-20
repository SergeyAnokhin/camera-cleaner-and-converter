//! HTTP handlers of stage M6: the "🎞️ Конвертер" screen (queue, quality of epochs, trial re-encode,
//! start / pause / stop, journal). The live switch is NOT here: it lives in the settings only.

use crate::convert::{self, ConvOpts};
use crate::web::{bad, internal, with_db, ApiResult, Shared};
use crate::{db, profiles};
use axum::extract::{Query, State};
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::PathBuf;

pub fn routes() -> Router<Shared> {
    Router::new()
        .route("/api/convert/overview", get(overview))
        .route("/api/convert/job", get(job))
        .route("/api/convert/start", post(start))
        .route("/api/convert/trial", post(trial))
        .route("/api/convert/pause", post(pause))
        .route("/api/convert/stop", post(stop))
        .route("/api/convert/quality", post(quality))
        .route("/api/convert/import-legacy", post(import_legacy))
        .route("/api/convert/journal", get(journal))
        .route("/api/convert/frame", get(frame))
}

/// The converter reads and writes the share: no other heavy job may run beside it, and vice versa.
pub(crate) fn busy(app: &Shared) -> Result<(), crate::web::ApiErr> {
    if app.job.snapshot().running {
        return Err(bad("Сейчас идёт индекс: дождитесь его окончания"));
    }
    if app.ejob.snapshot().running {
        return Err(bad("Сейчас идёт этап «Эпохи»: дождитесь его окончания"));
    }
    if app.sjob.running() {
        return Err(bad("Сейчас идёт этап анализа: дождитесь его окончания или остановите"));
    }
    if app.ajob.running() {
        return Err(bad("Сейчас идёт перенос в карантин: дождитесь его окончания"));
    }
    if app.cjob.running() {
        return Err(bad("Конвертер уже работает: дождитесь его окончания или остановите"));
    }
    if app.mjob.running() {
        return Err(bad("Сейчас идёт «Раз в месяц»: дождитесь окончания или остановите"));
    }
    Ok(())
}

fn ids_of(body: &Option<Json<Value>>) -> Option<Vec<i64>> {
    body.as_ref().and_then(|Json(v)| v.get("epochs")).and_then(|a| serde_json::from_value::<Vec<i64>>(a.clone()).ok()).filter(|v| !v.is_empty())
}

async fn overview(State(app): State<Shared>) -> ApiResult {
    let cfg = app.cfg.read().unwrap().clone();
    let cfg2 = cfg.clone();
    let tools = tokio::task::spawn_blocking(move || {
        let ff = crate::epochs::check_ffmpeg(&cfg2);
        let fp = convert::check_ffprobe(&cfg2);
        (ff, fp)
    })
    .await
    .map_err(internal)?;
    let cfg3 = cfg.clone();
    let mut data = with_db(&app, move |conn| convert::overview(conn, &cfg3)).await?;
    let c = &cfg.convert;
    data["ffmpeg"] = match &tools.0 {
        Ok(v) => json!({ "ok": true, "version": v }),
        Err(e) => json!({ "ok": false, "error": e }),
    };
    data["ffprobe"] = match &tools.1 {
        Ok(v) => json!({ "ok": true, "version": v }),
        Err(e) => json!({ "ok": false, "error": e }),
    };
    data["settings"] = json!({
        "mode": c.mode, "live": c.is_live(), "workers": c.workers, "threads": c.threads, "min_free_gib": c.min_free_gib, "min_age_hours": c.min_age_hours,
        "run_hours": c.run_hours, "quiet_hours": c.quiet_hours, "trial_clips": c.trial_clips, "legacy_profiles": !c.legacy_profiles.trim().is_empty(),
        "defaults": convert::Quality::defaults(&cfg),
        "allowed_now": convert::allowed_now(&cfg), "quiet_now": convert::quiet_now(&cfg), "presets": convert::PRESETS,
    });
    data["quarantine_dir"] = json!(cfg.archive.quarantine);
    Ok(Json(data))
}

async fn job(State(app): State<Shared>) -> ApiResult {
    Ok(Json(serde_json::to_value(app.cjob.snapshot()).map_err(internal)?))
}

async fn launch(app: Shared, body: Option<Json<Value>>, trial: bool) -> ApiResult {
    busy(&app)?;
    let opts = ConvOpts {
        epochs: ids_of(&body),
        limit: body.as_ref().and_then(|Json(v)| v.get("limit")).and_then(Value::as_u64).filter(|n| *n > 0).map(|n| n as usize),
        trial,
        since: None,
    };
    if trial && opts.epochs.is_none() {
        return Err(bad("Для пробного пережатия выберите эпоху"));
    }
    let (cfg, job) = (app.cfg.read().unwrap().clone(), app.cjob.clone());
    let db_path = PathBuf::from(&cfg.storage.db);
    db::open(&db_path).map_err(|e| bad(format!("База данных: {e}")))?;
    tokio::task::spawn_blocking(move || convert::start(job, cfg, db_path, opts)).await.map_err(internal)?.map_err(bad)?;
    Ok(Json(json!({ "ok": true })))
}

async fn start(State(app): State<Shared>, body: Option<Json<Value>>) -> ApiResult {
    launch(app, body, false).await
}

async fn trial(State(app): State<Shared>, body: Option<Json<Value>>) -> ApiResult {
    launch(app, body, true).await
}

async fn pause(State(app): State<Shared>, body: Option<Json<Value>>) -> ApiResult {
    let on = body.as_ref().and_then(|Json(v)| v.get("on")).and_then(Value::as_bool).unwrap_or(true);
    if !app.cjob.running() {
        return Err(bad("Конвертер сейчас не работает"));
    }
    app.cjob.set_pause(on);
    Ok(Json(json!({ "ok": true, "paused": on })))
}

async fn stop(State(app): State<Shared>) -> ApiResult {
    app.cjob.stop();
    Ok(Json(json!({ "ok": true })))
}

/// `{epochs: [id..], patch: {crf, preset, scale_height, audio, min_saving_pct, min_age_hours, min_ssim, enabled}}`.
async fn quality(State(app): State<Shared>, Json(v): Json<Value>) -> ApiResult {
    let ids: Vec<i64> = v.get("epochs").and_then(|a| serde_json::from_value(a.clone()).ok()).unwrap_or_default();
    if ids.is_empty() {
        return Err(bad("Не выбрана эпоха"));
    }
    let patch = v.get("patch").cloned().unwrap_or(Value::Null);
    // turning the queue on for an epoch while a run is going would change the plan under it
    if app.cjob.running() {
        return Err(bad("Пока идёт пережатие, качество менять нельзя: остановите его"));
    }
    let cfg = app.cfg.read().unwrap().clone();
    let res = with_db(&app, move |conn| {
        Ok(match convert::set_quality(conn, &cfg, &ids, &patch) {
            Ok(cams) => {
                // the profile file of the camera is the durable copy of the settings
                let mut exported = 0;
                for c in cams {
                    if profiles::export_camera(conn, &cfg, c).is_ok() {
                        exported += 1;
                    }
                }
                json!({ "ok": true, "exported": exported })
            }
            Err(e) => json!({ "ok": false, "error": e }),
        })
    })
    .await?;
    if res["ok"] == json!(false) {
        return Err(bad(res["error"].as_str().unwrap_or("отказ")));
    }
    Ok(Json(res))
}

/// Journal of the old converter + per-camera quality of the old `camera-profiles.json` (if `profiles_file` is given or set).
async fn import_legacy(State(app): State<Shared>, body: Option<Json<Value>>) -> ApiResult {
    let cfg = app.cfg.read().unwrap().clone();
    let force = body.as_ref().and_then(|Json(v)| v.get("force")).and_then(Value::as_bool).unwrap_or(false);
    let enable = body.as_ref().and_then(|Json(v)| v.get("enable")).and_then(Value::as_bool).unwrap_or(false);
    let pf = body.as_ref().and_then(|Json(v)| v.get("profiles_file")).and_then(Value::as_str).map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).unwrap_or_else(|| cfg.convert.legacy_profiles.trim().to_string());
    if app.cjob.running() {
        return Err(bad("Дождитесь окончания пережатия"));
    }
    let res = tokio::task::spawn_blocking(move || -> Result<Value, String> {
        let conn = db::open(std::path::Path::new(&cfg.storage.db)).map_err(|e| e.to_string())?;
        let journal = convert::import_legacy(&conn, &cfg, force)?;
        let profs = if pf.is_empty() {
            Value::Null
        } else {
            let r = convert::import_legacy_profiles(&conn, &cfg, &pf, enable)?;
            for c in r["cameras"].as_array().cloned().unwrap_or_default() {
                if let Some(id) = c.as_i64() {
                    let _ = profiles::export_camera(&conn, &cfg, id);
                }
            }
            r
        };
        Ok(json!({ "ok": true, "journal": journal, "profiles": profs }))
    })
    .await
    .map_err(internal)?
    .map_err(bad)?;
    Ok(Json(res))
}

async fn journal(State(app): State<Shared>, Query(q): Query<HashMap<String, String>>) -> ApiResult {
    let state = q.get("state").cloned().filter(|s| !s.is_empty());
    let camera = q.get("camera").cloned().filter(|s| !s.is_empty());
    let limit: usize = q.get("limit").and_then(|s| s.parse().ok()).unwrap_or(200).clamp(1, 2000);
    let rows = with_db(&app, move |conn| convert::journal_list(conn, state.as_deref(), camera.as_deref(), limit)).await?;
    Ok(Json(json!({ "rows": rows })))
}

/// Before/after picture of a trial clip. The name is resolved from the DB only (no path comes from the client).
async fn frame(State(app): State<Shared>, Query(q): Query<HashMap<String, String>>) -> Response {
    let cfg = app.cfg.read().unwrap().clone();
    let id: i64 = q.get("id").and_then(|s| s.parse().ok()).unwrap_or(-1);
    let which = if q.get("which").map(String::as_str) == Some("b") { "b" } else { "a" };
    let r = with_db(&app, move |conn| {
        conn.query_row("SELECT epoch_id,img FROM convert_trials WHERE id=?1", [id], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, Option<String>>(1)?)))
    })
    .await;
    let Ok((epoch, Some(key))) = r else { return StatusCode::NOT_FOUND.into_response() };
    if !key.chars().all(|c| c.is_ascii_hexdigit()) {
        return StatusCode::NOT_FOUND.into_response();
    }
    let file = std::path::Path::new(&cfg.storage.cache).join("convert").join("trial").join(epoch.to_string()).join(format!("{key}_{which}.jpg"));
    match tokio::task::spawn_blocking(move || std::fs::read(file)).await.unwrap_or_else(|e| Err(std::io::Error::other(e.to_string()))) {
        Ok(b) => ([(header::CONTENT_TYPE, "image/jpeg"), (header::CACHE_CONTROL, "max-age=3600")], b).into_response(),
        Err(_) => StatusCode::NOT_FOUND.into_response(),
    }
}
