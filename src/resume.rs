//! What the analysis was doing, kept in the database so it can be continued after a restart.
//!
//! The results of every clip are already written as they come, so a run that dies in the middle
//! loses only the clips in flight. What was missing is *the memory of the run itself*: which step,
//! which epochs, which limits. It lives in `kv` under one key and is refreshed by a small watcher
//! thread while the job works, so the state survives Ctrl+C, a closed window or a reboot.

use crate::db;
use crate::stage::StageJob;
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};

const KEY: &str = "stage.last_run";

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
pub struct RunSpec {
    /// profile | motion | detect | chain
    pub plan: String,
    /// `None` = every epoch with a role.
    pub epochs: Option<Vec<i64>>,
    /// dense | all (motion and chain)
    pub scope: String,
    pub limit: Option<usize>,
    /// Quiet nursery clips for the empty-room check (detect and chain).
    pub samples: bool,
    pub started: i64,
    /// running | paused | stopped | error | done
    pub state: String,
    pub done: u64,
    pub todo: u64,
    /// A chained run: "2/4 · движение".
    pub step: String,
    pub error: String,
    pub updated: i64,
    /// Forecast per step, computed by the screen at the start (only for the chain).
    pub plan_secs: serde_json::Value,
    /// Motion takes only clips that have no result of any kind: "continue with the zones just edited".
    /// Not remembered for later starts: a plain "continue" after a restart recomputes what is stale.
    #[serde(skip)]
    pub keep_done: bool,
}

pub fn save(conn: &Connection, spec: &RunSpec) -> rusqlite::Result<()> {
    db::kv_set(conn, KEY, &serde_json::to_string(spec).unwrap_or_default())
}

pub fn load(conn: &Connection) -> Option<RunSpec> {
    db::kv_get(conn, KEY).and_then(|s| serde_json::from_str(&s).ok())
}

pub fn forget(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute("DELETE FROM kv WHERE key=?1", [KEY]).map(|_| ())
}

/// A saved run the user may continue: it did not end with "done", and no job works right now.
/// `running` / `paused` on disk with no job means the program was closed in the middle.
pub fn resumable(spec: &RunSpec, job_running: bool) -> Option<&'static str> {
    if job_running {
        return None;
    }
    match spec.state.as_str() {
        "running" | "paused" => Some("interrupted"),
        "stopped" => Some("stopped"),
        "error" => Some("error"),
        _ => None,
    }
}

/// The state word for a snapshot of the job.
pub fn state_of(running: bool, paused: bool, error: &str, stopped: bool) -> &'static str {
    if running {
        if paused {
            "paused"
        } else {
            "running"
        }
    } else if !error.is_empty() {
        "error"
    } else if stopped {
        "stopped"
    } else {
        "done"
    }
}

/// Mirrors the job into the database: on every change of state and every 10 s with the progress;
/// ends with the final state when the job ends.
pub fn watch(job: Arc<StageJob>, db_path: PathBuf, mut spec: RunSpec) {
    let my_run = job.run_no.load(Ordering::SeqCst);
    std::thread::spawn(move || {
        let mut last_state = String::new();
        let mut last_write: Option<Instant> = None;
        loop {
            // A newer run took the job over (a restart after a zone edit): its own watcher writes from now on.
            if job.run_no.load(Ordering::SeqCst) != my_run {
                break;
            }
            let snap = job.snapshot();
            let st = state_of(snap.running, snap.paused, &snap.error, snap.stopped);
            let due = last_write.is_none_or(|t| t.elapsed() >= Duration::from_secs(10));
            if st != last_state || (snap.running && due) || !snap.running {
                spec.state = st.into();
                spec.done = snap.done + snap.before;
                spec.todo = snap.todo + snap.before;
                spec.step = snap.step.clone();
                spec.error = snap.error.clone();
                spec.updated = db::now();
                if let Ok(conn) = db::open(&db_path) {
                    let _ = save(&conn, &spec);
                }
                last_state = st.into();
                last_write = Some(Instant::now());
            }
            if !snap.running {
                break;
            }
            std::thread::sleep(Duration::from_secs(1));
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mem() -> Connection {
        let c = Connection::open_in_memory().unwrap();
        c.execute("CREATE TABLE kv (key TEXT PRIMARY KEY, value TEXT NOT NULL)", []).unwrap();
        c
    }

    #[test]
    fn the_run_is_saved_loaded_and_forgotten() {
        let c = mem();
        assert!(load(&c).is_none());
        let spec = RunSpec { plan: "chain".into(), epochs: Some(vec![3, 5]), scope: "dense".into(), limit: Some(20), samples: true, state: "running".into(), step: "2/4 · движение".into(), ..Default::default() };
        save(&c, &spec).unwrap();
        assert_eq!(load(&c), Some(spec.clone()));
        let mut s2 = spec;
        s2.state = "paused".into();
        save(&c, &s2).unwrap();
        assert_eq!(load(&c).unwrap().state, "paused", "one key, the latest state wins");
        forget(&c).unwrap();
        assert!(load(&c).is_none());
    }

    #[test]
    fn only_an_unfinished_run_without_a_job_can_be_continued() {
        let mk = |s: &str| RunSpec { state: s.into(), ..Default::default() };
        assert_eq!(resumable(&mk("running"), false), Some("interrupted"), "the program was closed in the middle");
        assert_eq!(resumable(&mk("paused"), false), Some("interrupted"));
        assert_eq!(resumable(&mk("stopped"), false), Some("stopped"));
        assert_eq!(resumable(&mk("error"), false), Some("error"));
        assert_eq!(resumable(&mk("done"), false), None);
        assert_eq!(resumable(&mk("running"), true), None, "it is working right now");
    }

    #[test]
    fn state_words() {
        assert_eq!(state_of(true, false, "", false), "running");
        assert_eq!(state_of(true, true, "", false), "paused");
        assert_eq!(state_of(false, false, "", true), "stopped");
        assert_eq!(state_of(false, false, "сбой", true), "error", "an error wins over a stop");
        assert_eq!(state_of(false, false, "", false), "done");
    }

    #[test]
    fn old_saved_runs_without_new_fields_still_load() {
        let c = mem();
        db::kv_set(&c, KEY, r#"{"plan":"motion","state":"stopped"}"#).unwrap();
        let s = load(&c).unwrap();
        assert_eq!(s.plan, "motion");
        assert!(s.epochs.is_none() && s.plan_secs.is_null());
    }
}
