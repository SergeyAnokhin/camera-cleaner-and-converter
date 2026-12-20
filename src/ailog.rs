//! Journal of the questions sent to AI models from the screens (zones, the review queue, the test):
//! what went out (the text and the picture), what came back, who answered, how long and how much.
//! A row is written before the call (`sending`) so the screen can show a question that is still
//! on its way, and completed after it.
//!
//! `Logged` wraps any provider, so the callers (`zonesuggest`, `review`) stay unaware of the journal.

use crate::config::Config;
use crate::db;
use crate::providers::{Formats, Provider, Reply};
use rusqlite::{params, Connection};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

/// Pictures kept for the window "что отправлено": only the newest ones, the rest is deleted.
const KEEP_IMAGES: i64 = 40;

pub fn dir(cfg: &Config) -> PathBuf {
    Path::new(&cfg.storage.cache).join("ailog")
}

pub struct Logged<'a> {
    pub inner: &'a dyn Provider,
    pub cfg: &'a Config,
    /// `zones` | `review` | `test`
    pub kind: &'a str,
}

impl Provider for Logged<'_> {
    fn id(&self) -> &'static str {
        self.inner.id()
    }
    fn model(&self) -> &str {
        self.inner.model()
    }
    fn is_cloud(&self) -> bool {
        self.inner.is_cloud()
    }
    fn ask_json(&self, jpeg: &[u8], prompt: &str, formats: &Formats) -> Result<Reply, String> {
        // The journal must never break a question: a failure to write it is ignored.
        let conn = db::open(Path::new(&self.cfg.storage.db)).ok();
        let row = conn.as_ref().and_then(|c| begin(c, self.cfg, self.kind, self.inner, jpeg, prompt));
        let r = self.inner.ask_json(jpeg, prompt, formats);
        if let (Some(c), Some(id)) = (conn.as_ref(), row) {
            finish(c, id, &r);
        }
        r
    }
}

fn begin(conn: &Connection, cfg: &Config, kind: &str, p: &dyn Provider, jpeg: &[u8], prompt: &str) -> Option<i64> {
    conn.execute("INSERT INTO ai_log(kind,provider,model,prompt,state,at) VALUES(?1,?2,?3,?4,'sending',?5)", params![kind, p.id(), p.model(), prompt, db::now()]).ok()?;
    let id = conn.last_insert_rowid();
    let d = dir(cfg);
    if std::fs::create_dir_all(&d).is_ok() {
        let name = format!("{id}.jpg");
        if std::fs::write(d.join(&name), jpeg).is_ok() {
            let _ = conn.execute("UPDATE ai_log SET image=?2 WHERE id=?1", params![id, name]);
        }
    }
    prune_images(conn, &d);
    Some(id)
}

fn finish(conn: &Connection, id: i64, r: &Result<Reply, String>) {
    let _ = match r {
        Ok(a) => conn.execute(
            "UPDATE ai_log SET state='ok',response=?2,model_seen=?3,tokens_in=?4,tokens_out=?5,cost_eur=?6,ms=?7 WHERE id=?1",
            params![id, a.text, a.model_seen, a.tokens_in, a.tokens_out, a.cost_eur, a.ms],
        ),
        Err(e) => conn.execute("UPDATE ai_log SET state='error',err=?2 WHERE id=?1", params![id, e]),
    };
}

/// Keeps the newest `KEEP_IMAGES` pictures; the rows stay, only the files go.
fn prune_images(conn: &Connection, d: &Path) {
    let old: Vec<(i64, String)> = conn
        .prepare("SELECT id, image FROM ai_log WHERE image IS NOT NULL ORDER BY id DESC LIMIT -1 OFFSET ?1")
        .and_then(|mut s| s.query_map([KEEP_IMAGES], |r| Ok((r.get(0)?, r.get(1)?))).and_then(|r| r.collect::<Result<Vec<_>, _>>()))
        .unwrap_or_default();
    for (id, name) in old {
        let _ = std::fs::remove_file(d.join(&name));
        let _ = conn.execute("UPDATE ai_log SET image=NULL WHERE id=?1", [id]);
    }
}

/// A question that did not finish (the program was stopped mid-call) must not stay "sending" for ever.
pub fn close_stale(conn: &Connection) {
    let _ = conn.execute("UPDATE ai_log SET state='error', err='прервано: программа была закрыта до ответа' WHERE state='sending' AND at < ?1", [db::now() - 1800]);
}

fn row(r: &rusqlite::Row, full: bool) -> rusqlite::Result<Value> {
    let state: String = r.get("state")?;
    let at: i64 = r.get("at")?;
    let ms: Option<i64> = r.get("ms")?;
    let (model, seen): (String, String) = (r.get("model")?, r.get("model_seen")?);
    let mut v = json!({
        "id": r.get::<_, i64>("id")?, "kind": r.get::<_, String>("kind")?, "provider": r.get::<_, String>("provider")?,
        "model": model, "model_seen": seen,
        // the server named a different model than the one asked for: shown as a warning
        "model_differs": !seen.is_empty() && !seen.starts_with(&model) && !model.starts_with(&seen),
        "state": state, "err": r.get::<_, Option<String>>("err")?, "tokens_in": r.get::<_, Option<i64>>("tokens_in")?, "tokens_out": r.get::<_, Option<i64>>("tokens_out")?,
        "cost_eur": r.get::<_, f64>("cost_eur")?, "ms": ms, "at": at, "has_image": r.get::<_, Option<String>>("image")?.is_some(),
        "elapsed_s": if r.get::<_, String>("state")? == "sending" { json!((db::now() - at).max(0)) } else { Value::Null },
    });
    if full {
        v["prompt"] = json!(r.get::<_, String>("prompt")?);
        v["response"] = json!(r.get::<_, Option<String>>("response")?);
    }
    Ok(v)
}

pub fn list(conn: &Connection, limit: i64) -> rusqlite::Result<Vec<Value>> {
    let mut st = conn.prepare("SELECT * FROM ai_log ORDER BY id DESC LIMIT ?1")?;
    let rows = st.query_map([limit], |r| row(r, false))?.collect::<Result<Vec<_>, _>>()?;
    Ok(rows)
}

pub fn get(conn: &Connection, id: Option<i64>) -> rusqlite::Result<Option<Value>> {
    let sql = if id.is_some() { "SELECT * FROM ai_log WHERE id=?1" } else { "SELECT * FROM ai_log ORDER BY id DESC LIMIT 1 OFFSET ?1" };
    let mut st = conn.prepare(sql)?;
    let mut rows = st.query_map([id.unwrap_or(0)], |r| row(r, true))?;
    rows.next().transpose()
}

/// Typical time of a finished question of this provider (median of the last 15), for "обычно ~N с".
pub fn typical_ms(conn: &Connection, provider: &str, kind: &str) -> Option<i64> {
    let mut v: Vec<i64> = conn
        .prepare("SELECT ms FROM ai_log WHERE provider=?1 AND kind=?2 AND state='ok' AND ms IS NOT NULL ORDER BY id DESC LIMIT 15")
        .and_then(|mut s| s.query_map(params![provider, kind], |r| r.get(0)).and_then(|r| r.collect::<Result<Vec<_>, _>>()))
        .ok()?;
    if v.is_empty() {
        return None;
    }
    v.sort_unstable();
    Some(v[v.len() / 2])
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fake(Result<Reply, String>);
    impl Provider for Fake {
        fn id(&self) -> &'static str {
            "gemini"
        }
        fn model(&self) -> &str {
            "gemini-3.1-flash-lite"
        }
        fn is_cloud(&self) -> bool {
            true
        }
        fn ask_json(&self, _: &[u8], _: &str, _: &Formats) -> Result<Reply, String> {
            self.0.clone()
        }
    }

    fn setup(tag: &str) -> (Config, PathBuf) {
        let base = std::env::temp_dir().join(format!("camclean-ailog-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        let mut cfg = Config::default();
        cfg.storage.db = base.join("t.sqlite").display().to_string();
        cfg.storage.cache = base.join("cache").display().to_string();
        db::open(Path::new(&cfg.storage.db)).unwrap();
        (cfg, base)
    }

    fn formats() -> Formats {
        Formats { standard: json!({}), gemini: json!({}) }
    }

    #[test]
    fn a_question_and_its_answer_are_journaled_with_the_server_model() {
        let (cfg, base) = setup("ok");
        let fake = Fake(Ok(Reply { text: "{\"a\":1}".into(), tokens_in: 1100, tokens_out: 40, cost_eur: 0.0001, ms: 1500, model_seen: "gemini-3.1-flash-lite".into() }));
        let logged = Logged { inner: &fake, cfg: &cfg, kind: "test" };
        logged.ask_json(&[1, 2, 3], "hello", &formats()).unwrap();
        let conn = db::open(Path::new(&cfg.storage.db)).unwrap();
        let v = get(&conn, None).unwrap().unwrap();
        assert_eq!(v["state"], "ok");
        assert_eq!(v["prompt"], "hello");
        assert_eq!(v["response"], "{\"a\":1}");
        assert_eq!(v["model_seen"], "gemini-3.1-flash-lite");
        assert_eq!(v["model_differs"], false);
        assert_eq!(v["has_image"], true);
        assert_eq!(std::fs::read(dir(&cfg).join("1.jpg")).unwrap(), vec![1, 2, 3]);
        assert_eq!(typical_ms(&conn, "gemini", "test"), Some(1500));
        let _ = std::fs::remove_dir_all(base);
    }

    #[test]
    fn a_failed_question_keeps_the_error_and_a_foreign_model_is_flagged() {
        let (cfg, base) = setup("err");
        let logged = Logged { inner: &Fake(Err("HTTP 429".into())), cfg: &cfg, kind: "zones" };
        assert!(logged.ask_json(&[9], "q", &formats()).is_err());
        let conn = db::open(Path::new(&cfg.storage.db)).unwrap();
        let v = get(&conn, Some(1)).unwrap().unwrap();
        assert_eq!((v["state"].as_str(), v["err"].as_str()), (Some("error"), Some("HTTP 429")));
        conn.execute("UPDATE ai_log SET model_seen='gemini-1.5-flash' WHERE id=1", []).unwrap();
        assert_eq!(get(&conn, Some(1)).unwrap().unwrap()["model_differs"], true);
        let _ = std::fs::remove_dir_all(base);
    }

    #[test]
    fn only_the_newest_pictures_are_kept() {
        let (cfg, base) = setup("prune");
        let fake = Fake(Ok(Reply::default()));
        let logged = Logged { inner: &fake, cfg: &cfg, kind: "zones" };
        for _ in 0..(KEEP_IMAGES + 5) {
            logged.ask_json(&[7], "q", &formats()).unwrap();
        }
        let conn = db::open(Path::new(&cfg.storage.db)).unwrap();
        let n: i64 = conn.query_row("SELECT count(*) FROM ai_log WHERE image IS NOT NULL", [], |r| r.get(0)).unwrap();
        assert_eq!(n, KEEP_IMAGES);
        assert!(!dir(&cfg).join("1.jpg").exists());
        let _ = std::fs::remove_dir_all(base);
    }
}
