//! AI back-ends behind one interface: a picture (JPEG) and a question in, the model's text and
//! its token counts out. Ollama runs on this PC; Gemini and OpenRouter are clouds paid per token.
//!
//! Keys are read from an environment variable or a file outside git and are never written to
//! `camclean.toml`, returned to the web page or put into an error message.

use crate::ai;
use crate::config::{Config, Gemini as GCfg, Ollama as OCfg, OpenRouter as RCfg};
use serde_json::{json, Value};
use std::time::{Duration, Instant};

#[derive(Clone, Debug, Default)]
pub struct Reply {
    pub text: String,
    pub tokens_in: i64,
    pub tokens_out: i64,
    pub cost_eur: f64,
    pub ms: i64,
}

pub trait Provider: Send + Sync {
    /// `ollama` | `gemini` (stored with every answer).
    fn id(&self) -> &'static str;
    fn model(&self) -> &str;
    /// True when the picture leaves this PC: such a provider is only reached through
    /// `escalate::ask_checked`, which re-checks every clip's epoch first.
    fn is_cloud(&self) -> bool;
    fn ask(&self, jpeg: &[u8], prompt: &str) -> Result<Reply, String>;
    /// Several named pictures and one question; the answer follows `schema` (standard JSON Schema).
    /// Used by the packs (`packs.rs`), which let only checked pictures through.
    fn ask_pack(&self, _images: &[(String, Vec<u8>)], _prompt: &str, _schema: &Value) -> Result<Reply, String> {
        Err("этот исполнитель не умеет отвечать на пакеты".into())
    }
}

pub fn agent(timeout: Duration) -> ureq::Agent {
    ureq::Agent::config_builder()
        .timeout_global(Some(timeout))
        .http_status_as_error(false)
        // The Windows certificate store (Schannel), not the bundled Mozilla list: an antivirus or a
        // proxy that re-signs HTTPS puts its own root there, and the bundled list never knows it
        // ("unable to find any user-specified roots in the final cert chain").
        .tls_config(ureq::tls::TlsConfig::builder().provider(ureq::tls::TlsProvider::NativeTls).root_certs(ureq::tls::RootCerts::PlatformVerifier).build())
        .build()
        .into()
}

pub fn b64(data: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut s = String::with_capacity(data.len().div_ceil(3) * 4);
    for ch in data.chunks(3) {
        let n = (ch[0] as u32) << 16 | (*ch.get(1).unwrap_or(&0) as u32) << 8 | *ch.get(2).unwrap_or(&0) as u32;
        s.push(T[(n >> 18) as usize & 63] as char);
        s.push(T[(n >> 12) as usize & 63] as char);
        s.push(if ch.len() > 1 { T[(n >> 6) as usize & 63] as char } else { '=' });
        s.push(if ch.len() > 2 { T[n as usize & 63] as char } else { '=' });
    }
    s
}

fn short(s: &str) -> String {
    s.chars().filter(|c| !c.is_control()).take(240).collect()
}

/// POST JSON, read JSON. Non-2xx answers become an error with the server's own message.
fn post_json(agent: &ureq::Agent, url: &str, headers: &[(&str, &str)], body: &Value) -> Result<Value, String> {
    let mut req = agent.post(url).header("Content-Type", "application/json");
    for (k, v) in headers {
        req = req.header(*k, *v);
    }
    let mut resp = req.send(body.to_string().as_bytes()).map_err(|e| format!("нет связи: {e}"))?;
    let status = resp.status().as_u16();
    let text = resp.body_mut().with_config().limit(32 * 1024 * 1024).read_to_string().map_err(|e| format!("ответ не прочитан: {e}"))?;
    let v: Value = serde_json::from_str(&text).unwrap_or_else(|_| json!({ "raw": short(&text) }));
    if !(200..300).contains(&status) {
        let msg = v.pointer("/error/message").or_else(|| v.get("error")).and_then(Value::as_str).map(short).unwrap_or_else(|| short(&text));
        return Err(format!("HTTP {status}: {msg}"));
    }
    Ok(v)
}

fn get_json(agent: &ureq::Agent, url: &str, headers: &[(&str, &str)]) -> Result<Value, String> {
    let mut req = agent.get(url);
    for (k, v) in headers {
        req = req.header(*k, *v);
    }
    let mut resp = req.call().map_err(|e| format!("нет связи: {e}"))?;
    let status = resp.status().as_u16();
    let text = resp.body_mut().with_config().limit(64 * 1024 * 1024).read_to_string().map_err(|e| format!("ответ не прочитан: {e}"))?;
    let v: Value = serde_json::from_str(&text).unwrap_or_else(|_| json!({ "raw": short(&text) }));
    if !(200..300).contains(&status) {
        let msg = v.pointer("/error/message").or_else(|| v.get("error")).and_then(Value::as_str).map(short).unwrap_or_else(|| short(&text));
        return Err(format!("HTTP {status}: {msg}"));
    }
    Ok(v)
}

/// GET a text body (a JSON Lines file of batch answers).
fn get_text(agent: &ureq::Agent, url: &str, headers: &[(&str, &str)]) -> Result<String, String> {
    let mut req = agent.get(url);
    for (k, v) in headers {
        req = req.header(*k, *v);
    }
    let mut resp = req.call().map_err(|e| format!("нет связи: {e}"))?;
    let status = resp.status().as_u16();
    let text = resp.body_mut().with_config().limit(256 * 1024 * 1024).read_to_string().map_err(|e| format!("ответ не прочитан: {e}"))?;
    if !(200..300).contains(&status) {
        return Err(format!("HTTP {status}: {}", short(&text)));
    }
    Ok(text)
}

// ---------------------------------------------------------------- Ollama

pub struct Ollama {
    pub cfg: OCfg,
    /// The model can think: thinking is switched off (slow and not needed here).
    pub thinks: bool,
}

#[derive(Debug, Default, Clone)]
pub struct OllamaStatus {
    pub version: String,
    pub models: Vec<String>,
    /// Installed models that can see pictures.
    pub vision: Vec<String>,
    pub has_model: bool,
    pub model_vision: bool,
    pub thinks: bool,
}

impl Ollama {
    fn base(&self) -> String {
        self.cfg.url.trim_end_matches('/').to_string()
    }

    /// Is the server up, is the model there and can it see pictures?
    pub fn status(cfg: &OCfg) -> Result<OllamaStatus, String> {
        let a = agent(Duration::from_secs(10));
        let base = cfg.url.trim_end_matches('/');
        let v = get_json(&a, &format!("{base}/api/version"), &[]).map_err(|e| format!("Ollama не отвечает на {base} ({e}). Запустите Ollama"))?;
        let mut st = OllamaStatus { version: v.get("version").and_then(Value::as_str).unwrap_or("").into(), ..Default::default() };
        let tags = get_json(&a, &format!("{base}/api/tags"), &[])?;
        st.models = tags.get("models").and_then(Value::as_array).map(|l| l.iter().filter_map(|m| m.get("name").and_then(Value::as_str).map(String::from)).collect()).unwrap_or_default();
        for m in &st.models {
            let caps = post_json(&a, &format!("{base}/api/show"), &[], &json!({ "model": m })).ok().and_then(|s| s.get("capabilities").cloned()).unwrap_or(Value::Null);
            let has = |c: &str| caps.as_array().is_some_and(|l| l.iter().any(|x| x == c));
            if has("vision") {
                st.vision.push(m.clone());
            }
            let same = m == &cfg.model || m.strip_suffix(":latest") == Some(cfg.model.as_str());
            if same {
                st.has_model = true;
                st.model_vision = has("vision");
                st.thinks = has("thinking");
            }
        }
        Ok(st)
    }

    /// Ready to answer, or what to do about it.
    pub fn connect(cfg: &OCfg) -> Result<Ollama, String> {
        let st = Ollama::status(cfg)?;
        if !st.has_model {
            return Err(format!(
                "Модель «{}» не установлена в Ollama. Выполните в терминале: ollama pull {}{}",
                cfg.model,
                cfg.model,
                if st.vision.is_empty() { String::new() } else { format!(" (или выберите в Настройках уже установленную модель со зрением: {})", st.vision.join(", ")) }
            ));
        }
        if !st.model_vision {
            return Err(format!("Модель «{}» не умеет смотреть на картинки. Нужна модель со зрением, например qwen2.5vl:3b", cfg.model));
        }
        Ok(Ollama { cfg: cfg.clone(), thinks: st.thinks })
    }
}

impl Provider for Ollama {
    fn id(&self) -> &'static str {
        "ollama"
    }
    fn model(&self) -> &str {
        &self.cfg.model
    }
    fn is_cloud(&self) -> bool {
        false
    }
    fn ask(&self, jpeg: &[u8], prompt: &str) -> Result<Reply, String> {
        let t0 = Instant::now();
        let mut options = json!({ "temperature": 0, "num_ctx": 4096 });
        if self.cfg.threads > 0 {
            options["num_thread"] = json!(self.cfg.threads);
        }
        let mut body = json!({
            "model": self.cfg.model, "stream": false, "keep_alive": "15m", "format": ai::schema(), "options": options,
            "messages": [{ "role": "user", "content": prompt, "images": [b64(jpeg)] }],
        });
        if self.thinks {
            body["think"] = json!(false);
        }
        let v = post_json(&agent(Duration::from_secs(self.cfg.timeout_secs.max(30))), &format!("{}/api/chat", self.base()), &[], &body)?;
        Ok(Reply {
            text: v.pointer("/message/content").and_then(Value::as_str).unwrap_or("").to_string(),
            tokens_in: v.get("prompt_eval_count").and_then(Value::as_i64).unwrap_or(0),
            tokens_out: v.get("eval_count").and_then(Value::as_i64).unwrap_or(0),
            cost_eur: 0.0,
            ms: t0.elapsed().as_millis() as i64,
        })
    }
}

// ---------------------------------------------------------------- Gemini

pub struct Gemini {
    pub cfg: GCfg,
    key: String,
    /// For costs: prices and rate come from the settings.
    full: Config,
}

/// The value of the first of these variables that is set: (name, value).
fn env_key(names: [&str; 2]) -> Option<(String, String)> {
    names.iter().filter(|n| !n.is_empty()).find_map(|n| std::env::var(n).ok().map(|v| v.trim().to_string()).filter(|v| !v.is_empty()).map(|v| (n.to_string(), v)))
}

fn file_key(file: &str) -> Option<String> {
    if file.is_empty() {
        return None;
    }
    std::fs::read_to_string(file).ok().map(|v| v.lines().next().unwrap_or("").trim().to_string()).filter(|v| !v.is_empty())
}

/// Where a key would come from, and whether it is there. Never the key itself.
fn key_source(env: &str, general: &str, file: &str) -> (bool, String) {
    // An empty variable name means "only the file" (tests, a key on another disk).
    if let Some((n, _)) = env_key([env, if env.is_empty() { "" } else { general }]) {
        return (true, format!("переменная окружения {n}"));
    }
    if !file.is_empty() {
        return (file_key(file).is_some(), format!("файл {file}"));
    }
    (false, format!("переменная окружения {} не задана", if env.is_empty() { general } else { env }))
}

fn key_value(env: &str, general: &str, file: &str) -> Option<String> {
    env_key([env, if env.is_empty() { "" } else { general }]).map(|k| k.1).or_else(|| file_key(file))
}

pub fn gemini_key_source(g: &GCfg) -> (bool, String) {
    key_source(&g.key_env, "GEMINI_API_KEY", &g.key_file)
}

pub fn openrouter_key_source(g: &RCfg) -> (bool, String) {
    key_source(&g.key_env, "OPENROUTER_API_KEY", &g.key_file)
}

impl Gemini {
    pub fn connect(cfg: &Config) -> Result<Gemini, String> {
        let key = key_value(&cfg.ai.gemini.key_env, "GEMINI_API_KEY", &cfg.ai.gemini.key_file).ok_or_else(|| {
            format!("Нет ключа Gemini: задайте переменную окружения {} или файл ключа (вне git) в Настройках", cfg.ai.gemini.key_env)
        })?;
        Ok(Gemini { cfg: cfg.ai.gemini.clone(), key, full: cfg.clone() })
    }

    #[cfg(test)]
    pub fn with_key(cfg: &Config, key: &str) -> Gemini {
        Gemini { cfg: cfg.ai.gemini.clone(), key: key.into(), full: cfg.clone() }
    }

    fn base(&self) -> String {
        self.cfg.url.trim_end_matches('/').to_string()
    }

    /// Checks the key and the model without sending any picture (free).
    pub fn check(&self) -> Result<String, String> {
        let v = get_json(&agent(Duration::from_secs(20)), &format!("{}/v1beta/models/{}", self.base(), self.cfg.model), &[("x-goog-api-key", &self.key)]).map_err(|e| e.replace(&self.key, "***"))?;
        Ok(v.get("displayName").and_then(Value::as_str).unwrap_or(&self.cfg.model).to_string())
    }
}

/// The generateContent request for one grid picture (the same body for the synchronous call and
/// for a request inside a batch).
fn generate_body(jpeg: &[u8], prompt: &str) -> Value {
    json!({
        "contents": [{ "role": "user", "parts": [{ "text": prompt }, { "inline_data": { "mime_type": "image/jpeg", "data": b64(jpeg) } }] }],
        "generationConfig": { "temperature": 0, "responseMimeType": "application/json", "responseSchema": ai::schema_gemini(), "maxOutputTokens": 4096 },
    })
}

impl Gemini {
    /// A GenerateContentResponse as a `Reply`. `factor` is the share of the normal price paid
    /// (1 for a synchronous call, the batch discount for a batch answer).
    fn read_reply(&self, v: &Value, ms: i64, factor: f64) -> Reply {
        let u = v.get("usageMetadata").cloned().unwrap_or(Value::Null);
        let tin = u.get("promptTokenCount").and_then(Value::as_i64).unwrap_or(0);
        let tout = u.get("candidatesTokenCount").and_then(Value::as_i64).unwrap_or(0) + u.get("thoughtsTokenCount").and_then(Value::as_i64).unwrap_or(0);
        let cost = ai::cost_eur(&self.full, tin, tout) * factor;
        let cand = v.pointer("/candidates/0").cloned().unwrap_or(Value::Null);
        let text: String = cand
            .pointer("/content/parts")
            .and_then(Value::as_array)
            .map(|parts| parts.iter().filter(|p| p.get("thought") != Some(&Value::Bool(true))).filter_map(|p| p.get("text").and_then(Value::as_str)).collect::<Vec<_>>().join(""))
            .unwrap_or_default();
        // An empty answer (blocked, cut off) is still billed: it comes back as text the reader
        // turns into "unclear" for every cell, with its cost.
        let text = if text.is_empty() {
            let why = cand.get("finishReason").and_then(Value::as_str).or_else(|| v.pointer("/promptFeedback/blockReason").and_then(Value::as_str)).unwrap_or("пустой ответ");
            format!("(нет ответа: {})", short(why))
        } else {
            text
        };
        Reply { text, tokens_in: tin, tokens_out: tout, cost_eur: cost, ms }
    }

    fn scrub(&self, e: String) -> String {
        if self.key.is_empty() {
            e
        } else {
            e.replace(&self.key, "***")
        }
    }
}

impl Provider for Gemini {
    fn id(&self) -> &'static str {
        "gemini"
    }
    fn model(&self) -> &str {
        &self.cfg.model
    }
    fn is_cloud(&self) -> bool {
        true
    }
    fn ask(&self, jpeg: &[u8], prompt: &str) -> Result<Reply, String> {
        let t0 = Instant::now();
        let url = format!("{}/v1beta/models/{}:generateContent", self.base(), self.cfg.model);
        let v = post_json(&agent(Duration::from_secs(self.cfg.timeout_secs.max(20))), &url, &[("x-goog-api-key", &self.key)], &generate_body(jpeg, prompt)).map_err(|e| self.scrub(e))?;
        Ok(self.read_reply(&v, t0.elapsed().as_millis() as i64, 1.0))
    }
    fn ask_pack(&self, images: &[(String, Vec<u8>)], prompt: &str, schema: &Value) -> Result<Reply, String> {
        let t0 = Instant::now();
        let mut parts = vec![json!({ "text": prompt })];
        for (name, jpeg) in images {
            parts.push(json!({ "text": format!("Picture \"{name}\":") }));
            parts.push(json!({ "inline_data": { "mime_type": "image/jpeg", "data": b64(jpeg) } }));
        }
        let body = json!({
            "contents": [{ "role": "user", "parts": parts }],
            "generationConfig": { "temperature": 0, "responseMimeType": "application/json", "responseSchema": to_openapi(schema), "maxOutputTokens": 16384 },
        });
        let url = format!("{}/v1beta/models/{}:generateContent", self.base(), self.cfg.model);
        let v = post_json(&agent(Duration::from_secs(self.cfg.timeout_secs.max(240))), &url, &[("x-goog-api-key", &self.key)], &body).map_err(|e| self.scrub(e))?;
        Ok(self.read_reply(&v, t0.elapsed().as_millis() as i64, 1.0))
    }
}

/// Standard JSON Schema -> the OpenAPI subset of Gemini's `responseSchema`: type names in capitals,
/// keywords it does not know dropped.
pub fn to_openapi(s: &Value) -> Value {
    match s {
        Value::Object(o) => {
            let mut out = serde_json::Map::new();
            for (k, v) in o {
                match k.as_str() {
                    "additionalProperties" | "$schema" => {}
                    "type" => {
                        out.insert(k.clone(), v.as_str().map(|t| json!(t.to_uppercase())).unwrap_or(v.clone()));
                    }
                    "properties" => {
                        let props = v.as_object().map(|p| p.iter().map(|(n, x)| (n.clone(), to_openapi(x))).collect::<serde_json::Map<_, _>>()).unwrap_or_default();
                        out.insert(k.clone(), Value::Object(props));
                    }
                    "items" => {
                        out.insert(k.clone(), to_openapi(v));
                    }
                    _ => {
                        out.insert(k.clone(), v.clone());
                    }
                }
            }
            Value::Object(out)
        }
        _ => s.clone(),
    }
}

// ---------------------------------------------------------------- OpenRouter

pub struct OpenRouter {
    pub cfg: RCfg,
    key: String,
    eur_per_usd: f64,
}

impl OpenRouter {
    pub fn connect(cfg: &Config) -> Result<OpenRouter, String> {
        let o = &cfg.ai.openrouter;
        let key = key_value(&o.key_env, "OPENROUTER_API_KEY", &o.key_file).ok_or_else(|| format!("Нет ключа OpenRouter: задайте переменную окружения {}", o.key_env))?;
        Ok(OpenRouter { cfg: o.clone(), key, eur_per_usd: cfg.ai.gemini.eur_per_usd })
    }

    fn base(&self) -> String {
        self.cfg.url.trim_end_matches('/').to_string()
    }

    fn scrub(&self, e: String) -> String {
        if self.key.is_empty() {
            e
        } else {
            e.replace(&self.key, "***")
        }
    }

    /// Checks the key and that the model exists and sees pictures. Free, sends no picture.
    pub fn check(&self) -> Result<String, String> {
        let auth = format!("Bearer {}", self.key);
        let a = agent(Duration::from_secs(30));
        get_json(&a, &format!("{}/key", self.base()), &[("Authorization", &auth)]).map_err(|e| self.scrub(e))?;
        let v = get_json(&a, &format!("{}/models", self.base()), &[("Authorization", &auth)]).map_err(|e| self.scrub(e))?;
        let list = v.get("data").and_then(Value::as_array).cloned().unwrap_or_default();
        let Some(m) = list.iter().find(|m| m["id"] == self.cfg.model.as_str()) else { return Err(format!("ключ принят, но модели «{}» на OpenRouter нет", self.cfg.model)) };
        let sees = m.pointer("/architecture/input_modalities").and_then(Value::as_array).is_some_and(|l| l.iter().any(|x| x == "image"));
        if !sees {
            return Err(format!("модель «{}» не принимает картинки", self.cfg.model));
        }
        Ok(format!("ключ принят, модель «{}» видит картинки", self.cfg.model))
    }

    fn chat(&self, images: &[(String, Vec<u8>)], prompt: &str, schema: &Value) -> Result<Reply, String> {
        let t0 = Instant::now();
        let mut content = vec![json!({ "type": "text", "text": prompt })];
        for (name, jpeg) in images {
            if !name.is_empty() {
                content.push(json!({ "type": "text", "text": format!("Picture \"{name}\":") }));
            }
            content.push(json!({ "type": "image_url", "image_url": { "url": format!("data:image/jpeg;base64,{}", b64(jpeg)) } }));
        }
        let mut body = json!({
            "model": self.cfg.model, "temperature": 0, "max_tokens": 16384, "usage": { "include": true },
            "messages": [{ "role": "user", "content": content }],
            // Reasoning made cheap models four times dearer and slower without finding more (docs/methods.md).
            "reasoning": { "enabled": false },
            "response_format": { "type": "json_schema", "json_schema": { "name": "answer", "strict": true, "schema": schema } },
        });
        let auth = format!("Bearer {}", self.key);
        let a = agent(Duration::from_secs(self.cfg.timeout_secs.max(60)));
        let url = format!("{}/chat/completions", self.base());
        let hdr = [("Authorization", auth.as_str())];
        // Not every model behind OpenRouter lets its reasoning be switched off or takes a schema: what it
        // may dislike is left out one by one (a refused request costs nothing; the prompt itself
        // describes the answer).
        let refused = |r: &Result<Value, String>| r.as_ref().is_err_and(|e| ["HTTP 400", "HTTP 404", "HTTP 422"].iter().any(|c| e.starts_with(c)));
        let mut r = post_json(&a, &url, &hdr, &body);
        for extra in ["reasoning", "response_format"] {
            if !refused(&r) {
                break;
            }
            body.as_object_mut().map(|o| o.remove(extra));
            r = post_json(&a, &url, &hdr, &body);
        }
        let v = r.map_err(|e| self.scrub(e))?;
        if let Some(e) = v.pointer("/error/message").and_then(Value::as_str) {
            return Err(self.scrub(format!("OpenRouter: {}", short(e))));
        }
        let (tin, tout) = (v.pointer("/usage/prompt_tokens").and_then(Value::as_i64).unwrap_or(0), v.pointer("/usage/completion_tokens").and_then(Value::as_i64).unwrap_or(0));
        let usd = v.pointer("/usage/cost").and_then(Value::as_f64).unwrap_or((tin as f64 * self.cfg.usd_in_per_m + tout as f64 * self.cfg.usd_out_per_m) / 1e6);
        let text = v.pointer("/choices/0/message/content").and_then(Value::as_str).unwrap_or("").to_string();
        Ok(Reply { text, tokens_in: tin, tokens_out: tout, cost_eur: usd * self.eur_per_usd, ms: t0.elapsed().as_millis() as i64 })
    }
}

impl Provider for OpenRouter {
    fn id(&self) -> &'static str {
        "openrouter"
    }
    fn model(&self) -> &str {
        &self.cfg.model
    }
    fn is_cloud(&self) -> bool {
        true
    }
    fn ask(&self, jpeg: &[u8], prompt: &str) -> Result<Reply, String> {
        self.chat(&[(String::new(), jpeg.to_vec())], prompt, &ai::schema())
    }
    fn ask_pack(&self, images: &[(String, Vec<u8>)], prompt: &str, schema: &Value) -> Result<Reply, String> {
        self.chat(images, prompt, schema)
    }
}

// ---------------------------------------------------------------- Gemini Batch API
//
// Google's Batch API (https://ai.google.dev/gemini-api/docs/batch-api, read 2026-12-20): the same
// generateContent requests, queued and answered asynchronously within 24 h (usually much sooner)
// at 50 % of the normal price.
//   POST /v1beta/models/{model}:batchGenerateContent
//        {"batch": {"display_name", "input_config": {"requests": {"requests": [{"request": {...}, "metadata": {"key"}}]}}}}
//        inline requests: the whole call must stay under 20 MB (a JSONL file via the File API goes up to 2 GB)
//   GET  /v1beta/batches/{id}      -> an operation: metadata.state = BATCH_STATE_PENDING | RUNNING | SUCCEEDED | FAILED | CANCELLED | EXPIRED,
//                                     response.inlinedResponses.inlinedResponses[] = {metadata.key, response | error} when done
//                                     (or response.responsesFile = "files/..." with one JSON line per request)
//   GET  /v1beta/batches            -> {"operations": [...]}, to find a job again by its display name
// A job that is neither finished nor failed within 48 h expires. Creating a job is not idempotent:
// sending the same call twice makes (and bills) two jobs, so a submit is written down first and
// never repeated blindly.

/// A grid picture to be asked inside a batch.
pub struct BatchReq {
    /// Echoed back by Google in the answer, how the answer finds its request.
    pub key: String,
    pub jpeg: Vec<u8>,
    pub prompt: String,
}

#[derive(Debug, Clone, PartialEq)]
pub enum BatchPhase {
    Pending,
    Running,
    Succeeded,
    /// Failed, cancelled or expired: there is nothing to collect; the text says which.
    Failed(String),
}

#[derive(Debug)]
pub struct BatchAnswer {
    pub key: Option<String>,
    pub result: Result<Reply, String>,
}

#[derive(Debug)]
pub struct BatchStatus {
    pub phase: BatchPhase,
    /// The server's own state word.
    pub raw: String,
    /// Filled when `phase` is `Succeeded`, in the server's order.
    pub answers: Vec<BatchAnswer>,
}

/// `batches/abc` or `files/abc`: nothing else is ever put into a URL.
fn resource_name(prefix: &str, n: &str) -> bool {
    n.strip_prefix(prefix).is_some_and(|r| !r.is_empty() && r.len() <= 128 && r.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_'))
}

fn first_array<'a>(v: &'a Value, pointers: &[&str]) -> Option<&'a Vec<Value>> {
    pointers.iter().find_map(|p| v.pointer(p).and_then(Value::as_array))
}

impl Gemini {
    /// Queues the requests as one batch job; returns its name (`batches/...`). Pictures travel
    /// inline in the call: the caller keeps the total under `escalate::BATCH_MAX_BYTES`.
    pub fn batch_submit(&self, display_name: &str, reqs: &[BatchReq]) -> Result<String, String> {
        let list: Vec<Value> = reqs.iter().map(|r| json!({ "request": generate_body(&r.jpeg, &r.prompt), "metadata": { "key": r.key } })).collect();
        let body = json!({ "batch": { "display_name": display_name, "input_config": { "requests": { "requests": list } } } });
        let url = format!("{}/v1beta/models/{}:batchGenerateContent", self.base(), self.cfg.model);
        let v = post_json(&agent(Duration::from_secs(self.cfg.timeout_secs.max(180))), &url, &[("x-goog-api-key", &self.key)], &body).map_err(|e| self.scrub(e))?;
        let name = v.get("name").and_then(Value::as_str).unwrap_or("");
        if !resource_name("batches/", name) {
            return Err("Google принял пакет, но не вернул его имя".into());
        }
        Ok(name.to_string())
    }

    /// The job's state, and its answers once it has succeeded. `factor`: share of the normal price.
    pub fn batch_status(&self, name: &str, factor: f64) -> Result<BatchStatus, String> {
        if !resource_name("batches/", name) {
            return Err("недопустимое имя пакета".into());
        }
        let a = agent(Duration::from_secs(self.cfg.timeout_secs.max(60)));
        let hdr = [("x-goog-api-key", self.key.as_str())];
        let v = get_json(&a, &format!("{}/v1beta/{name}", self.base()), &hdr).map_err(|e| self.scrub(e))?;
        let raw = v.pointer("/metadata/state").or_else(|| v.get("state")).and_then(Value::as_str).unwrap_or("").to_string();
        let done = v.get("done").and_then(Value::as_bool).unwrap_or(false);
        let up = raw.to_uppercase();
        let fail_msg = || v.pointer("/error/message").and_then(Value::as_str).map(short).unwrap_or_default();
        let phase = if up.contains("SUCCEEDED") {
            BatchPhase::Succeeded
        } else if up.contains("FAILED") || up.contains("CANCELLED") || up.contains("EXPIRED") {
            let why = fail_msg();
            BatchPhase::Failed(if why.is_empty() { raw.clone() } else { format!("{raw}: {why}") })
        } else if up.contains("RUNNING") {
            BatchPhase::Running
        } else if raw.is_empty() && done {
            if v.get("error").is_some() { BatchPhase::Failed(fail_msg()) } else { BatchPhase::Succeeded }
        } else {
            BatchPhase::Pending
        };
        let mut st = BatchStatus { phase, raw, answers: Vec::new() };
        if st.phase != BatchPhase::Succeeded {
            return Ok(st);
        }
        let inline = first_array(
            &v,
            &["/response/inlinedResponses/inlinedResponses", "/response/output/inlinedResponses/inlinedResponses", "/response/inlinedResponses", "/dest/inlinedResponses/inlinedResponses", "/dest/inlinedResponses", "/metadata/output/inlinedResponses/inlinedResponses"],
        );
        if let Some(list) = inline {
            for item in list {
                st.answers.push(self.read_answer(item, factor));
            }
            return Ok(st);
        }
        let file = ["/response/responsesFile", "/response/output/responsesFile", "/dest/fileName", "/metadata/output/responsesFile"].iter().find_map(|p| v.pointer(p).and_then(Value::as_str)).unwrap_or("");
        if !resource_name("files/", file) {
            return Err("пакет выполнен, но в нём нет ни ответов, ни файла с ними".into());
        }
        let text = get_text(&a, &format!("{}/download/v1beta/{file}:download?alt=media", self.base()), &hdr).map_err(|e| self.scrub(e))?;
        for line in text.lines().map(str::trim).filter(|l| !l.is_empty()) {
            match serde_json::from_str::<Value>(line) {
                Ok(item) => st.answers.push(self.read_answer(&item, factor)),
                Err(_) => st.answers.push(BatchAnswer { key: None, result: Err("строка ответа не прочитана".into()) }),
            }
        }
        Ok(st)
    }

    /// One answer of a batch (inline element or JSONL line).
    fn read_answer(&self, item: &Value, factor: f64) -> BatchAnswer {
        let key = item.pointer("/metadata/key").or_else(|| item.get("key")).and_then(Value::as_str).map(String::from);
        let result = if let Some(r) = item.get("response").filter(|r| r.is_object()) {
            Ok(self.read_reply(r, 0, factor))
        } else {
            let msg = item.pointer("/error/message").and_then(Value::as_str).map(short).unwrap_or_else(|| "ответа на этот запрос нет".into());
            Err(msg)
        };
        BatchAnswer { key, result }
    }

    /// Finds a job again by its display name (when the answer to the submit never arrived).
    pub fn batch_find(&self, display_name: &str) -> Result<Option<String>, String> {
        let a = agent(Duration::from_secs(self.cfg.timeout_secs.max(60)));
        let hdr = [("x-goog-api-key", self.key.as_str())];
        let mut token = String::new();
        for _ in 0..10 {
            let mut url = format!("{}/v1beta/batches?pageSize=100", self.base());
            if !token.is_empty() {
                url.push_str(&format!("&pageToken={}", token.chars().filter(|c| c.is_ascii_alphanumeric() || "-_=.".contains(*c)).collect::<String>()));
            }
            let v = get_json(&a, &url, &hdr).map_err(|e| self.scrub(e))?;
            if let Some(list) = first_array(&v, &["/operations", "/batches"]) {
                for op in list {
                    let dn = op.pointer("/metadata/displayName").or_else(|| op.pointer("/metadata/display_name")).or_else(|| op.get("displayName")).and_then(Value::as_str);
                    if dn == Some(display_name) {
                        if let Some(n) = op.get("name").and_then(Value::as_str).filter(|n| resource_name("batches/", n)) {
                            return Ok(Some(n.to_string()));
                        }
                    }
                }
            }
            token = v.get("nextPageToken").and_then(Value::as_str).unwrap_or("").to_string();
            if token.is_empty() {
                break;
            }
        }
        Ok(None)
    }
}

/// A tiny HTTP server for tests: answers every request with `body` and counts the requests.
#[cfg(test)]
pub mod mock {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    pub struct Mock {
        pub url: String,
        pub hits: Arc<AtomicUsize>,
        pub last: Arc<Mutex<String>>,
        /// Every request received, head and body.
        pub log: Arc<Mutex<Vec<String>>>,
    }

    pub fn serve(status: u16, body: &str) -> Mock {
        let body = body.to_string();
        serve_with(move |_| (status, body.clone()))
    }

    /// Answers by the request text (its first line is `METHOD /path HTTP/1.1`).
    pub fn serve_with(handler: impl Fn(&str) -> (u16, String) + Send + 'static) -> Mock {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", l.local_addr().unwrap());
        let hits = Arc::new(AtomicUsize::new(0));
        let last = Arc::new(Mutex::new(String::new()));
        let log = Arc::new(Mutex::new(Vec::new()));
        let (h, la, lg) = (hits.clone(), last.clone(), log.clone());
        std::thread::spawn(move || {
            for s in l.incoming() {
                let Ok(mut s) = s else { continue };
                h.fetch_add(1, Ordering::SeqCst);
                let mut buf = Vec::new();
                let mut chunk = [0u8; 65536];
                // headers, then as much body as Content-Length says
                loop {
                    let n = s.read(&mut chunk).unwrap_or(0);
                    if n == 0 {
                        break;
                    }
                    buf.extend_from_slice(&chunk[..n]);
                    let text = String::from_utf8_lossy(&buf).to_string();
                    if let Some(hdr_end) = text.find("\r\n\r\n") {
                        let len = text[..hdr_end].lines().find_map(|l| l.to_lowercase().strip_prefix("content-length:").map(|v| v.trim().parse::<usize>().unwrap_or(0))).unwrap_or(0);
                        if buf.len() >= hdr_end + 4 + len {
                            break;
                        }
                    }
                }
                let req = String::from_utf8_lossy(&buf).to_string();
                *la.lock().unwrap() = req.clone();
                lg.lock().unwrap().push(req.clone());
                let (status, body) = handler(&req);
                let resp = format!("HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
                let _ = s.write_all(resp.as_bytes());
            }
        });
        Mock { url, hits, last, log }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gemini_answer_and_tokens_are_read_and_priced() {
        let answer = r#"{"candidates":[{"content":{"parts":[{"text":"{\"cells\":[{\"n\":1,\"class\":\"predator\",\"species\":\"fox\",\"confidence\":0.9}]}"}]},"finishReason":"STOP"}],"usageMetadata":{"promptTokenCount":1000,"candidatesTokenCount":100,"thoughtsTokenCount":50}}"#;
        let m = mock::serve(200, answer);
        let mut cfg = Config::default();
        cfg.ai.gemini.url = m.url.clone();
        let g = Gemini { cfg: cfg.ai.gemini.clone(), key: "secret-key".into(), full: cfg.clone() };
        let r = g.ask(b"\xff\xd8jpeg", "q").unwrap();
        assert_eq!((r.tokens_in, r.tokens_out), (1000, 150));
        let want = (1000.0 * 0.25 + 150.0 * 1.50) / 1e6 * 0.95;
        assert!((r.cost_eur - want).abs() < 1e-12);
        assert_eq!(ai::parse_answer(&r.text, 1)[0].cls, "predator");
        let sent = m.last.lock().unwrap().clone();
        assert!(sent.contains("x-goog-api-key: secret-key") && sent.contains("inline_data"), "the key goes in a header, the picture inline");
    }

    #[test]
    fn a_pack_question_carries_named_pictures_and_a_schema_each_server_understands() {
        let schema = json!({ "type": "object", "additionalProperties": false, "properties": { "type": { "type": "string" }, "list": { "type": "array", "items": { "type": "number" } } }, "required": ["type"] });
        assert_eq!(to_openapi(&schema), json!({ "type": "OBJECT", "properties": { "type": { "type": "STRING" }, "list": { "type": "ARRAY", "items": { "type": "NUMBER" } } }, "required": ["type"] }), "a property called `type` is not a type");
        let pics = vec![("e01".to_string(), b"\xff\xd8one".to_vec()), ("e02".to_string(), b"\xff\xd8two".to_vec())];
        let m = mock::serve(200, r#"{"candidates":[{"content":{"parts":[{"text":"{}"}]}}],"usageMetadata":{"promptTokenCount":10,"candidatesTokenCount":5}}"#);
        let mut cfg = Config::default();
        cfg.ai.gemini.url = m.url.clone();
        Gemini { cfg: cfg.ai.gemini.clone(), key: "k".into(), full: cfg.clone() }.ask_pack(&pics, "q", &schema).unwrap();
        let sent = m.last.lock().unwrap().clone();
        assert!(sent.contains("e02") && sent.matches("inline_data").count() == 2 && sent.contains("OBJECT"), "{sent}");
    }

    #[test]
    fn openrouter_leaves_out_what_a_model_refuses_and_takes_the_servers_own_price() {
        let m = mock::serve_with(|req| {
            if req.contains("response_format") {
                (400, r#"{"error":{"message":"response_format is not supported"}}"#.into())
            } else {
                (200, r#"{"choices":[{"message":{"content":"{\"cells\":[]}"}}],"usage":{"prompt_tokens":1000,"completion_tokens":50,"cost":0.002}}"#.into())
            }
        });
        let o = OpenRouter { cfg: RCfg { url: m.url.clone(), ..RCfg::default() }, key: "secret-key".into(), eur_per_usd: 0.9 };
        let r = o.ask_pack(&[("a".into(), b"x".to_vec())], "q", &json!({ "type": "object" })).unwrap();
        assert_eq!((r.tokens_in, r.tokens_out), (1000, 50));
        assert!((r.cost_eur - 0.0018).abs() < 1e-12);
        assert_eq!(m.hits.load(std::sync::atomic::Ordering::SeqCst), 3, "first without the switch for reasoning, then without the schema");
        assert!(m.last.lock().unwrap().contains("Bearer secret-key"));
        // A model that must reason keeps the schema.
        let m = mock::serve_with(|req| if req.contains("\"reasoning\"") { (400, r#"{"error":{"message":"Reasoning is mandatory"}}"#.into()) } else { (200, r#"{"choices":[{"message":{"content":"{}"}}]}"#.into()) });
        OpenRouter { cfg: RCfg { url: m.url.clone(), ..RCfg::default() }, key: "k".into(), eur_per_usd: 0.9 }.ask_pack(&[], "q", &json!({ "type": "object" })).unwrap();
        assert!(m.last.lock().unwrap().contains("response_format"));
        let bad = mock::serve(401, r#"{"error":{"message":"secret-key is wrong"}}"#);
        let e = OpenRouter { cfg: RCfg { url: bad.url.clone(), ..RCfg::default() }, key: "secret-key".into(), eur_per_usd: 0.9 }.ask(b"x", "q").unwrap_err();
        assert!(e.contains("401") && !e.contains("secret-key"), "{e}");
        assert_eq!(bad.hits.load(std::sync::atomic::Ordering::SeqCst), 1, "a wrong key is not asked twice");
    }

    #[test]
    fn a_refusal_of_the_server_is_an_error_without_the_key() {
        let m = mock::serve(403, r#"{"error":{"message":"API key secret-key not valid"}}"#);
        let mut cfg = Config::default();
        cfg.ai.gemini.url = m.url.clone();
        let g = Gemini { cfg: cfg.ai.gemini.clone(), key: "secret-key".into(), full: cfg.clone() };
        let e = g.ask(b"x", "q").unwrap_err();
        assert!(e.contains("403") && !e.contains("secret-key"), "{e}");
    }

    #[test]
    fn ollama_reply_is_read() {
        let m = mock::serve(200, r#"{"message":{"role":"assistant","content":"{\"cells\":[]}"},"prompt_eval_count":700,"eval_count":40}"#);
        let o = Ollama { cfg: OCfg { url: m.url.clone(), ..OCfg::default() }, thinks: true };
        let r = o.ask(b"x", "q").unwrap();
        assert_eq!((r.tokens_in, r.tokens_out, r.cost_eur), (700, 40, 0.0));
        let sent = m.last.lock().unwrap().clone();
        assert!(sent.contains("\"think\":false") && sent.contains("\"images\""));
    }

    #[test]
    fn base64_is_standard() {
        assert_eq!(b64(b"Man"), "TWFu");
        assert_eq!(b64(b"Ma"), "TWE=");
        assert_eq!(b64(b"M"), "TQ==");
    }

    #[test]
    fn gemini_batch_states_inline_answers_and_file_answers_are_read() {
        let reply = json!({ "candidates": [{ "content": { "parts": [{ "text": "{\"cells\":[]}" }] } }], "usageMetadata": { "promptTokenCount": 2000, "candidatesTokenCount": 100, "thoughtsTokenCount": 100 } });
        let file_line = json!({ "key": "r7", "response": reply.clone() }).to_string() + "\n" + &json!({ "key": "r8", "error": { "code": 3, "message": "bad picture" } }).to_string() + "\n";
        let m = mock::serve_with(move |req| {
            let first = req.lines().next().unwrap_or("").to_string();
            if first.contains("/batches/run1") {
                (200, json!({ "name": "batches/run1", "metadata": { "state": "BATCH_STATE_RUNNING" } }).to_string())
            } else if first.contains("/batches/dead1") {
                (200, json!({ "name": "batches/dead1", "metadata": { "state": "BATCH_STATE_EXPIRED" } }).to_string())
            } else if first.contains("/batches/file1") {
                (200, json!({ "name": "batches/file1", "done": true, "metadata": { "state": "BATCH_STATE_SUCCEEDED" }, "response": { "responsesFile": "files/out-1" } }).to_string())
            } else if first.contains("/download/v1beta/files/out-1:download") {
                (200, file_line.clone())
            } else {
                (404, r#"{"error":{"message":"no"}}"#.into())
            }
        });
        let mut cfg = Config::default();
        cfg.ai.gemini.url = m.url.clone();
        let g = Gemini { cfg: cfg.ai.gemini.clone(), key: "secret-key".into(), full: cfg.clone() };
        assert_eq!(g.batch_status("batches/run1", 0.5).unwrap().phase, BatchPhase::Running);
        assert!(matches!(g.batch_status("batches/dead1", 0.5).unwrap().phase, BatchPhase::Failed(ref s) if s.contains("EXPIRED")));
        let st = g.batch_status("batches/file1", 0.5).unwrap();
        assert_eq!(st.phase, BatchPhase::Succeeded);
        assert_eq!(st.answers.len(), 2);
        assert_eq!(st.answers[0].key.as_deref(), Some("r7"));
        let r = st.answers[0].result.as_ref().unwrap();
        assert_eq!((r.tokens_in, r.tokens_out), (2000, 200));
        let want = (2000.0 * 0.25 + 200.0 * 1.50) / 1e6 * 0.95 * 0.5;
        assert!((r.cost_eur - want).abs() < 1e-12, "half price");
        assert_eq!(st.answers[1].result.as_ref().unwrap_err(), "bad picture");
        // a name that is not a batch name never reaches the network
        let hits = m.hits.load(std::sync::atomic::Ordering::SeqCst);
        assert!(g.batch_status("batches/../models/x", 0.5).is_err() && g.batch_status("files/x", 0.5).is_err());
        assert_eq!(m.hits.load(std::sync::atomic::Ordering::SeqCst), hits);
        // errors never carry the key
        let e = g.batch_status("batches/nothere", 0.5).unwrap_err();
        assert!(e.contains("404") && !e.contains("secret-key"), "{e}");
    }

    #[test]
    fn gemini_batch_submit_sends_every_picture_with_its_key_and_returns_the_name() {
        let m = mock::serve(200, r#"{"name":"batches/abc-123"}"#);
        let mut cfg = Config::default();
        cfg.ai.gemini.url = m.url.clone();
        let g = Gemini { cfg: cfg.ai.gemini.clone(), key: "secret-key".into(), full: cfg.clone() };
        let name = g
            .batch_submit("camclean-1-2", &[BatchReq { key: "r1".into(), jpeg: b"\xff\xd8one".to_vec(), prompt: "p1".into() }, BatchReq { key: "r2".into(), jpeg: b"\xff\xd8two".to_vec(), prompt: "p2".into() }])
            .unwrap();
        assert_eq!(name, "batches/abc-123");
        let sent = m.last.lock().unwrap().clone();
        assert!(sent.starts_with("POST /v1beta/models/gemini-3.1-flash-lite:batchGenerateContent"), "{}", &sent[..80.min(sent.len())]);
        let body: Value = serde_json::from_str(sent.split("\r\n\r\n").nth(1).unwrap()).unwrap();
        let reqs = body.pointer("/batch/input_config/requests/requests").and_then(Value::as_array).unwrap();
        assert_eq!(reqs.len(), 2);
        assert_eq!(reqs[1].pointer("/metadata/key").and_then(Value::as_str), Some("r2"));
        assert_eq!(reqs[0].pointer("/request/contents/0/parts/1/inline_data/mime_type").and_then(Value::as_str), Some("image/jpeg"));
        assert_eq!(body.pointer("/batch/display_name").and_then(Value::as_str), Some("camclean-1-2"));
        // a reply without a usable name is an error, not a job we cannot find again
        let bad = mock::serve(200, r#"{"name":"../etc"}"#);
        cfg.ai.gemini.url = bad.url.clone();
        let g2 = Gemini { cfg: cfg.ai.gemini.clone(), key: "secret-key".into(), full: cfg.clone() };
        assert!(g2.batch_submit("x", &[]).is_err());
    }
}
