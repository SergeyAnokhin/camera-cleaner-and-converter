//! HTTP handlers of the AI journal: the list, one question in full (what went out and what came
//! back), its picture, and a test question with a synthetic picture (no archive frame leaves the PC).

use crate::providers::{Formats, Gemini, Ollama, Provider};
use crate::web::{bad, internal, with_db, ApiResult, Shared};
use crate::{ailog, db};
use axum::extract::{Path, Query, State};
use axum::http::{header, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::{json, Value};
use std::collections::HashMap;

pub fn routes() -> Router<Shared> {
    Router::new()
        .route("/api/ailog", get(list))
        .route("/api/ailog/test", post(test))
        .route("/api/ailog/{id}", get(one))
        .route("/api/ailog/{id}/image", get(image))
}

async fn list(State(app): State<Shared>, Query(q): Query<HashMap<String, String>>) -> ApiResult {
    let limit: i64 = q.get("limit").and_then(|s| s.parse().ok()).unwrap_or(30).clamp(1, 200);
    let v = with_db(&app, move |conn| {
        ailog::close_stale(conn);
        Ok(json!({ "items": ailog::list(conn, limit)?, "typical_ms": { "gemini": ailog::typical_ms(conn, "gemini", "zones"), "ollama": ailog::typical_ms(conn, "ollama", "zones") } }))
    })
    .await?;
    Ok(Json(v))
}

/// `last` = the newest question (it may still be on its way).
async fn one(State(app): State<Shared>, Path(id): Path<String>) -> ApiResult {
    let id = if id == "last" { None } else { Some(id.parse::<i64>().map_err(|_| bad("номер или last"))?) };
    let v = with_db(&app, move |conn| ailog::get(conn, id)).await?;
    match v {
        Some(v) => Ok(Json(v)),
        None => Err(crate::web::ApiErr(StatusCode::NOT_FOUND, "запросов к ИИ ещё не было".into())),
    }
}

async fn image(State(app): State<Shared>, Path(id): Path<i64>) -> Response {
    let cfg = app.cfg.read().unwrap().clone();
    let r = tokio::task::spawn_blocking(move || -> Result<Vec<u8>, String> {
        let conn = db::open(std::path::Path::new(&cfg.storage.db)).map_err(|e| e.to_string())?;
        let name: Option<String> = conn.query_row("SELECT image FROM ai_log WHERE id=?1", [id], |r| r.get(0)).map_err(|e| e.to_string())?;
        let name = name.ok_or("картинка уже удалена (хранятся последние 40)")?;
        std::fs::read(ailog::dir(&cfg).join(name)).map_err(|e| e.to_string())
    })
    .await;
    match r {
        Ok(Ok(b)) => ([(header::CONTENT_TYPE, HeaderValue::from_static("image/jpeg")), (header::CACHE_CONTROL, HeaderValue::from_static("private, max-age=3600"))], b).into_response(),
        Ok(Err(e)) => (StatusCode::NOT_FOUND, e).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}

/// A test question with a synthetic picture: shows which model really answers, how long it takes and
/// what it costs. Gemini needs the cloud mode "on", a key and budget (no epoch is involved).
async fn test(State(app): State<Shared>, Json(v): Json<Value>) -> ApiResult {
    let want = v.get("provider").and_then(Value::as_str).unwrap_or("gemini").to_string();
    if !["gemini", "ollama"].contains(&want.as_str()) {
        return Err(bad("provider: gemini или ollama"));
    }
    let cfg = app.cfg.read().unwrap().clone();
    let res = tokio::task::spawn_blocking(move || -> Result<Value, String> {
        let conn = db::open(std::path::Path::new(&cfg.storage.db)).map_err(|e| e.to_string())?;
        if want == "gemini" {
            if cfg.ai.cloud_mode() != "on" {
                return Err("облачный ИИ не включён (Настройки → ИИ): сейчас режим не «включено», кадры в облако не уходят".into());
            }
            let (spent, est) = (crate::ai::spent(&conn, "gemini").unwrap_or(0.0), crate::ai::est_request_eur(&conn, &cfg));
            if spent + est > cfg.ai.budget_eur {
                return Err(format!("бюджет облака исчерпан ({spent:.2} из {:.2} €)", cfg.ai.budget_eur));
            }
        }
        let jpeg = test_picture(&cfg.tools.ffmpeg)?;
        let inner: Box<dyn Provider> = if want == "gemini" { Box::new(Gemini::connect(&cfg)?) } else { Box::new(Ollama::connect(&cfg.ai.ollama)?) };
        let schema = json!({ "type": "object", "properties": { "model": { "type": "string" }, "sees": { "type": "string" } }, "required": ["model", "sees"] });
        let schema_g = json!({ "type": "OBJECT", "properties": { "model": { "type": "STRING" }, "sees": { "type": "STRING" } }, "required": ["model", "sees"] });
        let p = ailog::Logged { inner: inner.as_ref(), cfg: &cfg, kind: "test" };
        let out = p.ask_json(&jpeg, "This is a connection test, not a real question. Reply with JSON only: {\"model\": <the exact name of the model you are>, \"sees\": <one short phrase about the picture>}.", &Formats { standard: schema, gemini: schema_g });
        if want == "gemini" {
            let (state, cost, ms, err) = match &out {
                Ok(a) => ("ok", a.cost_eur, a.ms, None),
                Err(e) => ("error", 0.0, 0, Some(e.clone())),
            };
            let _ = conn.execute(
                "INSERT INTO ai_requests(provider,model,state,clips,hash,est_eur,cost_eur,ms,err,at) VALUES('gemini',?1,?2,0,'test',?3,?3,?4,?5,?6)",
                rusqlite::params![inner.model(), state, cost, ms, err, db::now()],
            );
        }
        let a = out?;
        Ok(json!({
            "ok": true, "provider": inner.id(), "asked": inner.model(), "server_says": a.model_seen, "self_claim": a.text,
            "ms": a.ms, "tokens_in": a.tokens_in, "tokens_out": a.tokens_out, "cost_eur": a.cost_eur,
        }))
    })
    .await
    .map_err(internal)?
    .map_err(bad)?;
    Ok(Json(res))
}

/// A flat test card, made by ffmpeg: nothing from the archive.
fn test_picture(ffmpeg: &str) -> Result<Vec<u8>, String> {
    let out = std::process::Command::new(ffmpeg)
        .args(["-nostdin", "-v", "error", "-f", "lavfi", "-i", "testsrc=size=320x180:rate=1:duration=1", "-frames:v", "1", "-f", "image2pipe", "-vcodec", "mjpeg", "-"])
        .output()
        .map_err(|e| format!("ffmpeg: {e}"))?;
    if out.stdout.is_empty() {
        return Err("ffmpeg не сделал тестовую картинку".into());
    }
    Ok(out.stdout)
}
