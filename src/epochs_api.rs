//! HTTP handlers of the epochs stage and the epoch screens.

use crate::web::{bad, internal, with_db, ApiErr, ApiResult, Shared};
use crate::{alarm, db, epochs, profiles, zonescout};
use axum::extract::{Path, Query, State};
use axum::http::{header, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::atomic::Ordering;

pub fn routes() -> Router<Shared> {
    Router::new()
        .route("/api/epochs", get(overview))
        .route("/api/epochs/todo", get(todo))
        .route("/api/epochs/worklist", get(worklist))
        .route("/api/epochs/job", get(job_state))
        .route("/api/epochs/start", post(start))
        .route("/api/epochs/stop", post(stop))
        .route("/api/epochs/export", post(export_all))
        .route("/api/epochs/camera/{name}", get(timeline))
        .route("/api/epochs/camera/{name}/suggest", post(suggest))
        .route("/api/epochs/camera/{name}/split", post(split))
        .route("/api/epochs/camera/{name}/trim", post(trim))
        .route("/api/epochs/camera/{name}/around", get(around))
        .route("/api/epochs/camera/{name}/shift", post(shift_boundaries))
        .route("/api/epoch/{id}", get(detail).post(update))
        .route("/api/epoch/{id}/zones", get(zones_of))
        .route("/api/epoch/{id}/alarm", get(alarm_of))
        .route("/api/epoch/{id}/evidence/{file}", get(evidence_file))
        .route("/api/zones/scout", get(scout_overview))
        .route("/api/epoch/{id}/shift", post(shift_inside))
        .route("/api/epoch/{id}/confirm", post(confirm))
        .route("/api/epoch/{id}/zones_checked", post(zones_checked))
        .route("/api/epoch/{id}/move", post(move_start))
        .route("/api/epoch/{id}/merge", post(merge))
        .route("/api/frame/{camera_id}/{day}", get(frame))
}

fn camera_id(conn: &rusqlite::Connection, name: &str) -> Result<i64, rusqlite::Error> {
    conn.query_row("SELECT id FROM cameras WHERE name=?1", [name], |r| r.get(0))
}

/// Re-exports the camera's profile after a change. A failed export never fails the change.
fn export_after(app: &Shared, conn: &rusqlite::Connection, cam: i64) -> Value {
    let cfg = app.cfg.read().unwrap().clone();
    match profiles::export_camera(conn, &cfg, cam) {
        Ok(p) => json!({ "ok": true, "path": p.display().to_string() }),
        Err(e) => json!({ "ok": false, "error": e }),
    }
}

/// Cameras with video: how far the frames are, how many epochs, plus tool status.
async fn overview(State(app): State<Shared>) -> ApiResult {
    let cfg = app.cfg.read().unwrap().clone();
    let cfg2 = cfg.clone();
    let ffmpeg = tokio::task::spawn_blocking(move || epochs::check_ffmpeg(&cfg2)).await.map_err(internal)?;
    let mut data = with_db(&app, move |conn| {
        let mut cams = Vec::new();
        for (id, name) in epochs::video_cameras(conn)? {
            let (total, todo) = epochs::pending_days(conn, &cfg, id, false)?;
            let (ok, failed): (i64, i64) = conn.query_row("SELECT coalesce(sum(state=1),0), coalesce(sum(state=2),0) FROM epoch_days WHERE camera_id=?1", [id], |r| Ok((r.get(0)?, r.get(1)?)))?;
            let (epochs_n, confirmed, named): (i64, i64, i64) = conn.query_row(
                "SELECT count(*), coalesce(sum(confirmed AND origin<>'first'),0), coalesce(sum(role<>''),0) FROM epochs WHERE camera_id=?1",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )?;
            let (files, bytes, first, last): (i64, i64, Option<i64>, Option<i64>) =
                conn.query_row("SELECT files,bytes,first_ts,last_ts FROM cameras WHERE id=?1", [id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?;
            cams.push(json!({
                "id": id, "name": name, "files": files, "bytes": bytes, "first_ts": first, "last_ts": last,
                "days": total, "frames_ok": ok, "frames_failed": failed, "todo": todo.len(),
                "epochs": epochs_n, "confirmed": confirmed, "with_role": named,
            }));
        }
        Ok(json!({ "cameras": cams, "frame_secs": epochs::frame_secs(conn), "roles": profiles::role_list() }))
    })
    .await?;
    data["ffmpeg"] = match ffmpeg {
        Ok(v) => json!({ "ok": true, "version": v }),
        Err(e) => json!({ "ok": false, "error": e }),
    };
    Ok(Json(data))
}

/// Every epoch of every camera with video in walking order (camera name, then time): the guide's
/// "next unfilled epoch" walk. Light on purpose: no frames, no similarity curves.
async fn todo(State(app): State<Shared>) -> ApiResult {
    let data = with_db(&app, |conn| {
        let mut st = conn.prepare("SELECT e.id,c.id,c.name,e.start_day,e.name,e.role,e.confirmed,e.origin,e.zones FROM epochs e JOIN cameras c ON c.id=e.camera_id WHERE c.files>0 ORDER BY c.name,e.start_day")?;
        let rows = st
            .query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?, r.get::<_, String>(2)?, r.get::<_, i64>(3)?, r.get::<_, String>(4)?, r.get::<_, String>(5)?, r.get::<_, i64>(6)?, r.get::<_, String>(7)?, r.get::<_, String>(8)?)))?
            .collect::<Result<Vec<_>, _>>()?;
        let (mut out, mut last, mut idx) = (Vec::new(), String::new(), 0_i64);
        for (i, (id, cam_id, camera, start, name, role, confirmed, origin, zones)) in rows.iter().enumerate() {
            if *camera != last {
                last = camera.clone();
                idx = 0;
            }
            // the epoch ends the day before the next one of the same camera starts (the first one reaches back to the start of the archive)
            let from = if idx == 0 { i64::MIN } else { *start };
            let to = rows.get(i + 1).filter(|n| n.1 == *cam_id).map(|n| n.3 - 1).unwrap_or(i64::MAX);
            let bytes: i64 = conn.query_row("SELECT coalesce(sum(bytes),0) FROM rollup WHERE camera_id=?1 AND day BETWEEN ?2 AND ?3", rusqlite::params![cam_id, from, to], |r| r.get(0))?;
            let zones_n = serde_json::from_str::<Value>(zones).ok().and_then(|v| v.as_array().map(|a| a.len())).unwrap_or(0);
            out.push(json!({ "id": id, "camera": camera, "idx": idx, "start": start, "name": name, "role": role, "confirmed": *confirmed != 0 || idx == 0, "origin": origin, "zones": zones_n, "bytes": bytes }));
            idx += 1;
        }
        // epochs that carry an AI draft (the table may not exist in an old database)
        let drafted: std::collections::HashSet<i64> = conn.prepare("SELECT epoch_id FROM epoch_drafts").and_then(|mut st| st.query_map([], |r| r.get::<_, i64>(0))?.collect()).unwrap_or_default();
        for e in out.iter_mut() {
            let id = e["id"].as_i64().unwrap_or(0);
            e["draft"] = json!(drafted.contains(&id));
        }
        Ok(json!({ "epochs": out }))
    })
    .await?;
    Ok(Json(data))
}

/// Every epoch with its length, clips, volume, zones state and importance: "where is it worth drawing zones exactly".
async fn worklist(State(app): State<Shared>) -> ApiResult {
    let data = with_db(&app, |conn| profiles::worklist(conn)).await?;
    Ok(Json(data))
}

async fn job_state(State(app): State<Shared>) -> ApiResult {
    Ok(Json(serde_json::to_value(app.ejob.snapshot()).map_err(internal)?))
}

async fn start(State(app): State<Shared>, body: Option<Json<Value>>) -> ApiResult {
    if app.job.snapshot().running {
        return Err(bad("Сейчас идёт индекс: дождитесь его окончания"));
    }
    if app.cjob.running() || app.mjob.running() {
        return Err(bad("Сейчас идёт пережатие или «Раз в месяц»: дождитесь окончания"));
    }
    let body = body.map(|Json(v)| v).unwrap_or(Value::Null);
    let only: Option<Vec<String>> = body.get("cameras").and_then(|c| serde_json::from_value(c.clone()).ok()).filter(|v: &Vec<String>| !v.is_empty());
    let retry = body.get("retry_failed").and_then(Value::as_bool).unwrap_or(false);
    let cfg = app.cfg.read().unwrap().clone();
    let db_path = std::path::PathBuf::from(&cfg.storage.db);
    db::open(&db_path).map_err(|e| bad(format!("База данных: {e}")))?;
    let job = app.ejob.clone();
    tokio::task::spawn_blocking(move || epochs::start(job, cfg, db_path, only, retry)).await.map_err(internal)?.map_err(bad)?;
    Ok(Json(json!({ "ok": true })))
}

async fn stop(State(app): State<Shared>) -> ApiResult {
    app.ejob.cancel.store(true, Ordering::SeqCst);
    app.ejob.state.lock().unwrap().stopping = true;
    Ok(Json(json!({ "ok": true })))
}

async fn export_all(State(app): State<Shared>) -> ApiResult {
    let cfg = app.cfg.read().unwrap().clone();
    let dir = cfg.storage.profiles.clone();
    let n = with_db(&app, move |conn| Ok(profiles::export_all(conn, &cfg))).await?.map_err(internal)?;
    Ok(Json(json!({ "ok": true, "files": n, "dir": dir })))
}

async fn timeline(State(app): State<Shared>, Path(name): Path<String>) -> ApiResult {
    let data = with_db(&app, move |conn| match camera_id(conn, &name) {
        Ok(id) => profiles::timeline(conn, id),
        Err(_) => Ok(Value::Null),
    })
    .await?;
    if data.is_null() {
        return Err(ApiErr(StatusCode::NOT_FOUND, "камера не найдена в индексе".into()));
    }
    Ok(Json(data))
}

async fn suggest(State(app): State<Shared>, Path(name): Path<String>, Json(v): Json<Value>) -> ApiResult {
    let level = v.get("sens").and_then(Value::as_u64).unwrap_or(3).min(5) as u8;
    let app2 = app.clone();
    let res = with_db(&app, move |conn| {
        let id = camera_id(conn, &name)?;
        let (added, removed) = profiles::regenerate(conn, id, level)?;
        let export = export_after(&app2, conn, id);
        Ok(json!({ "ok": true, "added": added, "removed": removed, "export": export }))
    })
    .await?;
    Ok(Json(res))
}

/// "Keep at most N epochs": merges the weakest untouched suggested boundaries.
async fn trim(State(app): State<Shared>, Path(name): Path<String>, Json(v): Json<Value>) -> ApiResult {
    let keep = v.get("keep").and_then(Value::as_u64).filter(|k| *k >= 1).ok_or_else(|| bad("нужно число эпох (≥ 1)"))? as usize;
    let app2 = app.clone();
    let res = with_db(&app, move |conn| {
        let id = camera_id(conn, &name)?;
        let removed = profiles::trim_to(conn, id, keep)?;
        Ok(json!({ "ok": true, "removed": removed, "export": export_after(&app2, conn, id) }))
    })
    .await?;
    Ok(Json(res))
}

/// Computes the shift across the camera's boundaries that have none yet (frames come from the cache; the share is not touched).
async fn shift_boundaries(State(app): State<Shared>, Path(name): Path<String>) -> ApiResult {
    let cfg = app.cfg.read().unwrap().clone();
    let db_path = std::path::PathBuf::from(&cfg.storage.db);
    let n = tokio::task::spawn_blocking(move || -> Result<usize, String> {
        let conn = db::open(&db_path).map_err(|e| e.to_string())?;
        let id = camera_id(&conn, &name).map_err(|_| "камера не найдена в индексе".to_string())?;
        crate::shift::compute_camera(&conn, &cfg, id, &|| false)
    })
    .await
    .map_err(internal)?
    .map_err(bad)?;
    Ok(Json(json!({ "ok": true, "computed": n })))
}

/// Did the view change inside the epoch? The chain of neighbouring frames (computed on request, pairs are kept).
async fn shift_inside(State(app): State<Shared>, Path(id): Path<i64>) -> ApiResult {
    let cfg = app.cfg.read().unwrap().clone();
    let db_path = std::path::PathBuf::from(&cfg.storage.db);
    let v = tokio::task::spawn_blocking(move || -> Result<Value, String> {
        let conn = db::open(&db_path).map_err(|e| e.to_string())?;
        let (cam, from, to) = crate::zones_api::epoch_range(&conn, id)?;
        let steps = crate::shift::epoch_chain(&conn, &cfg, cam, from, to - 1, &|| false)?;
        Ok(crate::shift::chain_json(&steps))
    })
    .await
    .map_err(internal)?
    .map_err(bad)?;
    Ok(Json(v))
}

#[derive(serde::Deserialize)]
struct DayBody {
    day: i64,
}

async fn split(State(app): State<Shared>, Path(name): Path<String>, Json(b): Json<DayBody>) -> ApiResult {
    let app2 = app.clone();
    let res = with_db(&app, move |conn| {
        let id = camera_id(conn, &name)?;
        Ok(match profiles::split(conn, id, b.day) {
            Ok(epoch_id) => json!({ "ok": true, "id": epoch_id, "export": export_after(&app2, conn, id) }),
            Err(e) => json!({ "ok": false, "error": e }),
        })
    })
    .await?;
    result(res)
}

async fn around(State(app): State<Shared>, Path(name): Path<String>, Query(q): Query<HashMap<String, String>>) -> ApiResult {
    let day: i64 = q.get("day").and_then(|d| d.parse().ok()).ok_or_else(|| bad("нужен параметр day"))?;
    let n: usize = q.get("n").and_then(|d| d.parse().ok()).unwrap_or(4).clamp(1, 8);
    let res = with_db(&app, move |conn| profiles::around(conn, camera_id(conn, &name)?, day, n)).await?;
    Ok(Json(res))
}

async fn detail(State(app): State<Shared>, Path(id): Path<i64>) -> ApiResult {
    let res = with_db(&app, move |conn| profiles::epoch_detail(conn, id)).await?;
    res.map(Json).ok_or_else(|| ApiErr(StatusCode::NOT_FOUND, "эпоха не найдена".into()))
}

/// The zones of an epoch (light: no frames) with how many motion results were made with them and how
/// many with older ones. The live monitor draws the zones from here and the zone editor asks after a save.
async fn zones_of(State(app): State<Shared>, Path(id): Path<i64>) -> ApiResult {
    let res = with_db(&app, move |conn| crate::analysis::zones_state(conn, id)).await?;
    Ok(Json(res))
}

fn opt_string(v: &Value, key: &str) -> Option<String> {
    v.get(key).and_then(Value::as_str).map(str::to_string)
}

async fn update(State(app): State<Shared>, Path(id): Path<i64>, Json(v): Json<Value>) -> ApiResult {
    let zones = match v.get("zones") {
        Some(z) => Some(profiles::parse_zones(z).map_err(bad)?),
        None => None,
    };
    let edit = profiles::Edit { name: opt_string(&v, "name"), role: opt_string(&v, "role"), note: opt_string(&v, "note"), no_cloud: v.get("no_cloud").and_then(Value::as_bool), cloud_ok: v.get("cloud_ok").and_then(Value::as_bool), zones };
    let app2 = app.clone();
    let min_conf = app.cfg.read().unwrap().ai.min_conf;
    let draft_done = v.get("draft_applied").and_then(Value::as_bool).unwrap_or(false);
    let res = with_db(&app, move |conn| {
        let old: Option<String> = conn.query_row("SELECT zones FROM epochs WHERE id=?1", [id], |r| r.get(0)).ok();
        Ok(match profiles::update(conn, id, edit) {
            Ok(cam) => {
                if draft_done {
                    profiles::clear_draft(conn, id);
                }
                // A zone change is a version of the epoch's method (stage M5): history and rollback.
                let ver = old.map(|o| crate::method::note_zones(conn, id, &o, min_conf));
                json!({ "ok": true, "export": export_after(&app2, conn, cam), "method_ver": ver.and_then(|v| v.ok()).flatten() })
            }
            Err(e) => json!({ "ok": false, "error": e }),
        })
    })
    .await?;
    result(res)
}

async fn confirm(State(app): State<Shared>, Path(id): Path<i64>) -> ApiResult {
    let app2 = app.clone();
    let res = with_db(&app, move |conn| {
        Ok(match profiles::confirm(conn, id) {
            Ok(cam) => json!({ "ok": true, "export": export_after(&app2, conn, cam) }),
            Err(e) => json!({ "ok": false, "error": e }),
        })
    })
    .await?;
    result(res)
}

/// "The zones fit": copied zones become the user's own (nothing left to check).
async fn zones_checked(State(app): State<Shared>, Path(id): Path<i64>) -> ApiResult {
    let app2 = app.clone();
    let res = with_db(&app, move |conn| {
        Ok(match profiles::zones_checked(conn, id) {
            Ok(cam) => json!({ "ok": true, "export": export_after(&app2, conn, cam) }),
            Err(e) => json!({ "ok": false, "error": e }),
        })
    })
    .await?;
    result(res)
}

async fn move_start(State(app): State<Shared>, Path(id): Path<i64>, Json(b): Json<DayBody>) -> ApiResult {
    let app2 = app.clone();
    let res = with_db(&app, move |conn| {
        Ok(match profiles::move_start(conn, id, b.day) {
            Ok(cam) => json!({ "ok": true, "export": export_after(&app2, conn, cam) }),
            Err(e) => json!({ "ok": false, "error": e }),
        })
    })
    .await?;
    result(res)
}

async fn merge(State(app): State<Shared>, Path(id): Path<i64>) -> ApiResult {
    let app2 = app.clone();
    let res = with_db(&app, move |conn| {
        Ok(match profiles::merge_into_previous(conn, id) {
            Ok(cam) => json!({ "ok": true, "export": export_after(&app2, conn, cam) }),
            Err(e) => json!({ "ok": false, "error": e }),
        })
    })
    .await?;
    result(res)
}

/// A business-rule refusal becomes HTTP 400 with the message; success passes through.
fn result(v: Value) -> ApiResult {
    if v.get("ok").and_then(Value::as_bool) == Some(false) {
        return Err(bad(v.get("error").and_then(Value::as_str).unwrap_or("отказ")));
    }
    Ok(Json(v))
}

/// The cached picture of a day. Only files under the cache folder are ever read.
/// `?big=1` makes the full-size picture from the clip (cached); if that fails, the small one.
/// The maps of the scouted clips and the rule, so the page can recount the share of alarms while a zone is dragged.
async fn alarm_of(State(app): State<Shared>, Path(id): Path<i64>) -> ApiResult {
    let cfg = app.cfg.read().unwrap().clone();
    let v = with_db(&app, move |conn| {
        let mut v = alarm::payload(conn, id);
        v["evidence"] = zonescout::load_epoch(conn, id).ok().and_then(|e| zonescout::evidence_info(conn, &e)).unwrap_or(Value::Null);
        v["pictures"] = json!(zonescout::evidence_files(&cfg, id).is_some());
        Ok(v)
    })
    .await?;
    Ok(Json(v))
}

/// One of the four pictures of the zone scouting evidence (a fixed list of names: nothing else is served).
async fn evidence_file(State(app): State<Shared>, Path((id, file)): Path<(i64, String)>) -> Response {
    if !zonescout::IMAGES.contains(&file.as_str()) {
        return (StatusCode::NOT_FOUND, "no such picture").into_response();
    }
    let path = zonescout::dir_of(&app.cfg.read().unwrap(), id).join(&file);
    let mime = if file.ends_with(".png") { "image/png" } else { "image/jpeg" };
    match tokio::task::spawn_blocking(move || std::fs::read(path)).await {
        Ok(Ok(bytes)) => ([(header::CONTENT_TYPE, HeaderValue::from_static(mime)), (header::CACHE_CONTROL, HeaderValue::from_static("no-cache"))], bytes).into_response(),
        _ => (StatusCode::NOT_FOUND, "no picture").into_response(),
    }
}

/// The card "Разведка зон" of the stages screen: per epoch what is scouted and what the alarms say.
async fn scout_overview(State(app): State<Shared>) -> ApiResult {
    let cfg = app.cfg.read().unwrap().clone();
    let v = tokio::task::spawn_blocking(move || -> Result<Value, String> {
        let conn = db::open(std::path::Path::new(&cfg.storage.db)).map_err(|e| e.to_string())?;
        zonescout::overview(&conn, &cfg)
    })
    .await
    .map_err(internal)?
    .map_err(bad)?;
    Ok(Json(v))
}

async fn frame(State(app): State<Shared>, Path((cam, day)): Path<(i64, i64)>, Query(q): Query<HashMap<String, String>>) -> Response {
    let cfg = app.cfg.read().unwrap().clone();
    let mut path = epochs::frame_path(&cfg, cam, day);
    if q.get("big").is_some_and(|v| v == "1") {
        let (cfg2, db_path) = (cfg.clone(), std::path::PathBuf::from(&cfg.storage.db));
        if let Ok(Ok(p)) = tokio::task::spawn_blocking(move || epochs::make_big_frame(&cfg2, &db_path, cam, day)).await {
            path = p;
        }
    }
    match tokio::task::spawn_blocking(move || std::fs::read(path)).await {
        Ok(Ok(bytes)) => ([(header::CONTENT_TYPE, HeaderValue::from_static("image/jpeg")), (header::CACHE_CONTROL, HeaderValue::from_static("private, max-age=600"))], bytes).into_response(),
        _ => (StatusCode::NOT_FOUND, "no frame").into_response(),
    }
}
