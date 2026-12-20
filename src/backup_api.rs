//! HTTP handlers of the backup screen (⚙️ Настройки → 💾 Резервная копия). The logic is in `backup.rs`.

use crate::config::Config;
use crate::web::{bad, internal, ApiResult, Shared};
use crate::{backup, db, profiles};
use axum::extract::{DefaultBodyLimit, Path, State};
use axum::http::{header, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::{json, Value};

pub fn routes() -> Router<Shared> {
    Router::new()
        .route("/api/backup/list", get(list))
        .route("/api/backup/create", post(create))
        .route("/api/backup/file/{name}", get(file))
        // a copy chosen on disk arrives as text: decisions with their clip lists make it big
        .route("/api/backup/restore", post(restore).layer(DefaultBodyLimit::max(256 * 1024 * 1024)))
}

async fn list(State(app): State<Shared>) -> ApiResult {
    let cfg = app.cfg.read().unwrap().clone();
    let dir = backup::dir(&cfg).display().to_string();
    let auto = cfg.storage.auto_backup;
    let items = tokio::task::spawn_blocking(move || backup::list(&cfg)).await.map_err(internal)?;
    Ok(Json(json!({ "dir": dir, "auto": auto, "items": items })))
}

async fn create(State(app): State<Shared>) -> ApiResult {
    let cfg = app.cfg.read().unwrap().clone();
    let res = tokio::task::spawn_blocking(move || {
        let conn = db::open(std::path::Path::new(&cfg.storage.db)).map_err(|e| e.to_string())?;
        backup::write(&conn, &cfg, "manual")
    })
    .await
    .map_err(internal)?
    .map_err(internal)?;
    let (path, meta) = res;
    Ok(Json(json!({ "ok": true, "name": path.file_name().map(|n| n.to_string_lossy().into_owned()), "path": path.display().to_string(), "summary": meta["summary"] })))
}

async fn file(State(app): State<Shared>, Path(name): Path<String>) -> Response {
    if !backup::name_ok(&name) {
        return (StatusCode::BAD_REQUEST, "bad name").into_response();
    }
    let path = backup::dir(&app.cfg.read().unwrap()).join(&name);
    match tokio::task::spawn_blocking(move || std::fs::read(path)).await {
        Ok(Ok(bytes)) => (
            [
                (header::CONTENT_TYPE, HeaderValue::from_static("application/json")),
                (header::CONTENT_DISPOSITION, HeaderValue::from_str(&format!("attachment; filename=\"{name}\"")).unwrap_or(HeaderValue::from_static("attachment"))),
                (header::CACHE_CONTROL, HeaderValue::from_static("no-store")),
            ],
            bytes,
        )
            .into_response(),
        _ => (StatusCode::NOT_FOUND, "no such copy").into_response(),
    }
}

/// `{name}` (a copy in the folder) or `{content}` (the text of a chosen file); `dry` (default) = a preview.
async fn restore(State(app): State<Shared>, Json(v): Json<Value>) -> ApiResult {
    let dry = v.get("dry").and_then(Value::as_bool).unwrap_or(true);
    if !dry {
        let busy = app.job.snapshot().running || app.ejob.snapshot().running || app.sjob.running() || app.ajob.running() || app.cjob.running() || app.mjob.running();
        if busy {
            return Err(bad("Сейчас идёт задача (индекс, анализ, перенос, пережатие или «Раз в месяц»): восстановление меняет эпохи, дождитесь окончания или остановите её"));
        }
    }
    let cfg = app.cfg.read().unwrap().clone();
    let (name, content) = (v.get("name").and_then(Value::as_str).map(str::to_string), v.get("content").and_then(Value::as_str).map(str::to_string));
    let (report, new_cfg) = tokio::task::spawn_blocking(move || -> Result<(Value, Option<Config>), String> {
        let doc = match (name, content) {
            (Some(n), _) => backup::read_named(&cfg, &n)?,
            (None, Some(text)) => backup::parse(&text)?,
            _ => return Err("нужно имя копии или содержимое файла".into()),
        };
        let conn = db::open(std::path::Path::new(&cfg.storage.db)).map_err(|e| e.to_string())?;
        let out = backup::restore(&conn, &cfg, &doc, dry)?;
        if !dry {
            export_profiles(&conn, new_or(&out.config, &cfg));
        }
        Ok((serde_json::to_value(&out.report).map_err(|e| e.to_string())?, out.config))
    })
    .await
    .map_err(internal)?
    .map_err(bad)?;
    if let Some(c) = new_cfg {
        c.save(&app.cfg_path).map_err(internal)?;
        *app.cfg.write().unwrap() = c;
    }
    Ok(Json(json!({ "ok": true, "report": report })))
}

fn new_or<'a>(new: &'a Option<Config>, old: &'a Config) -> &'a Config {
    new.as_ref().unwrap_or(old)
}

/// Rewrites `profiles/<camera>.toml` after a restore; one camera without records does not stop the others.
fn export_profiles(conn: &rusqlite::Connection, cfg: &Config) {
    let ids: Vec<i64> = conn
        .prepare("SELECT DISTINCT camera_id FROM epochs")
        .and_then(|mut st| st.query_map([], |r| r.get(0))?.collect::<Result<_, _>>())
        .unwrap_or_default();
    for id in ids {
        let _ = profiles::export_camera(conn, cfg, id);
    }
}
