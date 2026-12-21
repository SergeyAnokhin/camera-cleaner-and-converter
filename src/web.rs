//! Local web interface (127.0.0.1 only): JSON API + embedded static files.

use crate::config::{self, Config};
use crate::{backup, db};
use crate::epochs::EJob;
use crate::stage::StageJob;
use crate::indexer::{self, Job};
use axum::extract::{Path, Query, Request, State};
use axum::http::{header, HeaderValue, Method, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use rusqlite::{params, Connection};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::{Arc, RwLock};

pub struct App {
    pub cfg: RwLock<Config>,
    pub cfg_path: std::path::PathBuf,
    pub job: Arc<Job>,
    pub ejob: Arc<EJob>,
    /// Profile / motion (heavy reads of the share).
    pub sjob: Arc<StageJob>,
    /// Quarantine moves, restore, purge.
    pub ajob: Arc<StageJob>,
    /// H.265 converter (stage M6) and its trial runs.
    pub cjob: Arc<StageJob>,
    /// The "once a month" run chaining the other steps (stage M6).
    pub mjob: Arc<StageJob>,
    pub thumb_sem: tokio::sync::Semaphore,
    pub preview_sem: tokio::sync::Semaphore,
}

impl App {
    pub fn new(cfg: Config, cfg_path: std::path::PathBuf) -> App {
        App {
            cfg: RwLock::new(cfg),
            cfg_path,
            job: Arc::new(Job::default()),
            ejob: Arc::new(EJob::default()),
            sjob: Arc::new(StageJob::default()),
            ajob: Arc::new(StageJob::default()),
            cjob: Arc::new(StageJob::default()),
            mjob: Arc::new(StageJob::default()),
            thumb_sem: tokio::sync::Semaphore::new(2),
            preview_sem: tokio::sync::Semaphore::new(1),
        }
    }
}
pub type Shared = Arc<App>;

pub struct ApiErr(pub StatusCode, pub String);
impl IntoResponse for ApiErr {
    fn into_response(self) -> Response {
        (self.0, Json(json!({ "error": self.1 }))).into_response()
    }
}
pub type ApiResult = Result<Json<Value>, ApiErr>;

pub fn bad(msg: impl ToString) -> ApiErr {
    ApiErr(StatusCode::BAD_REQUEST, msg.to_string())
}
pub fn internal(msg: impl ToString) -> ApiErr {
    ApiErr(StatusCode::INTERNAL_SERVER_ERROR, msg.to_string())
}

impl App {
    fn db_path(&self) -> std::path::PathBuf {
        std::path::PathBuf::from(&self.cfg.read().unwrap().storage.db)
    }
}

/// Runs blocking DB work off the async threads.
pub async fn with_db<T: Send + 'static>(app: &Shared, f: impl FnOnce(&Connection) -> Result<T, rusqlite::Error> + Send + 'static) -> Result<T, ApiErr> {
    let path = app.db_path();
    tokio::task::spawn_blocking(move || {
        let conn = db::open(&path).map_err(|e| e.to_string())?;
        f(&conn).map_err(|e| e.to_string())
    })
    .await
    .map_err(internal)?
    .map_err(internal)
}

/// Guards against other web pages talking to this local server (DNS rebinding, CSRF).
async fn guard(req: Request, next: Next) -> Response {
    let host_ok = req
        .headers()
        .get(header::HOST)
        .and_then(|h| h.to_str().ok())
        .map(|h| {
            let host = h.rsplit_once(':').map(|(a, _)| a).unwrap_or(h);
            matches!(host, "127.0.0.1" | "localhost" | "[::1]")
        })
        .unwrap_or(false);
    if !host_ok {
        return (StatusCode::FORBIDDEN, "bad host").into_response();
    }
    if req.method() != Method::GET && !req.headers().contains_key("x-camclean") {
        return (StatusCode::FORBIDDEN, "missing header").into_response();
    }
    next.run(req).await
}

fn page(content_type: &'static str, body: &'static str) -> Response {
    ([(header::CONTENT_TYPE, HeaderValue::from_static(content_type)), (header::CACHE_CONTROL, HeaderValue::from_static("no-store"))], body).into_response()
}

pub fn router(app: Shared) -> Router {
    Router::new()
        .route("/", get(|| async { page("text/html; charset=utf-8", include_str!("../ui/index.html")) }))
        .route("/uxsize.js", get(|| async { page("text/javascript; charset=utf-8", include_str!("../ui/uxsize.js")) }))
        .route("/home.js", get(|| async { page("text/javascript; charset=utf-8", include_str!("../ui/home.js")) }))
        .route("/cams.js", get(|| async { page("text/javascript; charset=utf-8", include_str!("../ui/cams.js")) }))
        .route("/confirm.js", get(|| async { page("text/javascript; charset=utf-8", include_str!("../ui/confirm.js")) }))
        .route("/bridge.js", get(|| async { page("text/javascript; charset=utf-8", include_str!("../ui/bridge.js")) }))
        .route("/answers.js", get(|| async { page("text/javascript; charset=utf-8", include_str!("../ui/answers.js")) }))
        .route("/app.js", get(|| async { page("text/javascript; charset=utf-8", include_str!("../ui/app.js")) }))
        .route("/m2.js", get(|| async { page("text/javascript; charset=utf-8", include_str!("../ui/m2.js")) }))
        .route("/live.js", get(|| async { page("text/javascript; charset=utf-8", include_str!("../ui/live.js")) }))
        .route("/alarm.js", get(|| async { page("text/javascript; charset=utf-8", include_str!("../ui/alarm.js")) }))
        .route("/zedit.js", get(|| async { page("text/javascript; charset=utf-8", include_str!("../ui/zedit.js")) }))
        .route("/m3.js", get(|| async { page("text/javascript; charset=utf-8", include_str!("../ui/m3.js")) }))
        .route("/m4.js", get(|| async { page("text/javascript; charset=utf-8", include_str!("../ui/m4.js")) }))
        .route("/m5.js", get(|| async { page("text/javascript; charset=utf-8", include_str!("../ui/m5.js")) }))
        .route("/m6.js", get(|| async { page("text/javascript; charset=utf-8", include_str!("../ui/m6.js")) }))
        .route("/ailog.js", get(|| async { page("text/javascript; charset=utf-8", include_str!("../ui/ailog.js")) }))
        .route("/review.js", get(|| async { page("text/javascript; charset=utf-8", include_str!("../ui/review.js")) }))
        .route("/backup.js", get(|| async { page("text/javascript; charset=utf-8", include_str!("../ui/backup.js")) }))
        .route("/guide.js", get(|| async { page("text/javascript; charset=utf-8", include_str!("../ui/guide.js")) }))
        .route("/aistatus.js", get(|| async { page("text/javascript; charset=utf-8", include_str!("../ui/aistatus.js")) }))
        .route("/readiness.js", get(|| async { page("text/javascript; charset=utf-8", include_str!("../ui/readiness.js")) }))
        .route("/style.css", get(|| async { page("text/css; charset=utf-8", include_str!("../ui/style.css")) }))
        .route("/api/overview", get(overview))
        .route("/api/camera/{name}", get(camera))
        .route("/api/camera/{name}/day/{day}", get(camera_day))
        .route("/api/job", get(job_state))
        .route("/api/index/start", post(index_start))
        .route("/api/index/stop", post(index_stop))
        .route("/api/settings", get(settings_get).post(settings_set))
        .route("/api/check-root", get(check_root))
        .route("/api/guide-done", post(guide_done))
        .merge(crate::epochs_api::routes())
        .merge(crate::zones_api::routes())
        .merge(crate::exchange_api::routes())
        .merge(crate::applybatch_api::routes())
        .merge(crate::empty_api::routes())
        .merge(crate::events_api::routes())
        .merge(crate::review_api::routes())
        .merge(crate::ailog_api::routes())
        .merge(crate::pathway::routes())
        .merge(crate::stage_api::routes())
        .merge(crate::ai_api::routes())
        .merge(crate::ai_status::routes())
        .merge(crate::learn_api::routes())
        .merge(crate::convert_api::routes())
        .merge(crate::monthly_api::routes())
        .merge(crate::backup_api::routes())
        .layer(middleware::from_fn(guard))
        .with_state(app)
}

async fn overview(State(app): State<Shared>) -> ApiResult {
    let (root, workers) = {
        let c = app.cfg.read().unwrap();
        (c.archive.root.clone(), c.resources.workers)
    };
    let data = with_db(&app, |conn| {
        let mut st = conn.prepare(
            "SELECT name,state,files,bytes,first_ts,last_ts,mtime_files,other_files,other_bytes,active_days,
                    dense_hours,dense_bytes,night_bytes,missing_files,scanned_at,scan_secs,last_error,dense_clips,id,
                    coalesce((SELECT max(day) FROM epoch_days d WHERE d.camera_id=cameras.id AND d.state=1 AND d.sat>=6.0 AND d.bright>=25.0),
                             (SELECT max(day) FROM epoch_days d WHERE d.camera_id=cameras.id AND d.state=1))
             FROM cameras ORDER BY bytes DESC",
        )?;
        let cameras: Vec<Value> = st
            .query_map([], |r| {
                Ok(json!({
                    "name": r.get::<_, String>(0)?, "state": r.get::<_, String>(1)?,
                    "files": r.get::<_, i64>(2)?, "bytes": r.get::<_, i64>(3)?,
                    "first_ts": r.get::<_, Option<i64>>(4)?, "last_ts": r.get::<_, Option<i64>>(5)?,
                    "mtime_files": r.get::<_, i64>(6)?, "other_files": r.get::<_, i64>(7)?, "other_bytes": r.get::<_, i64>(8)?,
                    "active_days": r.get::<_, i64>(9)?, "dense_hours": r.get::<_, i64>(10)?, "dense_bytes": r.get::<_, i64>(11)?,
                    "night_bytes": r.get::<_, i64>(12)?, "missing_files": r.get::<_, i64>(13)?,
                    "scanned_at": r.get::<_, Option<i64>>(14)?, "scan_secs": r.get::<_, Option<f64>>(15)?,
                    "last_error": r.get::<_, Option<String>>(16)?, "dense_clips": r.get::<_, i64>(17)?,
                    "id": r.get::<_, i64>(18)?, "frame_day": r.get::<_, Option<i64>>(19)?,
                }))
            })?
            .collect::<Result<_, _>>()?;
        let mut st = conn.prepare(
            "SELECT c.name, CAST(strftime('%Y', r.day*86400, 'unixepoch') AS INTEGER), sum(r.clips), sum(r.bytes)
             FROM rollup r JOIN cameras c ON c.id=r.camera_id GROUP BY c.id, 2 ORDER BY 2",
        )?;
        let years: Vec<Value> = st
            .query_map([], |r| Ok(json!({ "camera": r.get::<_, String>(0)?, "year": r.get::<_, i64>(1)?, "clips": r.get::<_, i64>(2)?, "bytes": r.get::<_, i64>(3)? })))?
            .collect::<Result<_, _>>()?;
        let guide_done = db::kv_get(conn, "guide_done").is_some();
        let (epochs_total, epochs_confirmed): (i64, i64) = // boundaries (every epoch but the first)
           
            conn.query_row("SELECT coalesce(sum(origin<>'first'),0), coalesce(sum(confirmed AND origin<>'first'),0) FROM epochs", [], |r| Ok((r.get(0)?, r.get(1)?)))?;
        let frames_ok: i64 = conn.query_row("SELECT count(*) FROM epoch_days WHERE state=1", [], |r| r.get(0))?;
        let last_index: Option<i64> = conn.query_row("SELECT max(finished) FROM runs WHERE kind='index' AND state='done'", [], |r| r.get(0))?;
        Ok(json!({ "cameras": cameras, "years": years, "guide_done": guide_done, "last_index": last_index, "bounds_total": epochs_total, "bounds_confirmed": epochs_confirmed, "frames_ok": frames_ok, "blocks": crate::blocks::summary(conn)? }))
    })
    .await?;
    let mut data = data;
    data["root"] = json!(root);
    data["workers"] = json!(workers);
    data["dense_clips"] = json!(indexer::DENSE_CLIPS);
    Ok(Json(data))
}

async fn camera(State(app): State<Shared>, Path(name): Path<String>) -> ApiResult {
    let data = with_db(&app, move |conn| {
        let id: i64 = match conn.query_row("SELECT id FROM cameras WHERE name=?1", [&name], |r| r.get(0)) {
            Ok(id) => id,
            Err(_) => return Ok(Value::Null),
        };
        let cam = conn.query_row(
            "SELECT state,files,bytes,first_ts,last_ts,mtime_files,other_files,other_bytes,active_days,dense_hours,dense_bytes,
                    night_bytes,missing_files,scanned_at,scan_secs,last_error,dense_clips FROM cameras WHERE id=?1",
            [id],
            |r| {
                Ok(json!({
                    "name": name, "state": r.get::<_, String>(0)?, "files": r.get::<_, i64>(1)?, "bytes": r.get::<_, i64>(2)?,
                    "first_ts": r.get::<_, Option<i64>>(3)?, "last_ts": r.get::<_, Option<i64>>(4)?, "mtime_files": r.get::<_, i64>(5)?,
                    "other_files": r.get::<_, i64>(6)?, "other_bytes": r.get::<_, i64>(7)?, "active_days": r.get::<_, i64>(8)?,
                    "dense_hours": r.get::<_, i64>(9)?, "dense_bytes": r.get::<_, i64>(10)?, "night_bytes": r.get::<_, i64>(11)?,
                    "missing_files": r.get::<_, i64>(12)?, "scanned_at": r.get::<_, Option<i64>>(13)?,
                    "scan_secs": r.get::<_, Option<f64>>(14)?, "last_error": r.get::<_, Option<String>>(15)?,
                    "dense_clips": r.get::<_, i64>(16)?,
                }))
            },
        )?;
        let rows = |sql: &str| -> Result<Vec<Value>, rusqlite::Error> {
            let mut st = conn.prepare(sql)?;
            let v = st.query_map([id], |r| Ok(json!([r.get::<_, Value2>(0)?.0, r.get::<_, i64>(1)?, r.get::<_, i64>(2)?])))?.collect::<Result<_, _>>()?;
            Ok(v)
        };
        // [day, clips, bytes]
        let days = rows("SELECT day, sum(clips), sum(bytes) FROM rollup WHERE camera_id=?1 GROUP BY day ORDER BY day")?;
        // [hour, clips, bytes]
        let hours = rows("SELECT hour, sum(clips), sum(bytes) FROM rollup WHERE camera_id=?1 GROUP BY hour ORDER BY hour")?;
        // [folder, files, bytes]
        let tops = rows("SELECT top, count(*), sum(size) FROM files WHERE camera_id=?1 AND missing=0 GROUP BY top ORDER BY 3 DESC")?;
        // [bin, files, bytes]
        let sizes = rows(
            "SELECT CASE WHEN size<102400 THEN 0 WHEN size<512000 THEN 1 WHEN size<1048576 THEN 2 WHEN size<5242880 THEN 3
                         WHEN size<20971520 THEN 4 WHEN size<104857600 THEN 5 ELSE 6 END b, count(*), sum(size)
             FROM files WHERE camera_id=?1 AND missing=0 GROUP BY b ORDER BY b",
        )?;
        // [clips per hour, hours, bytes]: how dense the recording is
        let density = rows(
            "SELECT CASE WHEN clips<=1 THEN 0 WHEN clips<=5 THEN 1 WHEN clips<=15 THEN 2 WHEN clips<30 THEN 3 ELSE 4 END b, count(*), sum(bytes)
             FROM rollup WHERE camera_id=?1 GROUP BY b ORDER BY b",
        )?;
        Ok(json!({ "camera": cam, "days": days, "hours": hours, "tops": tops, "sizes": sizes, "density": density }))
    })
    .await?;
    if data.is_null() {
        return Err(ApiErr(StatusCode::NOT_FOUND, "камера не найдена в индексе".into()));
    }
    Ok(Json(data))
}

/// Helper so the first column can be either integer or text in `rows`.
struct Value2(Value);
impl rusqlite::types::FromSql for Value2 {
    fn column_result(v: rusqlite::types::ValueRef<'_>) -> rusqlite::types::FromSqlResult<Self> {
        use rusqlite::types::ValueRef;
        Ok(Value2(match v {
            ValueRef::Integer(i) => json!(i),
            ValueRef::Text(t) => json!(String::from_utf8_lossy(t)),
            _ => Value::Null,
        }))
    }
}

async fn camera_day(State(app): State<Shared>, Path((name, day)): Path<(String, i64)>) -> ApiResult {
    let hours = with_db(&app, move |conn| {
        let mut st = conn.prepare("SELECT r.hour, r.clips, r.bytes FROM rollup r JOIN cameras c ON c.id=r.camera_id WHERE c.name=?1 AND r.day=?2 ORDER BY r.hour")?;
        let v: Vec<Value> = st.query_map(params![name, day], |r| Ok(json!([r.get::<_, i64>(0)?, r.get::<_, i64>(1)?, r.get::<_, i64>(2)?])))?.collect::<Result<_, _>>()?;
        Ok(v)
    })
    .await?;
    Ok(Json(json!({ "hours": hours })))
}

async fn job_state(State(app): State<Shared>) -> ApiResult {
    Ok(Json(serde_json::to_value(app.job.snapshot()).map_err(internal)?))
}

async fn index_start(State(app): State<Shared>, body: Option<Json<Value>>) -> ApiResult {
    if app.ejob.snapshot().running {
        return Err(bad("Сейчас идёт этап «Эпохи»: дождитесь его окончания"));
    }
    if app.sjob.running() {
        return Err(bad("Сейчас идёт анализ (профиль или движение): дождитесь его окончания или остановите"));
    }
    if app.ajob.running() {
        return Err(bad("Сейчас идёт перенос в карантин: дождитесь его окончания"));
    }
    if app.cjob.running() {
        return Err(bad("Сейчас идёт пережатие: остановите его или дождитесь окончания"));
    }
    if app.mjob.running() {
        return Err(bad("Сейчас идёт «Раз в месяц»: дождитесь окончания или остановите"));
    }
    let only: Option<Vec<String>> = body
        .and_then(|Json(v)| v.get("cameras").cloned())
        .and_then(|c| serde_json::from_value(c).ok())
        .filter(|v: &Vec<String>| !v.is_empty());
    let cfg = app.cfg.read().unwrap().clone();
    let db_path = app.db_path();
    // Open once so a broken DB path is reported here and not inside the thread.
    db::open(&db_path).map_err(|e| bad(format!("База данных: {e}")))?;
    indexer::start(app.job.clone(), cfg, db_path, only).map_err(bad)?;
    Ok(Json(json!({ "ok": true })))
}

async fn index_stop(State(app): State<Shared>) -> ApiResult {
    app.job.cancel.store(true, std::sync::atomic::Ordering::SeqCst);
    app.job.state.lock().unwrap().stopping = true;
    Ok(Json(json!({ "ok": true })))
}

async fn settings_get(State(app): State<Shared>) -> ApiResult {
    let c = app.cfg.read().unwrap();
    Ok(Json(json!({
        "root": c.archive.root, "workers": c.resources.workers, "prevent_sleep": c.resources.prevent_sleep,
        "open_browser": c.ui.open_browser, "purge_after_days": c.archive.purge_after_days,
        "ignore_dirs": c.archive.ignore_dirs, "listen": c.ui.listen, "db": c.storage.db,
        "ffmpeg": c.tools.ffmpeg, "cache": c.storage.cache, "profiles": c.storage.profiles,
        "config_file": app.cfg_path.display().to_string(),
        "cleanup_mode": c.cleanup.mode, "auto_purge": c.cleanup.auto_purge, "detect_model": c.detect.model,
        "convert_mode": c.convert.mode, "convert_workers": c.convert.workers, "convert_threads": c.convert.threads, "convert_min_free_gib": c.convert.min_free_gib,
        "convert_min_age_hours": c.convert.min_age_hours, "convert_run_hours": c.convert.run_hours, "convert_quiet_hours": c.convert.quiet_hours,
        "convert_legacy_profiles": c.convert.legacy_profiles, "ffprobe": c.tools.ffprobe,
        "backups": c.storage.backups, "auto_backup": c.storage.auto_backup,
    })))
}

async fn settings_set(State(app): State<Shared>, Json(v): Json<Value>) -> ApiResult {
    let mut c = app.cfg.write().unwrap();
    if let Some(root) = v.get("root").and_then(Value::as_str) {
        c.archive.root = root.trim().trim_end_matches(['\\', '/']).to_string();
    }
    if let Some(w) = v.get("workers").and_then(Value::as_u64) {
        c.resources.workers = (w as usize).clamp(1, 8);
    }
    if let Some(b) = v.get("prevent_sleep").and_then(Value::as_bool) {
        c.resources.prevent_sleep = b;
    }
    if let Some(b) = v.get("open_browser").and_then(Value::as_bool) {
        c.ui.open_browser = b;
    }
    if let Some(f) = v.get("ffmpeg").and_then(Value::as_str) {
        let f = f.trim();
        c.tools.ffmpeg = if f.is_empty() { "ffmpeg".into() } else { f.to_string() };
    }
    if let Some(d) = v.get("purge_after_days").and_then(Value::as_u64) {
        c.archive.purge_after_days = d.clamp(1, 3650) as u32;
    }
    if let Some(m) = v.get("cleanup_mode").and_then(Value::as_str) {
        c.cleanup.mode = if m == "live" { "live".into() } else { "dry".into() };
    }
    if let Some(m) = v.get("detect_model").and_then(Value::as_str) {
        let m = m.trim();
        c.detect.model = if m.is_empty() { crate::config::Detect::default().model } else { m.to_string() };
    }
    if let Some(b) = v.get("auto_purge").and_then(Value::as_bool) {
        c.cleanup.auto_purge = b;
    }
    // the live switch of the converter is only here (never on the converter screen)
    if let Some(m) = v.get("convert_mode").and_then(Value::as_str) {
        if app.cjob.running() {
            return Err(bad("Пока идёт пережатие, режим менять нельзя"));
        }
        c.convert.mode = if m == "live" { "live".into() } else { "dry".into() };
    }
    if let Some(n) = v.get("convert_workers").and_then(Value::as_u64) {
        c.convert.workers = (n as usize).clamp(1, 4);
    }
    if let Some(n) = v.get("convert_threads").and_then(Value::as_u64) {
        c.convert.threads = (n as usize).min(64);
    }
    if let Some(n) = v.get("convert_min_free_gib").and_then(Value::as_u64) {
        c.convert.min_free_gib = n.min(100000);
    }
    if let Some(n) = v.get("convert_min_age_hours").and_then(Value::as_u64) {
        c.convert.min_age_hours = n.min(24 * 365);
    }
    for (key, target) in [("convert_run_hours", 0), ("convert_quiet_hours", 1)] {
        if let Some(list) = v.get(key).and_then(Value::as_array) {
            let ok = |w: &str| {
                w.split_once('-').is_some_and(|(a, b)| [a, b].iter().all(|t| t.trim().split_once(':').is_some_and(|(h, m)| h.parse::<u32>().is_ok_and(|h| h < 24) && m.parse::<u32>().is_ok_and(|m| m < 60))))
            };
            let items: Vec<String> = list.iter().filter_map(Value::as_str).map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect();
            if let Some(bad_w) = items.iter().find(|w| !ok(w)) {
                return Err(bad(format!("Окно «{bad_w}» не разобрать: нужен вид 22:00-07:00")));
            }
            if target == 0 {
                c.convert.run_hours = items;
            } else {
                c.convert.quiet_hours = items;
            }
        }
    }
    if let Some(f) = v.get("convert_legacy_profiles").and_then(Value::as_str) {
        c.convert.legacy_profiles = f.trim().to_string();
    }
    if let Some(f) = v.get("ffprobe").and_then(Value::as_str) {
        c.tools.ffprobe = f.trim().to_string();
    }
    if let Some(b) = v.get("auto_backup").and_then(Value::as_bool) {
        c.storage.auto_backup = b;
    }
    c.save(&app.cfg_path).map_err(internal)?;
    Ok(Json(json!({ "ok": true })))
}

async fn check_root(Query(q): Query<HashMap<String, String>>, State(app): State<Shared>) -> ApiResult {
    let mut cfg = app.cfg.read().unwrap().clone();
    cfg.archive.root = q.get("path").cloned().unwrap_or_default().trim().trim_end_matches(['\\', '/']).to_string();
    if cfg.archive.root.is_empty() {
        return Ok(Json(json!({ "ok": false, "error": "Путь пустой" })));
    }
    let res = tokio::task::spawn_blocking(move || indexer::list_cameras(&cfg)).await.map_err(internal)?;
    Ok(Json(match res {
        Ok(names) => json!({ "ok": true, "cameras": names }),
        Err(e) => json!({ "ok": false, "error": e }),
    }))
}

async fn guide_done(State(app): State<Shared>) -> ApiResult {
    with_db(&app, |conn| db::kv_set(conn, "guide_done", "1")).await?;
    Ok(Json(json!({ "ok": true })))
}

/// Starts the server; returns when it stops. Prints the address, opens the browser.
pub async fn serve(app: Shared) -> Result<(), String> {
    let (listen, open) = {
        let c = app.cfg.read().unwrap();
        (c.ui.listen.clone(), c.ui.open_browser)
    };
    let url = format!("http://{listen}");
    let listener = match tokio::net::TcpListener::bind(&listen).await {
        Ok(l) => l,
        Err(e) => {
            // Most likely camclean is already running: just show it.
            eprintln!("⚠️  {listen} занят ({e}). Скорее всего, программа уже запущена — открываю её в браузере.");
            if open {
                open_browser(&url);
            }
            return Ok(());
        }
    };
    crate::stage_api::spawn_background(app.clone());
    spawn_auto_backup(app.clone());
    crate::ai_api::spawn_batch_watch(app.clone());
    eprintln!("🧹 camclean: интерфейс на {url}  (Ctrl+C — выход)");
    if open {
        open_browser(&url);
    }
    axum::serve(listener, router(app)).await.map_err(|e| e.to_string())
}

/// Automatic backup of what the user typed in: first a minute after the start, then every half hour
/// the check "is a copy due and has anything changed" (`backup::auto_tick`).
fn spawn_auto_backup(app: Shared) {
    std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_secs(60));
        loop {
            let cfg = app.cfg.read().unwrap().clone();
            if let Some(name) = backup::auto_tick(&cfg) {
                eprintln!("💾 автоматическая копия: {name}");
            }
            std::thread::sleep(std::time::Duration::from_secs(30 * 60));
        }
    });
}

fn open_browser(url: &str) {
    let _ = std::process::Command::new("cmd").args(["/c", "start", "", url]).spawn();
}

pub fn default_cfg_path() -> std::path::PathBuf {
    config::config_path()
}
