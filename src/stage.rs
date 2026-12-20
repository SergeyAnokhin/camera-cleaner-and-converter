//! Shared state of the M2 background jobs (profile / motion / apply / restore / purge)
//! and the small helpers they have in common (waiting for the share, process niceties).
//!
//! Two instances live in the app: the *analysis* job (profile, motion: they read the share
//! heavily and are mutually exclusive with index and epochs) and the *apply* job
//! (quarantine moves: light, may run while an analysis is going).

use crate::db;
use serde::Serialize;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::Duration;

/// One line of the progress table: an epoch, a camera or a quarantine batch.
#[derive(Serialize, Clone, Default)]
pub struct Unit {
    pub name: String,
    pub id: i64,
    /// queued | working | done | stopped | error
    pub state: String,
    pub total: u64,
    pub done: u64,
    /// Clips that could not be read (marked `bad`) or items that failed.
    pub bad: u64,
    pub message: String,
}

#[derive(Serialize, Clone, Default)]
pub struct SState {
    /// profile | motion | apply | restore | purge
    pub kind: String,
    pub running: bool,
    pub stopping: bool,
    pub started: i64,
    pub finished: i64,
    pub error: String,
    pub workers: usize,
    pub todo: u64,
    pub done: u64,
    pub failed: u64,
    /// Workers currently waiting for the share to come back.
    pub share_waiting: usize,
    /// Mean seconds per unit of work (one worker), measured in this run.
    pub unit_secs: f64,
    pub units: Vec<Unit>,
    pub notes: Vec<String>,
    /// A chained job (stage M5 re-run): which step is going, e.g. "2/4 · детектор".
    pub step: String,
    /// The job waits (the user's pause or the schedule); running stays true.
    pub paused: bool,
    /// Why it waits: "user" | "schedule".
    pub pause_why: String,
    /// Job-specific numbers (the converter: freed bytes, speed, volumes).
    pub extra: serde_json::Value,
}

#[derive(Default)]
pub struct StageJob {
    pub cancel: AtomicBool,
    /// The user's pause: workers finish what they hold and take nothing new.
    pub pause: AtomicBool,
    pub state: Mutex<SState>,
    pub waiting: AtomicUsize,
    micros: AtomicU64,
    count: AtomicU64,
}

impl StageJob {
    pub fn snapshot(&self) -> SState {
        let mut s = self.state.lock().unwrap().clone();
        s.share_waiting = self.waiting.load(Ordering::Relaxed);
        let n = self.count.load(Ordering::Relaxed);
        if n > 0 {
            s.unit_secs = self.micros.load(Ordering::Relaxed) as f64 / 1e6 / n as f64;
        }
        s
    }

    pub fn running(&self) -> bool {
        self.state.lock().unwrap().running
    }

    /// Marks the job as started; refuses when it already runs.
    pub fn begin(&self, kind: &str, workers: usize, todo: u64, units: Vec<Unit>) -> Result<(), String> {
        let mut st = self.state.lock().unwrap();
        if st.running {
            return Err("Эта задача уже идёт".into());
        }
        *st = SState { kind: kind.into(), running: true, started: db::now(), workers, todo, units, ..Default::default() };
        self.cancel.store(false, Ordering::SeqCst);
        self.pause.store(false, Ordering::SeqCst);
        self.waiting.store(0, Ordering::SeqCst);
        self.micros.store(0, Ordering::SeqCst);
        self.count.store(0, Ordering::SeqCst);
        Ok(())
    }

    pub fn set_pause(&self, on: bool) {
        self.pause.store(on, Ordering::SeqCst);
        let mut st = self.state.lock().unwrap();
        st.paused = on;
        st.pause_why = if on { "user".into() } else { String::new() };
    }

    /// Replaces the job-specific numbers shown in the task bar.
    pub fn set_extra(&self, v: serde_json::Value) {
        self.state.lock().unwrap().extra = v;
    }

    /// Blocks while the user's pause or `hold` (the schedule) asks to wait. `false` = cancelled meanwhile.
    pub fn wait_while_paused(&self, hold: &dyn Fn() -> bool) -> bool {
        loop {
            if self.cancelled() {
                return false;
            }
            let user = self.pause.load(Ordering::SeqCst);
            let sched = !user && hold();
            {
                let mut st = self.state.lock().unwrap();
                st.paused = user || sched;
                st.pause_why = if user { "user".into() } else if sched { "schedule".into() } else { String::new() };
            }
            if !user && !sched {
                return true;
            }
            std::thread::sleep(Duration::from_millis(500));
        }
    }

    /// Next step of a chained job: new progress lines and counters, same run (not cancelled).
    pub fn restep(&self, step: &str, units: Vec<Unit>) {
        let mut st = self.state.lock().unwrap();
        st.step = step.into();
        st.units = units;
        st.todo = 0;
        st.done = 0;
        st.failed = 0;
        self.micros.store(0, Ordering::SeqCst);
        self.count.store(0, Ordering::SeqCst);
    }

    pub fn note(&self, s: String) {
        self.state.lock().unwrap().notes.push(s);
    }

    pub fn end(&self, result: Result<(), String>) {
        let mut st = self.state.lock().unwrap();
        st.running = false;
        st.stopping = false;
        st.finished = db::now();
        if let Err(e) = result {
            st.error = e;
        }
    }

    pub fn stop(&self) {
        self.cancel.store(true, Ordering::SeqCst);
        self.state.lock().unwrap().stopping = true;
    }

    pub fn cancelled(&self) -> bool {
        self.cancel.load(Ordering::SeqCst)
    }

    /// Records the time one unit of work took (for the forecast).
    pub fn timed(&self, micros: u64) {
        self.micros.fetch_add(micros, Ordering::Relaxed);
        self.count.fetch_add(1, Ordering::Relaxed);
    }

    pub fn unit(&self, idx: usize, f: impl FnOnce(&mut Unit)) {
        let mut st = self.state.lock().unwrap();
        if let Some(u) = st.units.get_mut(idx) {
            f(u);
        }
    }

    pub fn add_todo(&self, n: u64) {
        self.state.lock().unwrap().todo += n;
    }

    pub fn tick(&self, idx: usize, ok: bool, message: Option<String>) {
        let mut st = self.state.lock().unwrap();
        st.done += 1;
        if !ok {
            st.failed += 1;
        }
        if let Some(u) = st.units.get_mut(idx) {
            u.done += 1;
            if !ok {
                u.bad += 1;
            }
            if let Some(m) = message {
                u.message = m;
            }
            if u.state == "queued" {
                u.state = "working".into();
            }
        }
    }
}

/// Is the share reachable at all?
pub fn share_alive(root: &Path) -> bool {
    std::fs::read_dir(root).is_ok()
}

/// Waits (cancellable) until the share answers again. Returns false when cancelled.
/// Delay grows 5 → 60 s; nothing is counted as a failure meanwhile.
pub fn wait_for_share(job: &StageJob, root: &Path) -> bool {
    job.waiting.fetch_add(1, Ordering::SeqCst);
    let mut delay = 5u64;
    let alive = loop {
        let mut cancelled = false;
        for _ in 0..delay {
            if job.cancelled() {
                cancelled = true;
                break;
            }
            std::thread::sleep(Duration::from_secs(1));
        }
        if cancelled {
            break false;
        }
        if share_alive(root) {
            break true;
        }
        delay = (delay * 2).min(60);
    };
    job.waiting.fetch_sub(1, Ordering::SeqCst);
    alive
}
