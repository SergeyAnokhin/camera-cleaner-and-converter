//! HTTP handler of "ИИ предложит зоны" on the epoch screen. The answer is a proposal only: it is
//! sent to the page, which shows it for the user to correct; nothing is written to the epoch here.

use crate::providers::{Gemini, Ollama, Provider};
use crate::web::{bad, internal, ApiResult, Shared};
use crate::emptygate::{self, Gate};
use crate::{ai, db, epochs, profiles, zonesuggest};
use axum::extract::{Path, State};
use axum::routing::post;
use axum::{Json, Router};
use rusqlite::{params, Connection};
use serde_json::{json, Value};
use std::path::PathBuf;

pub fn routes() -> Router<Shared> {
    Router::new().route("/api/epoch/{id}/zones/suggest", post(suggest)).route("/api/epoch/{id}/draft/clear", post(draft_clear))
}

/// "Отклонить" on an AI draft: the draft goes, the epoch stays as it is.
async fn draft_clear(State(app): State<Shared>, Path(id): Path<i64>) -> ApiResult {
    crate::web::with_db(&app, move |conn| {
        profiles::clear_draft(conn, id);
        Ok(())
    })
    .await?;
    Ok(Json(json!({ "ok": true })))
}

/// Why the cloud cannot be used for this epoch's clips (pictures picked by motion) right now (`None` = it can).
/// Rooms and the nursery never: a frame around an event is where a person is.
pub(crate) fn cloud_blocker(conn: &Connection, cfg: &crate::config::Config, epoch_id: i64) -> Option<String> {
    if cfg.ai.cloud_mode() != "on" {
        return Some("облачный ИИ не включён (Настройки → ИИ)".into());
    }
    if let Some(why) = ai::epoch_refusal(conn, cfg, epoch_id) {
        return Some(why);
    }
    budget_blocker(conn, cfg)
}

/// The same for a question about a still frame of the epoch (the zone hint): a room or the nursery may ask it about a
/// frame that was checked for people and confirmed on the sheet, and about nothing else.
pub(crate) fn frame_blocker(conn: &Connection, cfg: &crate::config::Config, epoch_id: i64) -> Option<String> {
    if cfg.ai.cloud_mode() != "on" {
        return Some("облачный ИИ не включён (Настройки → ИИ)".into());
    }
    if let Gate::Refused(why) = emptygate::gate_for_epoch(conn, cfg, epoch_id) {
        return Some(why);
    }
    budget_blocker(conn, cfg)
}

fn budget_blocker(conn: &Connection, cfg: &crate::config::Config) -> Option<String> {
    if crate::providers::gemini_key_source(&cfg.ai.gemini).0 {
        let (spent, est) = (ai::spent(conn, "gemini").unwrap_or(0.0), ai::est_request_eur(conn, cfg));
        if spent + est > cfg.ai.budget_eur {
            return Some(format!("бюджет облака исчерпан ({spent:.2} из {:.2} €)", cfg.ai.budget_eur));
        }
        None
    } else {
        Some("нет ключа Gemini (Настройки → ИИ)".into())
    }
}

fn log_cloud_request(conn: &Connection, model: &str, epoch_id: i64, day: i64, r: &Result<crate::zonesuggest::Suggestion, String>) {
    let (state, tin, tout, cost, ms, err) = match r {
        Ok(s) => ("ok", s.reply.tokens_in, s.reply.tokens_out, s.reply.cost_eur, s.reply.ms, None),
        Err(e) => ("error", 0, 0, 0.0, 0, Some(e.clone())),
    };
    // Counted in the budget like every cloud request; `clips` = 0 marks it as a zone question.
    let _ = conn.execute(
        "INSERT INTO ai_requests(provider,model,state,clips,hash,tokens_in,tokens_out,est_eur,cost_eur,ms,err,at) VALUES('gemini',?1,?2,0,?3,?4,?5,?6,?6,?7,?8,?9)",
        params![model, state, format!("zones:{}:{epoch_id}:{day}", zonesuggest::PROMPT_VER), tin, tout, cost, ms, err, db::now()],
    );
}

/// The days an epoch covers: (camera, from, to), `to` exclusive. The first epoch of a camera reaches back to the start.
pub(crate) fn epoch_range(conn: &Connection, epoch_id: i64) -> Result<(i64, i64, i64), String> {
    let (cam, start): (i64, i64) = conn.query_row("SELECT camera_id, start_day FROM epochs WHERE id=?1", [epoch_id], |r| Ok((r.get(0)?, r.get(1)?))).map_err(|_| "эпоха не найдена".to_string())?;
    let first: i64 = conn.query_row("SELECT min(start_day) FROM epochs WHERE camera_id=?1", [cam], |r| r.get(0)).map_err(|e| e.to_string())?;
    let next: Option<i64> = conn.query_row("SELECT min(start_day) FROM epochs WHERE camera_id=?1 AND start_day>?2", params![cam, start], |r| r.get(0)).map_err(|e| e.to_string())?;
    Ok((cam, if start == first { i64::MIN } else { start }, next.unwrap_or(i64::MAX)))
}

/// Days with a frame in the epoch, ordinary (colour, not too dark) ones when there are any: (days, camera).
pub(crate) fn frame_days(conn: &Connection, epoch_id: i64) -> Result<(Vec<i64>, i64), String> {
    let (cam, from, to) = epoch_range(conn, epoch_id)?;
    let mut st = conn.prepare("SELECT day, coalesce(bright,0), coalesce(sat,0) FROM epoch_days WHERE camera_id=?1 AND state=1 AND day>=?2 AND day<?3 ORDER BY day").map_err(|e| e.to_string())?;
    let all: Vec<(i64, f64, f64)> = st.query_map(params![cam, from, to], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).map_err(|e| e.to_string())?.flatten().collect();
    let good: Vec<i64> = all.iter().filter(|d| d.2 >= f64::from(profiles::IR_SAT) && d.1 >= f64::from(profiles::DARK_BRIGHT)).map(|d| d.0).collect();
    Ok((if good.is_empty() { all.iter().map(|d| d.0).collect() } else { good }, cam))
}

/// A frame to ask about when the caller names none: the middle one of the epoch's ordinary frames.
pub(crate) fn pick_day(conn: &Connection, epoch_id: i64) -> Result<i64, String> {
    let (days, _) = frame_days(conn, epoch_id)?;
    days.get(days.len() / 2).copied().ok_or_else(|| "у эпохи нет ни одного кадра: запустите этап «Эпохи»".to_string())
}

/// Keeps the answer as the epoch's draft (the epoch itself is not touched; the user accepts it later).
fn save_draft(conn: &Connection, epoch_id: i64, source: &str, s: &zonesuggest::Suggestion) {
    let note = format!("ходят: {} кл., шум: {} кл. из {}", s.walk, s.noise, zonesuggest::CELLS);
    let _ = conn.execute(
        "INSERT OR REPLACE INTO epoch_drafts(epoch_id,role,name,zones,source,note,created) VALUES(?1,?2,?3,?4,?5,?6,?7)",
        params![epoch_id, s.role.unwrap_or(""), s.name, profiles::zones_json(&s.zones), source, note, db::now()],
    );
}

async fn suggest(State(app): State<Shared>, Path(id): Path<i64>, Json(v): Json<Value>) -> ApiResult {
    let day_arg = v.get("day").and_then(Value::as_i64);
    let save = v.get("save").and_then(Value::as_bool).unwrap_or(false);
    let want = v.get("provider").and_then(Value::as_str).unwrap_or("auto").to_string();
    if !["auto", "ollama", "gemini"].contains(&want.as_str()) {
        return Err(bad("provider: auto, ollama или gemini"));
    }
    let cfg = app.cfg.read().unwrap().clone();
    let db_path = PathBuf::from(&cfg.storage.db);
    let res = tokio::task::spawn_blocking(move || -> Result<Value, String> {
        let conn = db::open(&db_path).map_err(|e| e.to_string())?;
        let (cam, role): (i64, String) = conn.query_row("SELECT camera_id, role FROM epochs WHERE id=?1", [id], |r| Ok((r.get(0)?, r.get(1)?))).map_err(|_| "эпоха не найдена".to_string())?;
        let day = match day_arg {
            Some(d) => d,
            None => pick_day(&conn, id)?,
        };
        let frame = epochs::frame_path(&cfg, cam, day);
        if !frame.exists() {
            return Err("для этого дня нет кадра: запустите этап «Эпохи»".into());
        }
        // Which model: "auto" takes the cloud one when this epoch may go there (it is quicker and
        // costs a fraction of a cent), else the local one. The gate is the one every cloud picture passes.
        let blocker = frame_blocker(&conn, &cfg, id);
        let cloud = match want.as_str() {
            "gemini" => {
                if let Some(b) = &blocker {
                    return Err(format!("в облако нельзя: {b}"));
                }
                true
            }
            "ollama" => false,
            _ => blocker.is_none(),
        };
        let (day, jpeg) = match (cloud, emptygate::gate_for_epoch(&conn, &cfg, id)) {
            // a room or the nursery: the middle one of the frames the user confirmed, and a last look at the picture itself
            (true, Gate::Cleared(frames)) => {
                let c = &frames[frames.len() / 2];
                let tmp = std::path::Path::new(&cfg.storage.cache).join("ai").join(format!("zones-{}.jpg", std::process::id()));
                let _ = std::fs::create_dir_all(tmp.parent().unwrap_or(std::path::Path::new(".")));
                std::fs::write(&tmp, emptygate::read_cleared(c)?).map_err(|e| e.to_string())?;
                let jpeg = zonesuggest::picture(&cfg.tools.ffmpeg, &tmp);
                let _ = std::fs::remove_file(&tmp);
                let jpeg = jpeg?;
                emptygate::recheck_bytes(&cfg, &jpeg, zonesuggest::PICTURE_W)?;
                (c.day, jpeg)
            }
            (true, Gate::Refused(why)) => return Err(format!("в облако нельзя: {why}")),
            _ => (day, zonesuggest::picture(&cfg.tools.ffmpeg, &frame)?),
        };
        let provider: Box<dyn Provider> = if cloud { Box::new(Gemini::connect(&cfg)?) } else { Box::new(Ollama::connect(&cfg.ai.ollama)?) };
        let logged = crate::ailog::Logged { inner: provider.as_ref(), cfg: &cfg, kind: "zones" };
        let out = zonesuggest::suggest(&logged, &jpeg, &role);
        if cloud {
            log_cloud_request(&conn, provider.model(), id, day, &out);
        }
        let s = out?;
        if save {
            save_draft(&conn, id, provider.id(), &s);
        }
        Ok(json!({
            "ok": true, "day": day, "saved": save, "provider": provider.id(), "model": provider.model(), "model_seen": s.reply.model_seen, "ms": s.reply.ms, "cost_eur": s.reply.cost_eur,
            "role": s.role, "name": s.name, "walk_cells": s.walk, "noise_cells": s.noise, "cells": zonesuggest::CELLS,
            "zones": serde_json::from_str::<Value>(&profiles::zones_json(&s.zones)).unwrap_or(json!([])),
            "why_not_cloud": if cloud { Value::Null } else { json!(blocker) },
        }))
    })
    .await
    .map_err(internal)?
    .map_err(bad)?;
    Ok(Json(res))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mem() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE epochs (id INTEGER PRIMARY KEY, camera_id INTEGER NOT NULL, start_day INTEGER NOT NULL);
             CREATE TABLE epoch_days (camera_id INTEGER, day INTEGER, state INTEGER, bright REAL, sat REAL);
             CREATE TABLE epoch_drafts (epoch_id INTEGER PRIMARY KEY, role TEXT NOT NULL DEFAULT '', name TEXT NOT NULL DEFAULT '', zones TEXT NOT NULL DEFAULT '[]', source TEXT NOT NULL, note TEXT NOT NULL DEFAULT '', created INTEGER NOT NULL);
             INSERT INTO epochs VALUES(1,7,100),(2,7,200);",
        )
        .unwrap();
        conn
    }

    #[test]
    fn the_middle_ordinary_frame_of_the_epoch_is_chosen() {
        let conn = mem();
        // epoch 1 = days up to 199 (it reaches back to the start), epoch 2 = from 200
        for d in 90..=198 {
            conn.execute("INSERT INTO epoch_days VALUES(7,?1,1,80,20)", [d]).unwrap();
        }
        conn.execute("INSERT INTO epoch_days VALUES(7,150,1,5,1)", []).unwrap(); // a dark infrared day is not preferred
        for d in 200..=210 {
            conn.execute("INSERT INTO epoch_days VALUES(7,?1,1,80,20)", [d]).unwrap();
        }
        let day = pick_day(&conn, 1).unwrap();
        assert!((90..=198).contains(&day) && day != 150, "inside epoch 1, ordinary frame: {day}");
        assert!((140..=150).contains(&day), "about the middle: {day}");
        let d2 = pick_day(&conn, 2).unwrap();
        assert!((200..=210).contains(&d2));
        assert!(pick_day(&conn, 99).is_err(), "unknown epoch");
    }

    #[test]
    fn an_epoch_without_frames_says_so_and_an_answer_is_kept_as_a_draft_only() {
        let conn = mem();
        assert!(pick_day(&conn, 2).unwrap_err().contains("нет ни одного кадра"));
        let s = zonesuggest::Suggestion { role: Some("garden"), name: "двор".into(), zones: vec![], walk: 3, noise: 5, reply: crate::providers::Reply::default() };
        save_draft(&conn, 2, "ollama", &s);
        let (role, src): (String, String) = conn.query_row("SELECT role, source FROM epoch_drafts WHERE epoch_id=2", [], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        assert_eq!((role.as_str(), src.as_str()), ("garden", "ollama"));
    }
}
