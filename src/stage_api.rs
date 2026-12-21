//! HTTP handlers of stage M2: profile, motion, blocks, block screen, thumbnails and
//! previews made on the fly, quarantine.

use crate::web::{bad, internal, with_db, ApiErr, ApiResult, Shared};
use crate::resume::{self, RunSpec};
use crate::{analysis, blocks, db, detect, epochs, findings, quarantine, zonescout};
use axum::extract::{Path, Query, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::Read;
use std::path::{Path as FsPath, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

pub fn routes() -> Router<Shared> {
    Router::new()
        .route("/api/stage/overview", get(overview))
        .route("/api/stage/job", get(stage_job))
        .route("/api/stage/profile/start", post(profile_start))
        .route("/api/stage/motion/start", post(motion_start))
        .route("/api/stage/detect/start", post(detect_start))
        .route("/api/stage/chain/start", post(chain_start))
        .route("/api/stage/zonescout/start", post(zonescout_start))
        .route("/api/stage/pause", post(stage_pause))
        .route("/api/stage/restart", post(stage_restart))
        .route("/api/stage/live", get(stage_live))
        .route("/api/stage/resume", get(resume_state).post(resume_go))
        .route("/api/stage/resume/forget", post(resume_forget))
        .route("/api/findings", get(findings_list))
        .route("/api/block/{id}/mark-findings", post(block_mark_findings))
        .route("/api/stage/stop", post(stage_stop))
        .route("/api/blocks/build", post(blocks_build))
        .route("/api/blocks", get(blocks_list))
        .route("/api/block/{id}", get(block_detail))
        .route("/api/block/{id}/mark", post(block_mark))
        .route("/api/block/{id}/decide", post(block_decide))
        .route("/api/apply/job", get(apply_job))
        .route("/api/apply/stop", post(apply_stop))
        .route("/api/quarantine", get(quarantine_list))
        .route("/api/quarantine/{id}/restore", post(q_restore))
        .route("/api/quarantine/{id}/purge", post(q_purge))
        .route("/api/quarantine/{id}/resume", post(q_resume))
        .route("/api/thumb", get(thumb))
        .route("/api/preview", get(preview))
}

fn result(v: Value) -> ApiResult {
    if v.get("ok").and_then(Value::as_bool) == Some(false) {
        return Err(bad(v.get("error").and_then(Value::as_str).unwrap_or("отказ")));
    }
    Ok(Json(v))
}

/// The heavy jobs read the same share and a weak PC: one at a time.
pub(crate) fn busy_analysis(app: &Shared) -> Result<(), ApiErr> {
    if app.job.snapshot().running {
        return Err(bad("Сейчас идёт индекс: дождитесь его окончания"));
    }
    if app.ejob.snapshot().running {
        return Err(bad("Сейчас идёт этап «Эпохи»: дождитесь его окончания"));
    }
    if app.sjob.running() {
        return Err(bad("Уже идёт этап анализа: дождитесь его окончания или остановите"));
    }
    if app.cjob.running() {
        return Err(bad("Сейчас идёт пережатие: дождитесь его окончания или остановите"));
    }
    if app.mjob.running() {
        return Err(bad("Сейчас идёт «Раз в месяц»: дождитесь его окончания или остановите"));
    }
    Ok(())
}

fn busy_apply(app: &Shared) -> Result<(), ApiErr> {
    if app.job.snapshot().running {
        return Err(bad("Сейчас идёт индекс: перенос подождёт его окончания"));
    }
    if app.ajob.running() {
        return Err(bad("Сейчас идёт перенос другого пакета: дождитесь его окончания"));
    }
    if app.cjob.running() {
        return Err(bad("Сейчас идёт пережатие (оно тоже пользуется карантином): дождитесь его окончания или остановите"));
    }
    Ok(())
}

fn ids_of(body: &Option<Json<Value>>, key: &str) -> Option<Vec<i64>> {
    body.as_ref().and_then(|Json(v)| v.get(key)).and_then(|a| serde_json::from_value::<Vec<i64>>(a.clone()).ok()).filter(|v| !v.is_empty())
}

async fn overview(State(app): State<Shared>) -> ApiResult {
    let cfg = app.cfg.read().unwrap().clone();
    let cfg2 = cfg.clone();
    let ffmpeg = tokio::task::spawn_blocking(move || epochs::check_ffmpeg(&cfg2)).await.map_err(internal)?;
    let cfg3 = cfg.clone();
    let mut data = with_db(&app, move |conn| {
        let mut d = analysis::overview(conn)?;
        detect::annotate(conn, &cfg3, &mut d)?;
        let (all, with_role): (i64, i64) = conn.query_row("SELECT count(*), coalesce(sum(role<>''),0) FROM epochs", [], |r| Ok((r.get(0)?, r.get(1)?)))?;
        d["epochs_total"] = json!(all);
        d["epochs_with_role"] = json!(with_role);
        d["blocks"] = blocks::summary(conn)?;
        Ok(d)
    })
    .await?;
    data["ffmpeg"] = match ffmpeg {
        Ok(v) => json!({ "ok": true, "version": v }),
        Err(e) => json!({ "ok": false, "error": e }),
    };
    data["workers"] = json!(cfg.resources.workers);
    data["mode"] = json!(cfg.cleanup.mode);
    data["quarantine"] = json!(cfg.archive.quarantine);
    data["purge_days"] = json!(cfg.archive.purge_after_days);
    Ok(Json(data))
}

async fn stage_job(State(app): State<Shared>) -> ApiResult {
    Ok(Json(serde_json::to_value(app.sjob.snapshot()).map_err(internal)?))
}

async fn apply_job(State(app): State<Shared>) -> ApiResult {
    Ok(Json(serde_json::to_value(app.ajob.snapshot()).map_err(internal)?))
}

async fn stage_stop(State(app): State<Shared>) -> ApiResult {
    app.sjob.stop();
    Ok(Json(json!({ "ok": true })))
}

async fn apply_stop(State(app): State<Shared>) -> ApiResult {
    app.ajob.stop();
    Ok(Json(json!({ "ok": true })))
}

fn spec_from(plan: &str, body: &Option<Json<Value>>) -> RunSpec {
    let get = |k: &str| body.as_ref().and_then(|Json(v)| v.get(k));
    RunSpec {
        plan: plan.into(),
        epochs: ids_of(body, "epochs"),
        scope: get("scope").and_then(Value::as_str).unwrap_or("dense").into(),
        limit: get("limit").and_then(Value::as_u64).filter(|n| *n > 0).map(|n| n as usize),
        samples: get("samples").and_then(Value::as_bool).unwrap_or(true),
        plan_secs: get("plan_secs").cloned().unwrap_or(Value::Null),
        ..Default::default()
    }
}

/// Starts the run described by `spec` (a button, or "continue") and keeps its state in the database.
async fn start_spec(app: &Shared, mut spec: RunSpec) -> Result<(), ApiErr> {
    busy_analysis(app)?;
    let (cfg, job) = (app.cfg.read().unwrap().clone(), app.sjob.clone());
    let db_path = PathBuf::from(&cfg.storage.db);
    db::open(&db_path).map_err(|e| bad(format!("База данных: {e}")))?;
    let (s2, p2) = (spec.clone(), db_path.clone());
    let job2 = job.clone();
    tokio::task::spawn_blocking(move || {
        let ids = s2.epochs.clone();
        match s2.plan.as_str() {
            "profile" => analysis::start_profile(job2, cfg, p2, ids),
            "motion" => analysis::start_motion(job2, cfg, p2, ids, analysis::MotionOpts { scope: analysis::Scope::parse(&s2.scope), limit: s2.limit, only_stale: false, since: None, keep_done: s2.keep_done }),
            "detect" => detect::start_detect(job2, cfg, p2, ids, detect::DetOpts { limit: s2.limit, samples: s2.samples, only_stale: false, since: None }),
            "chain" => analysis::start_chain(job2, cfg, p2, ids, analysis::ChainOpts { scope: analysis::Scope::parse(&s2.scope), limit: s2.limit, samples: s2.samples, plan: s2.plan_secs.clone(), keep_done: s2.keep_done }),
            "zonescout" => zonescout::start_scout(job2, cfg, p2, ids),
            other => Err(format!("Неизвестный этап «{other}»")),
        }
    })
    .await
    .map_err(internal)?
    .map_err(bad)?;
    spec.started = db::now();
    spec.state = "running".into();
    spec.updated = spec.started;
    spec.keep_done = false; // a one-time choice of this start, not part of what is remembered
    if let Ok(conn) = db::open(&db_path) {
        let _ = resume::save(&conn, &spec);
    }
    resume::watch(job, db_path, spec);
    Ok(())
}

async fn profile_start(State(app): State<Shared>, body: Option<Json<Value>>) -> ApiResult {
    start_spec(&app, spec_from("profile", &body)).await?;
    Ok(Json(json!({ "ok": true })))
}

async fn motion_start(State(app): State<Shared>, body: Option<Json<Value>>) -> ApiResult {
    start_spec(&app, spec_from("motion", &body)).await?;
    Ok(Json(json!({ "ok": true })))
}

async fn detect_start(State(app): State<Shared>, body: Option<Json<Value>>) -> ApiResult {
    start_spec(&app, spec_from("detect", &body)).await?;
    Ok(Json(json!({ "ok": true })))
}

/// "Разведка зон": the epochs in the body (`epochs`), or every epoch without zones.
async fn zonescout_start(State(app): State<Shared>, body: Option<Json<Value>>) -> ApiResult {
    start_spec(&app, spec_from("zonescout", &body)).await?;
    Ok(Json(json!({ "ok": true })))
}

async fn chain_start(State(app): State<Shared>, body: Option<Json<Value>>) -> ApiResult {
    start_spec(&app, spec_from("chain", &body)).await?;
    Ok(Json(json!({ "ok": true })))
}

/// The zones of an epoch were edited on the live monitor while the run was paused: stop the run and
/// start the same one again, so the new zones are loaded (a run reads the zones once, at its start).
/// `how = "continue"`: only clips never looked at get the new zones; results made with the old ones
/// stay (marked stale) and can be recomputed later. `how = "redo"`: every clip without a result under
/// the new zones is recomputed, i.e. the whole edited epoch, then the rest of the run.
async fn stage_restart(State(app): State<Shared>, body: Option<Json<Value>>) -> ApiResult {
    let how = body.as_ref().and_then(|Json(v)| v.get("how")).and_then(Value::as_str).unwrap_or("redo").to_string();
    if how != "continue" && how != "redo" {
        return Err(bad("how: continue или redo"));
    }
    let mut spec = with_db(&app, |conn| Ok(resume::load(conn))).await?.ok_or_else(|| bad("Нет запомненного запуска, который можно повторить"))?;
    let snap = app.sjob.snapshot();
    if snap.running && snap.kind != spec.plan {
        return Err(bad("Идёт другая обработка: перезапуск после правки зон доступен только для этапов «Профиль», «Движение», «Люди и звери» и «Всё по порядку»"));
    }
    if snap.running {
        app.sjob.stop();
        // Workers drop the clip they hold (ffmpeg is killed) and leave; usually a few seconds.
        for _ in 0..240 {
            if !app.sjob.running() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
        if app.sjob.running() {
            return Err(bad("Запуск ещё останавливается: подождите несколько секунд и нажмите ещё раз"));
        }
    }
    spec.keep_done = how == "continue";
    start_spec(&app, spec).await?;
    Ok(Json(json!({ "ok": true, "how": how })))
}

/// Pause: the workers finish the clip they hold, it is saved, and they wait. Continue = `on: false`.
async fn stage_pause(State(app): State<Shared>, body: Option<Json<Value>>) -> ApiResult {
    let on = body.as_ref().and_then(|Json(v)| v.get("on")).and_then(Value::as_bool).unwrap_or(true);
    if !app.sjob.running() {
        return Err(bad("Сейчас ничего не идёт"));
    }
    app.sjob.set_pause(on);
    Ok(Json(json!({ "ok": true, "paused": on })))
}

/// What the screen shows while the job works: ticker lines, pictures, counters. Asking for it is what
/// makes the job copy pictures at all (nobody asks, nothing is copied).
async fn stage_live(State(app): State<Shared>, Query(q): Query<HashMap<String, String>>) -> ApiResult {
    let since: u64 = q.get("since").and_then(|s| s.parse().ok()).unwrap_or(0);
    app.sjob.live.viewed(q.get("slow").is_some_and(|s| s == "1"));
    Ok(Json(app.sjob.live.snapshot(since)))
}

async fn resume_state(State(app): State<Shared>) -> ApiResult {
    let running = app.sjob.running();
    let spec = with_db(&app, |conn| Ok(resume::load(conn))).await?;
    Ok(Json(match spec {
        Some(s) => match resume::resumable(&s, running) {
            Some(kind) => json!({ "available": true, "kind": kind, "spec": s }),
            None => json!({ "available": false }),
        },
        None => json!({ "available": false }),
    }))
}

async fn resume_go(State(app): State<Shared>) -> ApiResult {
    let running = app.sjob.running();
    let spec = with_db(&app, |conn| Ok(resume::load(conn))).await?;
    let spec = spec.filter(|s| resume::resumable(s, running).is_some()).ok_or_else(|| bad("Нечего продолжать"))?;
    start_spec(&app, spec).await?;
    Ok(Json(json!({ "ok": true })))
}

async fn resume_forget(State(app): State<Shared>) -> ApiResult {
    if app.sjob.running() {
        return Err(bad("Сейчас идёт обработка: остановите её, потом можно забыть"));
    }
    with_db(&app, |conn| Ok(resume::forget(conn).is_ok())).await?;
    Ok(Json(json!({ "ok": true })))
}

async fn findings_list(State(app): State<Shared>, Query(q): Query<HashMap<String, String>>) -> ApiResult {
    Ok(Json(with_db(&app, move |conn| findings::list(conn, &q)).await?))
}

async fn block_mark_findings(State(app): State<Shared>, Path(id): Path<i64>) -> ApiResult {
    let res = with_db(&app, move |conn| Ok(match blocks::mark_findings(conn, id) { Ok(n) => json!({ "ok": true, "marked": n }), Err(e) => json!({ "ok": false, "error": e }) })).await?;
    result(res)
}

async fn blocks_build(State(app): State<Shared>, body: Option<Json<Value>>) -> ApiResult {
    let names: Option<Vec<String>> = body.as_ref().and_then(|Json(v)| v.get("cameras")).and_then(|a| serde_json::from_value(a.clone()).ok()).filter(|v: &Vec<String>| !v.is_empty());
    let db_path = PathBuf::from(&app.cfg.read().unwrap().storage.db);
    let res = tokio::task::spawn_blocking(move || -> Result<Value, String> {
        let mut conn = db::open(&db_path).map_err(|e| e.to_string())?;
        let ids: Option<Vec<i64>> = match names {
            Some(n) => Some(n.iter().filter_map(|name| conn.query_row("SELECT id FROM cameras WHERE name=?1", [name], |r| r.get(0)).ok()).collect()),
            None => None,
        };
        blocks::build(&mut conn, ids.as_deref())
    })
    .await
    .map_err(internal)?
    .map_err(bad)?;
    Ok(Json(res))
}

async fn blocks_list(State(app): State<Shared>, Query(q): Query<HashMap<String, String>>) -> ApiResult {
    let camera = q.get("camera").cloned();
    let all = q.get("status").map(|s| s == "all").unwrap_or(false);
    let limit: usize = q.get("limit").and_then(|s| s.parse().ok()).unwrap_or(300).clamp(1, 2000);
    let res = with_db(&app, move |conn| {
        let cid: Option<i64> = match &camera {
            Some(n) => match conn.query_row("SELECT id FROM cameras WHERE name=?1", [n], |r| r.get(0)) {
                Ok(id) => Some(id),
                Err(_) => return Ok(Value::Null),
            },
            None => None,
        };
        let statuses: &[&str] = if all { &["new", "later", "rejected", "quarantined", "restored", "purged"] } else { &["new", "later"] };
        let list = blocks::list(conn, cid, statuses, limit)?;
        let total: (i64, i64, i64) = conn.query_row(
            "SELECT count(*), coalesce(sum(clips),0), coalesce(sum(bytes),0) FROM blocks WHERE status IN ('new','later') AND (?1 IS NULL OR camera_id=?1)",
            [cid],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )?;
        let decided: (i64, i64, i64) = conn.query_row(
            "SELECT count(*), coalesce(sum(clips),0), coalesce(sum(bytes),0) FROM blocks WHERE status IN ('quarantined','purged') AND (?1 IS NULL OR camera_id=?1)",
            [cid],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )?;
        let rejected: (i64, i64) = conn.query_row("SELECT count(*), coalesce(sum(bytes),0) FROM blocks WHERE status='rejected' AND (?1 IS NULL OR camera_id=?1)", [cid], |r| Ok((r.get(0)?, r.get(1)?)))?;
        Ok(json!({
            "blocks": list,
            "open": { "blocks": total.0, "clips": total.1, "bytes": total.2 },
            "approved": { "blocks": decided.0, "clips": decided.1, "bytes": decided.2 },
            "rejected": { "blocks": rejected.0, "bytes": rejected.1 },
        }))
    })
    .await?;
    if res.is_null() {
        return Err(ApiErr(StatusCode::NOT_FOUND, "камера не найдена".into()));
    }
    Ok(Json(res))
}

async fn block_detail(State(app): State<Shared>, Path(id): Path<i64>) -> ApiResult {
    let mode = app.cfg.read().unwrap().cleanup.mode.clone();
    let res = with_db(&app, move |conn| blocks::detail(conn, id, 36)).await?;
    match res {
        Some(mut v) => {
            v["mode"] = json!(mode);
            Ok(Json(v))
        }
        None => Err(ApiErr(StatusCode::NOT_FOUND, "блок не найден".into())),
    }
}

async fn block_mark(State(app): State<Shared>, Path(id): Path<i64>, Json(v): Json<Value>) -> ApiResult {
    let path = v.get("path").and_then(Value::as_str).unwrap_or("").to_string();
    let on = v.get("on").and_then(Value::as_bool).unwrap_or(true);
    let res = with_db(&app, move |conn| Ok(match blocks::mark(conn, id, &path, on) { Ok(()) => json!({ "ok": true }), Err(e) => json!({ "ok": false, "error": e }) })).await?;
    result(res)
}

async fn block_decide(State(app): State<Shared>, Path(id): Path<i64>, Json(v): Json<Value>) -> ApiResult {
    let action = v.get("action").and_then(Value::as_str).unwrap_or("").to_string();
    let reason = v.get("reason").and_then(Value::as_str).unwrap_or("").to_string();
    match action.as_str() {
        "reject" | "later" => {
            let res = with_db(&app, move |conn| Ok(match blocks::decide_soft(conn, id, &action, &reason) { Ok(()) => json!({ "ok": true }), Err(e) => json!({ "ok": false, "error": e }) })).await?;
            result(res)
        }
        "approve" | "approve_except" => {
            busy_apply(&app)?;
            let cfg = app.cfg.read().unwrap().clone();
            let (cfg2, except) = (cfg.clone(), action == "approve_except");
            let planned = with_db(&app, move |conn| Ok(match quarantine::plan(conn, &cfg2, id, except, &reason) { Ok(b) => json!({ "ok": true, "batch": b }), Err(e) => json!({ "ok": false, "error": e }) })).await?;
            let planned = result(planned)?.0;
            let batch = planned["batch"].as_i64().unwrap_or(0);
            let (job, db_path, live) = (app.ajob.clone(), PathBuf::from(&cfg.storage.db), cfg.cleanup.is_live());
            tokio::task::spawn_blocking(move || quarantine::start(job, cfg, db_path, quarantine::Action::Apply, batch)).await.map_err(internal)?.map_err(bad)?;
            Ok(Json(json!({ "ok": true, "batch": batch, "dry": !live })))
        }
        _ => Err(bad("неизвестное действие")),
    }
}

async fn quarantine_list(State(app): State<Shared>) -> ApiResult {
    let (mode, auto, days, qname) = {
        let c = app.cfg.read().unwrap();
        (c.cleanup.mode.clone(), c.cleanup.auto_purge, c.archive.purge_after_days, c.archive.quarantine.clone())
    };
    let mut data = with_db(&app, |conn| {
        let batches = quarantine::list(conn)?;
        Ok(json!({ "batches": batches, "summary": blocks::summary(conn)?, "due": quarantine::due(conn)? }))
    })
    .await?;
    data["mode"] = json!(mode);
    data["auto_purge"] = json!(auto);
    data["purge_days"] = json!(days);
    data["folder"] = json!(qname);
    data["word"] = json!(quarantine::PURGE_WORD);
    Ok(Json(data))
}

async fn q_start(app: &Shared, id: i64, action: quarantine::Action) -> ApiResult {
    busy_apply(app)?;
    let (cfg, job) = (app.cfg.read().unwrap().clone(), app.ajob.clone());
    let (db_path, live) = (PathBuf::from(&cfg.storage.db), cfg.cleanup.is_live());
    tokio::task::spawn_blocking(move || quarantine::start(job, cfg, db_path, action, id)).await.map_err(internal)?.map_err(bad)?;
    Ok(Json(json!({ "ok": true, "dry": !live })))
}

async fn q_restore(State(app): State<Shared>, Path(id): Path<i64>) -> ApiResult {
    q_start(&app, id, quarantine::Action::Restore).await
}

async fn q_resume(State(app): State<Shared>, Path(id): Path<i64>) -> ApiResult {
    q_start(&app, id, quarantine::Action::Apply).await
}

async fn q_purge(State(app): State<Shared>, Path(id): Path<i64>, Json(v): Json<Value>) -> ApiResult {
    let word = v.get("word").and_then(Value::as_str).unwrap_or("").trim().to_string();
    if word != quarantine::PURGE_WORD {
        return Err(bad(format!("Для окончательного удаления введите слово {}", quarantine::PURGE_WORD)));
    }
    q_start(&app, id, quarantine::Action::Purge).await
}

/// Background: purges batches whose time is over, when the user switched that on (live mode only).
pub fn spawn_background(app: Shared) {
    std::thread::spawn(move || loop {
        std::thread::sleep(Duration::from_secs(60));
        let cfg = app.cfg.read().unwrap().clone();
        if !cfg.cleanup.auto_purge || !cfg.cleanup.is_live() || app.ajob.running() || app.job.snapshot().running {
            continue;
        }
        let db_path = PathBuf::from(&cfg.storage.db);
        let Ok(conn) = db::open(&db_path) else { continue };
        if let Some(id) = quarantine::due(&conn).ok().and_then(|v| v.first().copied()) {
            let _ = quarantine::start(app.ajob.clone(), cfg, db_path, quarantine::Action::Purge, id);
        }
    });
}

// ---------------------------------------------------------------- thumbnails and previews

struct ClipRef {
    root: PathBuf,
    camera: String,
    rel: PathBuf,
    cache: PathBuf,
    key: String,
}

/// Resolves `cam` + `p` from the query against the index; never a path of the caller's own making.
fn clip_ref(conn: &rusqlite::Connection, cfg: &crate::config::Config, q: &HashMap<String, String>, kind: &str, ext: &str) -> Result<ClipRef, String> {
    let cam: i64 = q.get("cam").and_then(|s| s.parse().ok()).ok_or("нужен параметр cam")?;
    let p = q.get("p").ok_or("нужен параметр p")?;
    let t: f64 = q.get("t").and_then(|s| s.parse().ok()).unwrap_or(0.0);
    let rel = quarantine::safe_rel(p).ok_or("недопустимый путь")?;
    let camera: String = conn.query_row("SELECT name FROM cameras WHERE id=?1", [cam], |r| r.get(0)).map_err(|_| "камера не найдена".to_string())?;
    let known: i64 = conn.query_row("SELECT count(*) FROM files WHERE camera_id=?1 AND path=?2", rusqlite::params![cam, p], |r| r.get(0)).map_err(|e| e.to_string())?;
    if known == 0 || !quarantine::plain_name(&camera) {
        return Err("клип не найден в индексе".into());
    }
    let key = db::fnv_hex(&[p.as_bytes(), format!("{:.1}", t).as_bytes()]);
    let cache = FsPath::new(&cfg.storage.cache).join(kind).join(cam.to_string()).join(format!("{key}.{ext}"));
    Ok(ClipRef { root: PathBuf::from(&cfg.archive.root), camera, rel, cache, key })
}

/// Runs ffmpeg with a time limit. `Ok` only on exit code 0.
fn run_ffmpeg(ffmpeg: &str, args: &[String], limit: Duration) -> Result<(), String> {
    let mut cmd = Command::new(ffmpeg);
    cmd.args(args).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);
    }
    let mut child = cmd.spawn().map_err(|e| format!("ffmpeg не запускается: {e}"))?;
    let mut err = child.stderr.take().unwrap();
    let reader = std::thread::spawn(move || {
        let mut s = String::new();
        let _ = err.read_to_string(&mut s);
        s
    });
    let t0 = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(s)) => break s,
            Ok(None) if t0.elapsed() > limit => {
                let _ = child.kill();
                let _ = child.wait();
                return Err("ffmpeg не успел (шара не отвечает?)".into());
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(30)),
            Err(e) => return Err(e.to_string()),
        }
    };
    let stderr = reader.join().unwrap_or_default();
    if status.success() {
        Ok(())
    } else {
        Err(stderr.trim().lines().last().unwrap_or("ffmpeg завершился с ошибкой").chars().take(200).collect())
    }
}

fn file_response(bytes: Vec<u8>, ctype: &'static str, headers: &HeaderMap) -> Response {
    let total = bytes.len();
    let mut resp_headers = HeaderMap::new();
    resp_headers.insert(header::CONTENT_TYPE, HeaderValue::from_static(ctype));
    resp_headers.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    resp_headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("private, max-age=3600"));
    if let Some(r) = headers.get(header::RANGE).and_then(|v| v.to_str().ok()).and_then(|s| s.strip_prefix("bytes=")) {
        let (a, b) = r.split_once('-').unwrap_or((r, ""));
        let (start, end) = match (a.parse::<usize>(), b.parse::<usize>()) {
            (Ok(s), Ok(e)) => (s, e.min(total.saturating_sub(1))),
            (Ok(s), Err(_)) => (s, total.saturating_sub(1)),
            (Err(_), Ok(n)) => (total.saturating_sub(n), total.saturating_sub(1)), // suffix: last n bytes
            _ => (0, total.saturating_sub(1)),
        };
        if start >= total || start > end {
            return (StatusCode::RANGE_NOT_SATISFIABLE, [(header::CONTENT_RANGE, format!("bytes */{total}"))]).into_response();
        }
        resp_headers.insert(header::CONTENT_RANGE, HeaderValue::from_str(&format!("bytes {start}-{end}/{total}")).unwrap());
        return (StatusCode::PARTIAL_CONTENT, resp_headers, bytes[start..=end].to_vec()).into_response();
    }
    (StatusCode::OK, resp_headers, bytes).into_response()
}

async fn thumb(State(app): State<Shared>, Query(q): Query<HashMap<String, String>>) -> Response {
    let cfg = app.cfg.read().unwrap().clone();
    let _permit = app.thumb_sem.acquire().await;
    let r = tokio::task::spawn_blocking(move || -> Result<Vec<u8>, String> {
        let conn = db::open(FsPath::new(&cfg.storage.db)).map_err(|e| e.to_string())?;
        let c = clip_ref(&conn, &cfg, &q, "thumbs", "jpg")?;
        if let Ok(b) = std::fs::read(&c.cache) {
            return Ok(b);
        }
        let src = c.root.join(&c.camera).join(&c.rel);
        if let Some(d) = c.cache.parent() {
            std::fs::create_dir_all(d).map_err(|e| e.to_string())?;
        }
        let tmp = c.cache.with_extension(format!("{}.tmp.jpg", c.key));
        let t: f64 = q.get("t").and_then(|s| s.parse::<f64>().ok()).unwrap_or(1.0).clamp(0.0, 3600.0);
        let mut last = String::new();
        for seek in [t, 0.0] {
            let args: Vec<String> = ["-nostdin", "-nostats", "-v", "error", "-ss", &format!("{seek:.1}"), "-i", &src.display().to_string(), "-frames:v", "1", "-vf", "scale=320:-2", "-q:v", "5", "-y", &tmp.display().to_string()]
                .iter()
                .map(|s| s.to_string())
                .collect();
            match run_ffmpeg(&cfg.tools.ffmpeg, &args, Duration::from_secs(40)) {
                Ok(()) if tmp.exists() => {
                    std::fs::rename(&tmp, &c.cache).map_err(|e| e.to_string())?;
                    return std::fs::read(&c.cache).map_err(|e| e.to_string());
                }
                Ok(()) => last = "ffmpeg не вернул кадр".into(),
                Err(e) => last = e,
            }
        }
        let _ = std::fs::remove_file(&tmp);
        Err(last)
    })
    .await;
    match r {
        Ok(Ok(bytes)) => ([(header::CONTENT_TYPE, HeaderValue::from_static("image/jpeg")), (header::CACHE_CONTROL, HeaderValue::from_static("private, max-age=3600"))], bytes).into_response(),
        Ok(Err(e)) => (StatusCode::NOT_FOUND, e).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}

async fn preview(State(app): State<Shared>, headers: HeaderMap, Query(q): Query<HashMap<String, String>>) -> Response {
    let cfg = app.cfg.read().unwrap().clone();
    let _permit = app.preview_sem.acquire().await;
    let r = tokio::task::spawn_blocking(move || -> Result<Vec<u8>, String> {
        let conn = db::open(FsPath::new(&cfg.storage.db)).map_err(|e| e.to_string())?;
        let c = clip_ref(&conn, &cfg, &q, "preview", "mp4")?;
        if let Ok(b) = std::fs::read(&c.cache) {
            return Ok(b);
        }
        let src = c.root.join(&c.camera).join(&c.rel);
        if let Some(d) = c.cache.parent() {
            std::fs::create_dir_all(d).map_err(|e| e.to_string())?;
        }
        let tmp = c.cache.with_extension(format!("{}.tmp.mp4", c.key));
        // A small browser-friendly copy: 360 px, 10 fps, no sound, at most two minutes.
        let args: Vec<String> = [
            "-nostdin", "-nostats", "-v", "error", "-i", &src.display().to_string(), "-t", "120", "-an", "-vf", "scale=-2:360,fps=10", "-c:v", "libx264", "-preset", "veryfast", "-crf", "30", "-pix_fmt", "yuv420p", "-movflags", "+faststart", "-y",
            &tmp.display().to_string(),
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        if let Err(e) = run_ffmpeg(&cfg.tools.ffmpeg, &args, Duration::from_secs(150)) {
            let _ = std::fs::remove_file(&tmp);
            return Err(e);
        }
        std::fs::rename(&tmp, &c.cache).map_err(|e| e.to_string())?;
        std::fs::read(&c.cache).map_err(|e| e.to_string())
    })
    .await;
    match r {
        Ok(Ok(bytes)) => file_response(bytes, "video/mp4", &headers),
        Ok(Err(e)) => (StatusCode::NOT_FOUND, e).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}
