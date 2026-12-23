//! HTTP handlers of stage M4: AI for doubtful clips (overview and forecast, start, pictures sent,
//! connection checks, AI settings) and the user's own verdict about a clip.

use crate::web::{bad, internal, with_db, ApiErr, ApiResult, Shared};
use crate::{ai, db, escalate, providers};
use axum::extract::{Path, State};
use axum::http::{header, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::{json, Value};
use std::path::PathBuf;

pub fn routes() -> Router<Shared> {
    Router::new()
        .route("/api/ai/overview", get(overview))
        .route("/api/stage/escalate/start", post(start))
        .route("/api/ai/grid/{id}", get(grid))
        .route("/api/ai/request/{id}", get(request))
        .route("/api/ai/check", post(check))
        .route("/api/ai/batch/collect", post(batch_collect))
        .route("/api/ai/settings", get(settings_get).post(settings_set))
        .route("/api/clip/verdict", post(clip_verdict))
}

async fn overview(State(app): State<Shared>) -> ApiResult {
    let cfg = app.cfg.read().unwrap().clone();
    Ok(Json(with_db(&app, move |conn| escalate::overview(conn, &cfg)).await?))
}

async fn start(State(app): State<Shared>, body: Option<Json<Value>>) -> ApiResult {
    crate::stage_api::busy_analysis(&app)?;
    let v = body.map(|Json(v)| v).unwrap_or(Value::Null);
    let ids: Option<Vec<i64>> = v.get("epochs").and_then(|a| serde_json::from_value::<Vec<i64>>(a.clone()).ok()).filter(|v| !v.is_empty());
    let limit = v.get("limit").and_then(Value::as_u64).filter(|n| *n > 0).map(|n| n as usize);
    let opts = escalate::EscOpts { limit, local: v.get("local").and_then(Value::as_bool).unwrap_or(true), cloud: v.get("cloud").and_then(Value::as_bool).unwrap_or(true), since: None };
    if !opts.local && !opts.cloud {
        return Err(bad("Выберите хотя бы один проход: Ollama или облако"));
    }
    let (cfg, job) = (app.cfg.read().unwrap().clone(), app.sjob.clone());
    let db_path = PathBuf::from(&cfg.storage.db);
    db::open(&db_path).map_err(|e| bad(format!("База данных: {e}")))?;
    tokio::task::spawn_blocking(move || escalate::start(job, cfg, db_path, ids, opts)).await.map_err(internal)?.map_err(bad)?;
    Ok(Json(json!({ "ok": true })))
}

/// The picture a request showed to a model (from the cache; file name from the database only).
async fn grid(State(app): State<Shared>, Path(id): Path<i64>) -> Response {
    let cache = PathBuf::from(&app.cfg.read().unwrap().storage.cache);
    let name = with_db(&app, move |conn| conn.query_row("SELECT grid FROM ai_requests WHERE id=?1", [id], |r| r.get::<_, Option<String>>(0))).await;
    let Ok(Some(name)) = name else { return (StatusCode::NOT_FOUND, "нет такой сетки").into_response() };
    let stem = name.strip_suffix(".jpg").unwrap_or("");
    if stem.is_empty() || !stem.chars().all(|c| c.is_ascii_hexdigit()) {
        return (StatusCode::NOT_FOUND, "нет такой сетки").into_response();
    }
    let file = cache.join("ai").join(&name);
    match tokio::task::spawn_blocking(move || std::fs::read(file)).await.unwrap_or_else(|e| Err(std::io::Error::other(e.to_string()))) {
        Ok(b) => ([(header::CONTENT_TYPE, HeaderValue::from_static("image/jpeg")), (header::CACHE_CONTROL, HeaderValue::from_static("private, max-age=3600"))], b).into_response(),
        Err(_) => (StatusCode::NOT_FOUND, "файл сетки удалён из кэша").into_response(),
    }
}

async fn request(State(app): State<Shared>, Path(id): Path<i64>) -> ApiResult {
    Ok(Json(with_db(&app, move |conn| escalate::request_detail(conn, id)).await?))
}

/// "Проверить пакеты": asks Google about every open batch and writes the answers that are ready.
async fn batch_collect(State(app): State<Shared>) -> ApiResult {
    let cfg = app.cfg.read().unwrap().clone();
    let db_path = PathBuf::from(&cfg.storage.db);
    let res = tokio::task::spawn_blocking(move || -> Result<escalate::Collected, String> {
        let conn = db::open(&db_path).map_err(|e| e.to_string())?;
        escalate::collect(&conn, &cfg)
    })
    .await
    .map_err(internal)?
    .map_err(bad)?;
    Ok(Json(json!({
        "ok": true, "waiting": res.waiting, "finished": res.finished, "failed": res.failed, "requests": res.requests, "clips": res.clips, "resolved": res.resolved, "eur": res.eur,
        "errors": res.errors, "text": res.summary().unwrap_or_else(|| "Открытых пакетов нет".into()),
    })))
}

/// Background: answers of batches are picked up a little after the start and then every 20 minutes
/// while any job is open (a GET per job; nothing is sent).
pub fn spawn_batch_watch(app: Shared) {
    std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_secs(20));
        loop {
            let cfg = app.cfg.read().unwrap().clone();
            if let Ok(conn) = db::open(&PathBuf::from(&cfg.storage.db)) {
                if escalate::has_open_batches(&conn) {
                    match escalate::collect(&conn, &cfg) {
                        Ok(c) => {
                            if let Some(s) = c.summary() {
                                eprintln!("☁️ {s}");
                            }
                        }
                        Err(e) => eprintln!("☁️ пакеты Gemini: {e}"),
                    }
                }
            }
            std::thread::sleep(std::time::Duration::from_secs(20 * 60));
        }
    });
}

async fn check(State(app): State<Shared>, Json(v): Json<Value>) -> ApiResult {
    let cfg = app.cfg.read().unwrap().clone();
    let what = v.get("what").and_then(Value::as_str).unwrap_or("ollama").to_string();
    let res = tokio::task::spawn_blocking(move || -> Value {
        if what == "gemini" {
            // Checks the key and the model name only: no picture leaves the PC.
            match providers::Gemini::connect(&cfg).and_then(|g| g.check()) {
                Ok(name) => json!({ "ok": true, "text": format!("ключ принят, модель «{name}» доступна (кадры не отправлялись)") }),
                Err(e) => json!({ "ok": false, "text": e }),
            }
        } else if what == "openrouter" {
            match providers::OpenRouter::connect(&cfg).and_then(|g| g.check()) {
                Ok(t) => json!({ "ok": true, "text": format!("{t} (кадры не отправлялись)") }),
                Err(e) => json!({ "ok": false, "text": e }),
            }
        } else {
            match providers::Ollama::status(&cfg.ai.ollama) {
                Ok(st) => {
                    let ok = st.has_model && st.model_vision;
                    let text = if ok {
                        format!("Ollama {} работает, модель «{}» установлена и видит картинки", st.version, cfg.ai.ollama.model)
                    } else if st.has_model {
                        format!("модель «{}» не умеет смотреть на картинки — нужна модель со зрением", cfg.ai.ollama.model)
                    } else {
                        format!("Ollama {} работает, но модели «{}» нет: выполните ollama pull {}", st.version, cfg.ai.ollama.model, cfg.ai.ollama.model)
                    };
                    json!({ "ok": ok, "text": text, "vision": st.vision, "models": st.models })
                }
                Err(e) => json!({ "ok": false, "text": e }),
            }
        }
    })
    .await
    .map_err(internal)?;
    Ok(Json(res))
}

async fn settings_get(State(app): State<Shared>) -> ApiResult {
    let c = app.cfg.read().unwrap().clone();
    let (key_ok, key_src) = providers::gemini_key_source(&c.ai.gemini);
    let (or_ok, or_src) = providers::openrouter_key_source(&c.ai.openrouter);
    let a = &c.ai;
    Ok(Json(json!({
        "budget_eur": a.budget_eur, "cloud": a.cloud_mode(), "person_conf": a.person_conf, "executor": a.executor, "min_conf": a.min_conf, "never_cloud_roles": a.never_cloud_roles,
        "ollama": { "enabled": a.ollama.enabled, "url": a.ollama.url, "model": a.ollama.model, "threads": a.ollama.threads, "timeout_secs": a.ollama.timeout_secs },
        "gemini": { "model": a.gemini.model, "key_env": a.gemini.key_env, "key_file": a.gemini.key_file, "key_ok": key_ok, "key_source": key_src,
                    "usd_in_per_m": a.gemini.usd_in_per_m, "usd_out_per_m": a.gemini.usd_out_per_m, "eur_per_usd": a.gemini.eur_per_usd,
                    "batch": a.gemini.batch, "batch_discount": a.gemini.batch_discount },
        "openrouter": { "model": a.openrouter.model, "key_env": a.openrouter.key_env, "key_file": a.openrouter.key_file, "key_ok": or_ok, "key_source": or_src },
    })))
}

async fn settings_set(State(app): State<Shared>, Json(v): Json<Value>) -> ApiResult {
    let mut warn = Vec::new();
    {
        let mut c = app.cfg.write().unwrap();
        let a = &mut c.ai;
        let f = |k: &str| v.get(k).and_then(Value::as_f64);
        if let Some(b) = f("budget_eur") {
            a.budget_eur = b.clamp(0.0, 1000.0);
        }
        if let Some(m) = v.get("cloud").and_then(Value::as_str) {
            a.cloud = match m {
                "on" => "on",
                "off" => "off",
                _ => "dry",
            }
            .into();
        }
        if let Some(x) = f("person_conf") {
            a.person_conf = x.clamp(0.05, 0.35);
        }
        if let Some(e) = v.get("executor").and_then(Value::as_str).filter(|e| matches!(*e, "gemini" | "openrouter" | "none")) {
            a.executor = e.into();
        }
        if let Some(m) = f("min_conf") {
            a.min_conf = m.clamp(0.3, 0.99);
        }
        if let Some(o) = v.get("ollama") {
            if let Some(b) = o.get("enabled").and_then(Value::as_bool) {
                a.ollama.enabled = b;
            }
            if let Some(u) = o.get("url").and_then(Value::as_str) {
                let u = u.trim().trim_end_matches('/');
                if !u.is_empty() && !(u.starts_with("http://") || u.starts_with("https://")) {
                    return Err(bad("Адрес Ollama должен начинаться с http://"));
                }
                a.ollama.url = if u.is_empty() { crate::config::Ollama::default().url } else { u.to_string() };
            }
            if let Some(m) = o.get("model").and_then(Value::as_str) {
                let m = m.trim();
                a.ollama.model = if m.is_empty() { crate::config::Ollama::default().model } else { m.to_string() };
            }
            if let Some(t) = o.get("threads").and_then(Value::as_u64) {
                a.ollama.threads = t.min(64) as u32;
            }
        }
        if let Some(g) = v.get("gemini") {
            if let Some(m) = g.get("model").and_then(Value::as_str).map(str::trim).filter(|m| !m.is_empty()) {
                if !m.chars().all(|c| c.is_ascii_alphanumeric() || "-._".contains(c)) {
                    return Err(bad("Недопустимое имя модели"));
                }
                a.gemini.model = m.to_string();
            }
            if let Some(k) = g.get("key_env").and_then(Value::as_str) {
                a.gemini.key_env = k.trim().to_string();
            }
            if let Some(k) = g.get("key_file").and_then(Value::as_str) {
                let k = k.trim().to_string();
                let rel = !k.is_empty() && !std::path::Path::new(&k).is_absolute();
                if rel && !k.replace('\\', "/").starts_with("local/") {
                    warn.push("файл ключа внутри папки проекта должен лежать в local/ (она не попадает в git)");
                }
                a.gemini.key_file = k;
            }
            if let Some(b) = g.get("batch").and_then(Value::as_bool) {
                a.gemini.batch = b;
            }
            for (key, slot) in [("usd_in_per_m", &mut a.gemini.usd_in_per_m), ("usd_out_per_m", &mut a.gemini.usd_out_per_m), ("eur_per_usd", &mut a.gemini.eur_per_usd), ("batch_discount", &mut a.gemini.batch_discount)] {
                if let Some(x) = g.get(key).and_then(Value::as_f64) {
                    *slot = x.clamp(0.0, 1000.0);
                }
            }
            a.gemini.batch_discount = a.gemini.batch_discount.clamp(0.05, 1.0);
        }
        if let Some(o) = v.get("openrouter") {
            if let Some(m) = o.get("model").and_then(Value::as_str).map(str::trim).filter(|m| !m.is_empty()) {
                if !m.chars().all(|c| c.is_ascii_alphanumeric() || "-._/:".contains(c)) {
                    return Err(bad("Недопустимое имя модели"));
                }
                a.openrouter.model = m.to_string();
            }
            if let Some(k) = o.get("key_env").and_then(Value::as_str) {
                a.openrouter.key_env = k.trim().to_string();
            }
            if let Some(k) = o.get("key_file").and_then(Value::as_str) {
                a.openrouter.key_file = k.trim().to_string();
            }
        }
        c.save(&app.cfg_path).map_err(internal)?;
    }
    Ok(Json(json!({ "ok": true, "warn": warn })))
}

async fn clip_verdict(State(app): State<Shared>, Json(v): Json<Value>) -> ApiResult {
    let cam = v.get("cam").and_then(Value::as_i64).ok_or_else(|| bad("нужен cam"))?;
    let path = v.get("p").and_then(Value::as_str).ok_or_else(|| bad("нужен p"))?.to_string();
    let cls = v.get("cls").and_then(Value::as_str).unwrap_or("").to_string();
    let res = with_db(&app, move |conn| Ok(ai::user_verdict(conn, cam, &path, &cls))).await?;
    match res {
        Ok(after) => Ok(Json(json!({ "ok": true, "det": after }))),
        Err(e) => Err(ApiErr(StatusCode::BAD_REQUEST, e)),
    }
}
