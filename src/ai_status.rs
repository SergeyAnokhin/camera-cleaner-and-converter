//! "Is the AI ready?" in one light request for the green ticks in the UI: YOLO weights, the Ollama
//! model, the Gemini key. Nothing is sent anywhere: Ollama is asked on this PC, the Gemini key is
//! only looked up (the key itself is never returned; whether Google accepts it is the manual check).

use crate::web::{internal, ApiResult, Shared};
use crate::{detect, providers};
use axum::extract::State;
use axum::routing::get;
use axum::{Json, Router};
use serde_json::{json, Value};

pub fn routes() -> Router<Shared> {
    Router::new().route("/api/ai/status", get(status))
}

/// `state`: ok (green tick), warn (works, but read the text), bad (does not work), off (switched off by the user).
async fn status(State(app): State<Shared>) -> ApiResult {
    let cfg = app.cfg.read().unwrap().clone();
    let v = tokio::task::spawn_blocking(move || -> Value {
        // YOLO weights: present and not empty (loading the model is left to the stage itself).
        let path = detect::model_path(&cfg);
        let yolo = match std::fs::metadata(&path) {
            Ok(m) if m.is_file() && m.len() > 1_000_000 => json!({ "state": "ok", "text": format!("файл весов найден ({:.0} МБ)", m.len() as f64 / 1_048_576.0), "path": cfg.detect.model }),
            Ok(_) => json!({ "state": "bad", "text": "по этому пути лежит не файл весов (пустой или папка)", "path": cfg.detect.model }),
            Err(_) => json!({ "state": "bad", "text": "файла весов нет: команда: python tools/get_models.py (см. README)", "path": cfg.detect.model }),
        };

        let second = match detect::second_path(&cfg) {
            Some(_) => json!({ "state": "ok", "text": "работает рядом с YOLO: находит в 2–3 раза больше зверей", "path": cfg.detect.second }),
            None => json!({ "state": "warn", "text": "файла нет: зверей найдётся заметно меньше. Команда: python tools/get_models.py", "path": cfg.detect.second }),
        };

        let o = &cfg.ai.ollama;
        let ollama = if !o.enabled {
            json!({ "state": "off", "text": "выключена в Настройках", "model": o.model })
        } else {
            match providers::Ollama::status(o) {
                Ok(st) if st.has_model && st.model_vision => json!({ "state": "ok", "text": format!("Ollama {} работает, модель «{}» установлена и видит картинки", st.version, o.model), "model": o.model }),
                Ok(st) if st.has_model => json!({ "state": "bad", "text": format!("модель «{}» установлена, но не умеет смотреть на картинки", o.model), "model": o.model, "vision": st.vision }),
                Ok(st) => json!({
                    "state": "bad", "model": o.model, "vision": st.vision,
                    "text": format!("Ollama работает, но модели «{}» нет. Установить: ollama pull {}{}", o.model, o.model, if st.vision.is_empty() { String::new() } else { format!("; или выбрать из уже установленных со зрением: {}", st.vision.join(", ")) }),
                }),
                Err(e) => json!({ "state": "bad", "text": e, "model": o.model }),
            }
        };

        let g = &cfg.ai.gemini;
        let (key_ok, key_source) = providers::gemini_key_source(g);
        let mode = cfg.ai.cloud_mode();
        let (state, text) = match (mode, key_ok) {
            ("off", _) => ("off", "облако выключено в Настройках".to_string()),
            ("on", true) => ("ok", "ключ найден, облако включено: спорные клипы уходят в пределах бюджета".to_string()),
            ("on", false) => ("bad", "облако включено, но ключ не найден: клипы в облако не уйдут".to_string()),
            (_, true) => ("warn", "ключ найден; режим «сухой прогон»: сетки и прогноз есть, кадры не отправляются".to_string()),
            (_, false) => ("warn", "ключа пока нет; режим «сухой прогон» его и не требует. Для включения облака нужен ключ".to_string()),
        };
        let gemini = json!({ "state": state, "text": text, "key_ok": key_ok, "key_source": key_source, "mode": mode, "model": g.model, "budget_eur": cfg.ai.budget_eur });

        let o = &cfg.ai.openrouter;
        let (or_ok, or_src) = providers::openrouter_key_source(o);
        let openrouter = json!({ "state": if or_ok { "ok" } else { "off" }, "text": if or_ok { "ключ найден" } else { "ключа нет (не обязателен)" }, "key_ok": or_ok, "key_source": or_src, "model": o.model });
        json!({ "megadetector": second, "yolo": yolo, "ollama": ollama, "gemini": gemini, "openrouter": openrouter, "mode": mode, "executor": cfg.ai.executor })
    })
    .await
    .map_err(internal)?;
    Ok(Json(v))
}
