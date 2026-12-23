//! HTTP handlers of the camera path: the map of cameras, one camera, places, cards, packs, films,
//! the travel kit.

use crate::monthly::Handles;
use crate::stage::Unit;
use crate::stage_api::{busy_analysis, file_response};
use crate::web::{bad, internal, ApiErr, ApiResult, Shared};
use crate::{ai, db, films, flow, indexer, packs, people};
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use rusqlite::Connection;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{Duration, Instant};

pub fn routes() -> Router<Shared> {
    Router::new()
        .route("/api/flow", get(map))
        .route("/api/flow/stop", post(stop))
        .route("/api/flow/camera/{name}", get(camera))
        .route("/api/flow/camera/{name}/start", post(start))
        .route("/api/flow/camera/{name}/redo", post(redo))
        .route("/api/flow/camera/{name}/places", get(places).post(places_save))
        .route("/api/flow/camera/{name}/film", post(film_make))
        .route("/api/flow/camera/{name}/pack", post(pack_make))
        .route("/api/deck", get(deck))
        .route("/api/packs", get(packs_list))
        .route("/api/packs/poll", post(packs_poll))
        .route("/api/pack/{id}/ask", post(pack_ask))
        .route("/api/pack/{id}/image/{key}", get(pack_image))
        .route("/api/films", get(films_list))
        .route("/api/film/{id}", get(film_file))
        .route("/api/film/{id}/delete", post(film_delete))
        .route("/api/travel", get(travel))
}

/// Database work with our own error texts.
async fn work<T: Send + 'static>(app: &Shared, f: impl FnOnce(&Connection, &crate::config::Config) -> Result<T, String> + Send + 'static) -> Result<T, ApiErr> {
    let cfg = app.cfg.read().unwrap().clone();
    tokio::task::spawn_blocking(move || {
        let conn = db::open(std::path::Path::new(&cfg.storage.db)).map_err(|e| e.to_string())?;
        f(&conn, &cfg)
    })
    .await
    .map_err(internal)?
    .map_err(bad)
}

fn s(e: rusqlite::Error) -> String {
    e.to_string()
}

/// Why an executor cannot be asked (null: it can), for the buttons of a pack.
fn keys(cfg: &crate::config::Config) -> Value {
    json!({ "gemini": packs::executor_can(cfg, "gemini").err(), "openrouter": packs::executor_can(cfg, "openrouter").err() })
}

/// Counting a camera with a hundred thousand clips takes a moment: the map shows numbers up to
/// half a minute old. Any action clears them.
static CACHE: Mutex<Option<HashMap<i64, (Instant, Value)>>> = Mutex::new(None);

fn forget() {
    *CACHE.lock().unwrap() = None;
}

fn cached(conn: &Connection, cfg: &crate::config::Config, id: i64, age: Duration) -> Result<Value, String> {
    if let Some((t, v)) = CACHE.lock().unwrap().as_ref().and_then(|c| c.get(&id)) {
        if t.elapsed() < age {
            return Ok(v.clone());
        }
    }
    let v = flow::camera(conn, cfg, id).map_err(s)?;
    CACHE.lock().unwrap().get_or_insert_with(HashMap::new).insert(id, (Instant::now(), v.clone()));
    Ok(v)
}

async fn map(State(app): State<Shared>) -> ApiResult {
    let mut v = work(&app, |conn, cfg| {
        let rows: Vec<(i64, i64)> = conn.prepare("SELECT id, files FROM cameras ORDER BY name").and_then(|mut q| q.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?.collect()).map_err(s)?;
        let mut cams = Vec::new();
        for (id, _) in rows {
            cams.push(cached(conn, cfg, id, Duration::from_secs(30))?);
        }
        let known: Vec<String> = cams.iter().filter_map(|c| c["name"].as_str().map(String::from)).collect();
        // Cameras that are on the share but were never read.
        let (new, share) = match indexer::list_cameras(cfg) {
            Ok(l) => (l.into_iter().filter(|n| !known.contains(n)).collect::<Vec<_>>(), json!({ "ok": true })),
            Err(e) => (Vec::new(), json!({ "ok": false, "error": e })),
        };
        Ok(json!({ "cameras": cams, "unread": new, "share": share, "live": cfg.cleanup.is_live(), "cloud": cfg.ai.cloud, "executor": cfg.ai.executor, "keys": keys(cfg) }))
    })
    .await?;
    v["job"] = serde_json::to_value(app.mjob.snapshot()).map_err(internal)?;
    Ok(Json(v))
}

async fn camera(State(app): State<Shared>, Path(name): Path<String>) -> ApiResult {
    let mut v = work(&app, move |conn, cfg| {
        let _ = packs::poll(cfg, conn);
        let id = flow::camera_id(conn, &name)?;
        let mut v = cached(conn, cfg, id, Duration::from_secs(2))?;
        v["packs"] = json!(packs::list(cfg, conn, Some(id)).map_err(s)?);
        v["films_list"] = json!(films::list(conn, Some(id)).map_err(s)?);
        v["run"] = db::kv_get(conn, &format!("flow_last:{id}")).and_then(|t| serde_json::from_str(&t).ok()).unwrap_or(Value::Null);
        v["live"] = json!(cfg.cleanup.is_live());
        v["executor"] = json!(cfg.ai.executor);
        v["keys"] = keys(cfg);
        Ok(v)
    })
    .await?;
    v["job"] = serde_json::to_value(app.mjob.snapshot()).map_err(internal)?;
    Ok(Json(v))
}

async fn start(State(app): State<Shared>, Path(name): Path<String>, body: Option<Json<Value>>) -> ApiResult {
    busy_analysis(&app)?;
    let v = body.map(|Json(v)| v).unwrap_or(Value::Null);
    let opts = flow::Opts { refresh: v["refresh"] == true, only: v["only"].as_str().map(String::from) };
    let h = Handles { index: app.job.clone(), epochs: app.ejob.clone(), m: app.mjob.clone() };
    work(&app, move |conn, cfg| {
        let id = match flow::camera_id(conn, &name) {
            Ok(id) => id,
            // Never read before: the name must be one of the folders of the share.
            Err(_) if indexer::list_cameras(cfg)?.contains(&name) => {
                conn.execute("INSERT OR IGNORE INTO cameras(name) VALUES(?1)", [&name]).map_err(s)?;
                flow::camera_id(conn, &name)?
            }
            Err(e) => return Err(e),
        };
        flow::start(h, cfg.clone(), PathBuf::from(&cfg.storage.db), id, opts)
    })
    .await?;
    forget();
    Ok(Json(json!({ "ok": true })))
}

async fn stop(State(app): State<Shared>) -> ApiResult {
    app.mjob.stop();
    Ok(Json(json!({ "ok": true })))
}

async fn redo(State(app): State<Shared>, Path(name): Path<String>, Json(v): Json<Value>) -> ApiResult {
    busy_analysis(&app)?;
    let stage = v["stage"].as_str().unwrap_or("").to_string();
    let text = work(&app, move |conn, cfg| flow::redo(conn, cfg, flow::camera_id(conn, &name)?, &stage)).await?;
    forget();
    Ok(Json(json!({ "ok": true, "text": text })))
}

async fn places(State(app): State<Shared>, Path(name): Path<String>) -> ApiResult {
    Ok(Json(work(&app, move |conn, _| flow::places(conn, flow::camera_id(conn, &name)?).map_err(s)).await?))
}

async fn places_save(State(app): State<Shared>, Path(name): Path<String>, Json(v): Json<Value>) -> ApiResult {
    busy_analysis(&app)?;
    let n = work(&app, move |conn, cfg| {
        let id = flow::camera_id(conn, &name)?;
        let n = flow::save_places(conn, v["items"].as_array().map(Vec::as_slice).unwrap_or(&[]))?;
        let _ = crate::profiles::export_camera(conn, cfg, id);
        Ok(n)
    })
    .await?;
    forget();
    Ok(Json(json!({ "ok": true, "saved": n })))
}

async fn deck(State(app): State<Shared>, Query(q): Query<HashMap<String, String>>) -> ApiResult {
    forget();
    Ok(Json(
        work(&app, move |conn, _| {
            let id = q.get("camera").filter(|c| !c.is_empty()).map(|c| flow::camera_id(conn, c)).transpose()?;
            flow::deck(conn, id, 60).map_err(s)
        })
        .await?,
    ))
}

// ---------------------------------------------------------------- packs

async fn packs_list(State(app): State<Shared>) -> ApiResult {
    Ok(Json(work(&app, |conn, cfg| Ok(json!({ "packs": packs::list(cfg, conn, None).map_err(s)?, "say_all": packs::say_all(cfg), "score": packs::score(conn).map_err(s)?, "spent_eur": ai::spent_cloud(conn).map_err(s)?, "budget_eur": cfg.ai.budget_eur, "cloud": cfg.ai.cloud, "executor": cfg.ai.executor, "keys": keys(cfg) }))).await?))
}

async fn packs_poll(State(app): State<Shared>) -> ApiResult {
    let n = work(&app, |conn, cfg| packs::poll(cfg, conn)).await?;
    if n > 0 {
        forget();
    }
    Ok(Json(json!({ "ok": true, "new": n })))
}

/// Prepares a pack by hand (the autopilot does it by itself): for a Claude Code chat or another executor.
async fn pack_make(State(app): State<Shared>, Path(name): Path<String>, Json(v): Json<Value>) -> ApiResult {
    busy_analysis(&app)?;
    let kind = v["kind"].as_str().unwrap_or("").to_string();
    if !packs::KINDS.contains(&kind.as_str()) {
        return Err(bad("неизвестный вид пакета"));
    }
    let job = app.sjob.clone();
    job.begin("pack", 1, 0, vec![Unit { name: format!("пакет для ИИ · {name}"), state: "working".into(), ..Default::default() }]).map_err(bad)?;
    let cfg = app.cfg.read().unwrap().clone();
    std::thread::spawn(move || {
        let r = (|| {
            let conn = db::open(std::path::Path::new(&cfg.storage.db)).map_err(|e| e.to_string())?;
            let id = flow::camera_id(&conn, &name)?;
            let made = packs::build(&job, &cfg, &conn, id, &kind, &mut people::Gate::open(&cfg))?;
            job.note(if made.packs.is_empty() { format!("Спрашивать не о чем{}", if made.locked > 0 { format!(": на всех кадрах может быть человек ({})", made.locked) } else { String::new() }) } else { format!("Пакетов: {}, картинок: {}, осталось на ПК: {}", made.packs.len(), made.images, made.locked) });
            Ok(())
        })();
        job.end(r);
        forget();
    });
    Ok(Json(json!({ "ok": true })))
}

async fn pack_ask(State(app): State<Shared>, Path(id): Path<i64>, Json(v): Json<Value>) -> ApiResult {
    let ex = v["executor"].as_str().unwrap_or("").to_string();
    let n = work(&app, move |conn, cfg| packs::ask(cfg, conn, id, &ex)).await?;
    forget();
    Ok(Json(json!({ "ok": true, "answered": n })))
}

async fn pack_image(State(app): State<Shared>, Path((id, key)): Path<(i64, String)>, headers: HeaderMap) -> Response {
    if !key.chars().all(|c| c.is_ascii_alphanumeric()) {
        return StatusCode::NOT_FOUND.into_response();
    }
    let r = work(&app, move |conn, cfg| {
        let d: String = conn.query_row("SELECT dir FROM packs WHERE id=?1", [id], |r| r.get(0)).map_err(s)?;
        std::fs::read(packs::dir(cfg).join(d).join("images").join(format!("{key}.jpg"))).map_err(|e| e.to_string())
    })
    .await;
    match r {
        Ok(b) => file_response(b, "image/jpeg", &headers),
        Err(_) => StatusCode::NOT_FOUND.into_response(),
    }
}

/// Looks for answers of Claude Code in the pack folders while the program runs.
pub fn spawn_pack_watch(app: Shared) {
    std::thread::spawn(move || loop {
        std::thread::sleep(Duration::from_secs(15));
        let cfg = app.cfg.read().unwrap().clone();
        if !packs::dir(&cfg).exists() {
            continue;
        }
        if let Ok(conn) = db::open(std::path::Path::new(&cfg.storage.db)) {
            if let Ok(n) = packs::poll(&cfg, &conn) {
                if n > 0 {
                    forget();
                    eprintln!("📦 прочитаны ответы Claude Code: пакетов {n}");
                }
            }
        }
    });
}

// ---------------------------------------------------------------- films

async fn films_list(State(app): State<Shared>) -> ApiResult {
    Ok(Json(json!({ "films": work(&app, |conn, _| films::list(conn, None).map_err(s)).await? })))
}

async fn film_make(State(app): State<Shared>, Path(name): Path<String>, Json(v): Json<Value>) -> ApiResult {
    busy_analysis(&app)?;
    let what = match v["block"].as_i64() {
        Some(b) => films::What::Block(b),
        None => films::What::Days { hd: v["hd"] == true },
    };
    let job = app.sjob.clone();
    job.begin("film", 1, 0, vec![Unit { name: format!("фильм · {name}"), state: "working".into(), ..Default::default() }]).map_err(bad)?;
    let cfg = app.cfg.read().unwrap().clone();
    std::thread::spawn(move || {
        let r = (|| {
            let conn = db::open(std::path::Path::new(&cfg.storage.db)).map_err(|e| e.to_string())?;
            let id = flow::camera_id(&conn, &name)?;
            if let Some(f) = films::make(&job, &cfg, &conn, id, what)? {
                job.note(format!("🎬 Готово за {:.0} с: кадров {}", f["secs"].as_f64().unwrap_or(0.0), f["frames"]));
            }
            Ok(())
        })();
        job.end(r);
        forget();
    });
    Ok(Json(json!({ "ok": true })))
}

async fn film_file(State(app): State<Shared>, Path(id): Path<i64>, headers: HeaderMap) -> Response {
    let r = work(&app, move |conn, cfg| std::fs::read(films::path_of(conn, cfg, id).ok_or("нет такого фильма")?).map_err(|e| e.to_string())).await;
    match r {
        Ok(b) => file_response(b, "video/mp4", &headers),
        Err(_) => StatusCode::NOT_FOUND.into_response(),
    }
}

async fn film_delete(State(app): State<Shared>, Path(id): Path<i64>) -> ApiResult {
    work(&app, move |conn, cfg| films::delete(conn, cfg, id)).await?;
    forget();
    Ok(Json(json!({ "ok": true })))
}

// ---------------------------------------------------------------- the travel kit

async fn travel(State(app): State<Shared>, Query(q): Query<HashMap<String, String>>) -> ApiResult {
    let gib = q.get("gib").and_then(|g| g.parse::<f64>().ok()).unwrap_or(200.0);
    Ok(Json(
        work(&app, move |conn, cfg| {
            let mut v = flow::travel(conn, gib).map_err(s)?;
            v["root"] = json!(cfg.archive.root);
            Ok(v)
        })
        .await?,
    ))
}
