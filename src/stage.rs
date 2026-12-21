//! Shared state of the M2 background jobs (profile / motion / apply / restore / purge)
//! and the small helpers they have in common (waiting for the share, process niceties).
//!
//! Two instances live in the app: the *analysis* job (profile, motion: they read the share
//! heavily and are mutually exclusive with index and epochs) and the *apply* job
//! (quarantine moves: light, may run while an analysis is going).

use crate::db;
use serde::Serialize;
use std::collections::{BTreeMap, VecDeque};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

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
    /// Work of this step finished by EARLIER runs (before a pause, a restart): the screens show
    /// `before + done` of `before + todo`, so a continued run does not look like it started over.
    /// Speed and forecast use `done` / `todo` of this run only.
    pub before: u64,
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
    /// The run ended because the user stopped it (not because it finished or failed).
    pub stopped: bool,
    /// Units per second over the last ~10 minutes of *active* time (pauses do not count); `None` until known.
    pub rate_recent: Option<f64>,
    /// Seconds left at that speed; `None` when the speed is not known yet.
    pub eta_secs: Option<f64>,
    /// Seconds the run has actually worked (pauses left out).
    pub active_secs: f64,
    /// Units done per full active minute, oldest first (the little speed chart).
    pub speed_hist: Vec<u64>,
}

/// Window of the speed estimate: "the last 10 minutes".
pub const RATE_WINDOW_SECS: f64 = 600.0;

/// Progress samples for the speed and the forecast. Time here is *active* time: the user's pause
/// and the schedule's hold do not count, so a night's pause does not make the estimate absurd.
pub struct Rate {
    t0: Instant,
    paused_since: Option<Instant>,
    paused_total: f64,
    /// (active seconds, done) taken at most every 5 s.
    pts: VecDeque<(f64, u64)>,
    per_min: VecDeque<u64>,
    min_idx: usize,
    min_mark: u64,
}

impl Default for Rate {
    fn default() -> Self {
        Rate { t0: Instant::now(), paused_since: None, paused_total: 0.0, pts: VecDeque::new(), per_min: VecDeque::new(), min_idx: 0, min_mark: 0 }
    }
}

impl Rate {
    pub fn active(&self) -> f64 {
        let waiting = self.paused_since.map(|p| p.elapsed().as_secs_f64()).unwrap_or(0.0);
        (self.t0.elapsed().as_secs_f64() - self.paused_total - waiting).max(0.0)
    }

    /// Idempotent: called every 500 ms while paused.
    pub fn set_paused(&mut self, on: bool) {
        match (on, self.paused_since) {
            (true, None) => self.paused_since = Some(Instant::now()),
            (false, Some(p)) => {
                self.paused_total += p.elapsed().as_secs_f64();
                self.paused_since = None;
            }
            _ => {}
        }
    }

    pub fn record(&mut self, done: u64) {
        let a = self.active();
        if self.pts.back().is_none_or(|b| a - b.0 >= 5.0) {
            self.pts.push_back((a, done));
            while self.pts.len() > 2 && a - self.pts[0].0 > RATE_WINDOW_SECS + 60.0 {
                self.pts.pop_front();
            }
        }
        while (self.min_idx + 1) as f64 * 60.0 <= a {
            self.per_min.push_back(done.saturating_sub(self.min_mark));
            self.min_mark = done;
            self.min_idx += 1;
            if self.per_min.len() > 40 {
                self.per_min.pop_front();
            }
        }
    }
}

/// Units per second over the last `RATE_WINDOW_SECS` of active time; before the window is filled, over the whole run.
pub fn recent_rate(pts: &VecDeque<(f64, u64)>, active: f64, done: u64) -> Option<f64> {
    let start = pts.iter().find(|p| active - p.0 <= RATE_WINDOW_SECS).or(pts.back()).copied().unwrap_or((0.0, 0));
    let dt = active - start.0;
    if dt >= 20.0 && done > start.1 {
        return Some((done - start.1) as f64 / dt);
    }
    if active >= 5.0 && done > 0 {
        return Some(done as f64 / active);
    }
    None
}

pub fn eta_secs(rate: Option<f64>, todo: u64, done: u64) -> Option<f64> {
    if todo <= done {
        return Some(0.0);
    }
    rate.filter(|r| *r > 0.0).map(|r| (todo - done) as f64 / r)
}

// ---------------------------------------------------------------- live view

fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

/// Size of the pictures of the live view (RGB, 16:9): the analysis frame as it is, nothing thrown away
/// (it was 240x135 and looked blurry next to the sharp zoom when stretched over the big screen).
pub const SHOT_W: usize = 320;
pub const SHOT_H: usize = 180;

/// Nearest-neighbour reduction of an RGB24 picture.
pub fn shrink_rgb(src: &[u8], sw: usize, sh: usize, dw: usize, dh: usize) -> Vec<u8> {
    let mut out = vec![0u8; dw * dh * 3];
    if src.len() < sw * sh * 3 {
        return out;
    }
    for y in 0..dh {
        let sy = ((y * 2 + 1) * sh / (dh * 2)).min(sh - 1);
        for x in 0..dw {
            let sx = ((x * 2 + 1) * sw / (dw * 2)).min(sw - 1);
            let (si, di) = ((sy * sw + sx) * 3, (y * dw + x) * 3);
            out[di..di + 3].copy_from_slice(&src[si..si + 3]);
        }
    }
    out
}

/// One line of the ticker: what was just looked at and what came out of it.
#[derive(Serialize, Clone)]
pub struct LiveEv {
    pub seq: u64,
    pub at: i64,
    /// quiet | motion | person | animal | bird | unsure | error | info
    pub cls: String,
    pub text: String,
}

/// A box drawn over the picture (coordinates 0..1).
#[derive(Serialize, Clone, Default)]
pub struct LiveBox {
    pub x0: f32,
    pub y0: f32,
    pub x1: f32,
    pub y1: f32,
    pub cls: String,
    pub conf: f32,
    pub counted: bool,
}

/// A magnified piece of the frame where the peak pair changed: the same spot twice, before and after.
#[derive(Serialize, Clone, Default)]
pub struct LiveZoom {
    /// Where the piece lies on the picture (0..1): the screen outlines it.
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
    /// Size in pixels of each of the two pieces.
    pub pw: u32,
    pub ph: u32,
    /// base64 of RGB24 `pw` x `ph`: the frame before the change and the frame after it.
    pub a: String,
    pub b: String,
}

/// Crops `w` x `h` pixels at (`x0`, `y0`) out of an RGB24 frame `sw` wide. Short buffers give black.
pub fn crop_rgb(src: &[u8], sw: usize, sh: usize, x0: usize, y0: usize, w: usize, h: usize) -> Vec<u8> {
    let mut out = vec![0u8; w * h * 3];
    if src.len() < sw * sh * 3 || x0 + w > sw || y0 + h > sh {
        return out;
    }
    for y in 0..h {
        let si = ((y0 + y) * sw + x0) * 3;
        out[y * w * 3..(y + 1) * w * 3].copy_from_slice(&src[si..si + w * 3]);
    }
    out
}

/// A picture the program has just looked at, with everything it found on it.
#[derive(Serialize, Clone, Default)]
pub struct LiveShot {
    pub seq: u64,
    pub at: i64,
    /// profile | motion | detect
    pub kind: String,
    pub camera: String,
    pub epoch: String,
    /// The epoch's id: the zone editor on the monitor needs to know whose zones it draws.
    pub epoch_id: i64,
    pub clip: String,
    pub ts: i64,
    pub w: u32,
    pub h: u32,
    /// base64 of RGB24 `w` x `h`.
    pub img: String,
    /// base64 of 32x18 bytes: motion strength per cell.
    pub map: String,
    /// base64 of 32x18 bytes: how much of the cell is hidden by the noise mask (profile: cells that kept moving).
    pub mask: String,
    pub boxes: Vec<LiveBox>,
    /// Short verdict for the stamp on the picture.
    pub verdict: String,
    pub cls: String,
    pub note: String,
    /// "Was → became" of the place that changed most (motion clips only).
    pub zoom: Option<LiveZoom>,
}

#[derive(Default)]
struct LiveInner {
    events: VecDeque<LiveEv>,
    shots: VecDeque<LiveShot>,
    counters: BTreeMap<String, u64>,
}

/// What the screen shows while a job works. Text lines are cheap and always kept; pictures cost a
/// frame copy, so they are made only when someone watches and not too often (see `take_slot`).
#[derive(Default)]
pub struct Live {
    seen_ms: AtomicU64,
    slow: AtomicBool,
    last_shot_ms: AtomicU64,
    seq: AtomicU64,
    /// A sharp zoom piece is being cut from the video right now (at most one at a time).
    hires_busy: AtomicBool,
    inner: Mutex<LiveInner>,
}

const LIVE_WATCH_MS: u64 = 15_000;
const LIVE_KEEP_EVENTS: usize = 80;
const LIVE_KEEP_SHOTS: usize = 8;
/// Gap between two pictures: the normal mode; the "less often" mode for a clip with something in it
/// (movement, a person, an animal) and for a quiet one.
const LIVE_GAP_MS: u64 = 1_500;
const LIVE_GAP_SLOW_HOT_MS: u64 = 2_000;
const LIVE_GAP_SLOW_CALM_MS: u64 = 15_000;

impl Live {
    pub fn reset(&self) {
        *self.inner.lock().unwrap() = LiveInner::default();
        self.last_shot_ms.store(0, Ordering::SeqCst);
    }

    /// A viewer asked for the state; `slow` = the "less often" mode.
    pub fn viewed(&self, slow: bool) {
        self.seen_ms.store(now_ms(), Ordering::SeqCst);
        self.slow.store(slow, Ordering::SeqCst);
    }

    pub fn watched(&self) -> bool {
        let seen = self.seen_ms.load(Ordering::SeqCst);
        seen > 0 && now_ms().saturating_sub(seen) <= LIVE_WATCH_MS
    }

    /// Keep the frame of the clip being analysed? Only while somebody watches (a copy of one frame, cheap).
    pub fn want_frame(&self) -> bool {
        self.watched()
    }

    /// May a finished clip put its picture on the screen now? `hot` = there is something to see in it.
    /// "Show" mode: one picture per 1.5 s whatever the clip. "Less often": a clip with movement every 2 s,
    /// a quiet one only when nothing was shown for 15 s. `true` for exactly one caller per gap.
    pub fn take_slot(&self, hot: bool) -> bool {
        if !self.watched() {
            return false;
        }
        let gap = match (self.slow.load(Ordering::SeqCst), hot) {
            (false, _) => LIVE_GAP_MS,
            (true, true) => LIVE_GAP_SLOW_HOT_MS,
            (true, false) => LIVE_GAP_SLOW_CALM_MS,
        };
        let (now, last) = (now_ms(), self.last_shot_ms.load(Ordering::SeqCst));
        now.saturating_sub(last) >= gap && self.last_shot_ms.compare_exchange(last, now, Ordering::SeqCst, Ordering::SeqCst).is_ok()
    }

    /// Asks for the one place of the sharp zoom cut; `true` = yours, give it back with `release_hires`.
    pub fn take_hires(&self) -> bool {
        self.hires_busy.compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst).is_ok()
    }

    pub fn release_hires(&self) {
        self.hires_busy.store(false, Ordering::SeqCst);
    }

    pub fn event(&self, cls: &str, text: String) {
        let seq = self.seq.fetch_add(1, Ordering::SeqCst) + 1;
        let mut g = self.inner.lock().unwrap();
        *g.counters.entry(cls.to_string()).or_insert(0) += 1;
        g.events.push_back(LiveEv { seq, at: db::now(), cls: cls.into(), text });
        while g.events.len() > LIVE_KEEP_EVENTS {
            g.events.pop_front();
        }
    }

    pub fn shot(&self, mut s: LiveShot) {
        s.seq = self.seq.fetch_add(1, Ordering::SeqCst) + 1;
        s.at = db::now();
        let mut g = self.inner.lock().unwrap();
        g.shots.push_back(s);
        while g.shots.len() > LIVE_KEEP_SHOTS {
            g.shots.pop_front();
        }
    }

    /// Everything newer than `since`; the counters are always complete.
    pub fn snapshot(&self, since: u64) -> serde_json::Value {
        let g = self.inner.lock().unwrap();
        serde_json::json!({
            "seq": self.seq.load(Ordering::SeqCst),
            "events": g.events.iter().filter(|e| e.seq > since).collect::<Vec<_>>(),
            "shots": g.shots.iter().filter(|s| s.seq > since).collect::<Vec<_>>(),
            "counters": g.counters,
        })
    }
}

#[derive(Default)]
pub struct StageJob {
    pub live: Live,
    pub rate: Mutex<Rate>,
    pub cancel: AtomicBool,
    /// The user's pause: workers finish what they hold and take nothing new.
    pub pause: AtomicBool,
    pub state: Mutex<SState>,
    pub waiting: AtomicUsize,
    /// Number of the current run (grows with every `begin`): a watcher of an older run must not write over a newer one.
    pub run_no: AtomicU64,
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
        let r = self.rate.lock().unwrap();
        s.active_secs = if s.started > 0 { r.active() } else { 0.0 };
        s.rate_recent = recent_rate(&r.pts, s.active_secs, s.done);
        s.eta_secs = if s.running { eta_secs(s.rate_recent, s.todo, s.done) } else { None };
        s.speed_hist = r.per_min.iter().copied().collect();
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
        self.run_no.fetch_add(1, Ordering::SeqCst);
        self.waiting.store(0, Ordering::SeqCst);
        self.micros.store(0, Ordering::SeqCst);
        self.count.store(0, Ordering::SeqCst);
        *self.rate.lock().unwrap() = Rate::default();
        self.live.reset();
        Ok(())
    }

    pub fn set_pause(&self, on: bool) {
        self.pause.store(on, Ordering::SeqCst);
        self.rate.lock().unwrap().set_paused(on);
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
            self.rate.lock().unwrap().set_paused(user || sched);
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
        st.before = 0;
        st.failed = 0;
        self.micros.store(0, Ordering::SeqCst);
        self.count.store(0, Ordering::SeqCst);
        let mut r = self.rate.lock().unwrap();
        r.pts.clear();
        r.per_min.clear();
        r.min_idx = 0;
        r.min_mark = 0;
        r.t0 = Instant::now();
        r.paused_total = 0.0;
        r.paused_since = None;
    }

    pub fn note(&self, s: String) {
        self.state.lock().unwrap().notes.push(s);
    }

    pub fn end(&self, result: Result<(), String>) {
        let mut st = self.state.lock().unwrap();
        st.running = false;
        st.stopping = false;
        st.stopped = self.cancel.load(Ordering::SeqCst);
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

    /// Work of this step that earlier runs already did (see `SState::before`).
    pub fn add_before(&self, n: u64) {
        self.state.lock().unwrap().before += n;
    }

    pub fn tick(&self, idx: usize, ok: bool, message: Option<String>) {
        let mut st = self.state.lock().unwrap();
        st.done += 1;
        self.rate.lock().unwrap().record(st.done);
        if !ok {
            st.failed += 1;
            if let Some(m) = &message {
                self.live.event("error", m.clone());
            }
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    fn pts(v: &[(f64, u64)]) -> VecDeque<(f64, u64)> {
        v.iter().copied().collect()
    }

    #[test]
    fn speed_is_taken_over_the_last_ten_minutes_only() {
        // 1 clip/s for the first 20 minutes, then 1 clip per 10 s: the recent speed is the slow one.
        let mut v = vec![];
        for t in (0..=1200).step_by(60) {
            v.push((t as f64, t as u64));
        }
        for t in (1260..=1800).step_by(60) {
            v.push((t as f64, 1200 + (t as u64 - 1200) / 10));
        }
        let done = 1200 + 60;
        let r = recent_rate(&pts(&v), 1800.0, done).unwrap();
        assert!((r - 0.1).abs() < 0.02, "got {r}");
    }

    #[test]
    fn young_run_uses_the_whole_run_and_unknown_speed_gives_no_eta() {
        assert_eq!(recent_rate(&pts(&[]), 2.0, 5), None);
        assert_eq!(recent_rate(&pts(&[]), 0.0, 0), None);
        let r = recent_rate(&pts(&[(5.0, 3)]), 10.0, 6).unwrap();
        assert!((r - 0.6).abs() < 1e-9);
        assert_eq!(eta_secs(None, 100, 10), None);
        assert_eq!(eta_secs(Some(0.0), 100, 10), None);
        assert_eq!(eta_secs(Some(2.0), 100, 20), Some(40.0));
        assert_eq!(eta_secs(None, 100, 100), Some(0.0), "nothing left: no wait");
    }

    #[test]
    fn a_pause_does_not_count_as_work_time() {
        let mut r = Rate::default();
        r.paused_since = Instant::now().checked_sub(Duration::from_secs(30));
        r.t0 = Instant::now().checked_sub(Duration::from_secs(40)).unwrap_or_else(Instant::now);
        if r.paused_since.is_some() && r.t0.elapsed().as_secs() >= 40 {
            let a = r.active();
            assert!(a < 11.0, "40 s since the start, 30 s of them paused: {a}");
            r.set_paused(false);
            assert!(r.paused_since.is_none() && r.paused_total >= 29.0);
        }
    }

    #[test]
    fn a_pause_holds_the_workers_and_a_stop_frees_them() {
        let job = Arc::new(StageJob::default());
        job.begin("motion", 2, 10, vec![]).unwrap();
        job.set_pause(true);
        assert!(job.snapshot().paused);
        let (j1, j2) = (job.clone(), job.clone());
        let w1 = std::thread::spawn(move || j1.wait_while_paused(&|| false));
        let w2 = std::thread::spawn(move || j2.wait_while_paused(&|| false));
        std::thread::sleep(Duration::from_millis(900));
        assert!(!w1.is_finished() && !w2.is_finished(), "both wait while paused");
        job.set_pause(false);
        assert!(w1.join().unwrap(), "the continue lets the worker take the next clip");
        assert!(w2.join().unwrap());
        // stopping while paused frees the worker with `false` (no new clip)
        job.set_pause(true);
        let j3 = job.clone();
        let w3 = std::thread::spawn(move || j3.wait_while_paused(&|| false));
        std::thread::sleep(Duration::from_millis(600));
        job.stop();
        assert!(!w3.join().unwrap());
        job.end(Ok(()));
        let s = job.snapshot();
        assert!(s.stopped && !s.running, "the run is marked as stopped by the user");
    }

    /// A watcher of the previous run must notice that a newer run took the job over (the restart after a zone edit).
    #[test]
    fn every_start_gets_its_own_run_number() {
        let job = StageJob::default();
        job.begin("motion", 1, 1, vec![]).unwrap();
        let first = job.run_no.load(Ordering::SeqCst);
        job.end(Ok(()));
        job.begin("motion", 1, 1, vec![]).unwrap();
        assert_ne!(first, job.run_no.load(Ordering::SeqCst), "the second start is a different run");
    }

    #[test]
    fn errors_of_clips_reach_the_ticker() {
        let job = StageJob::default();
        job.begin("motion", 1, 3, vec![Unit::default()]).unwrap();
        job.tick(0, true, None);
        job.tick(0, false, Some("a/1.mp4: ffmpeg не вернул кадров".into()));
        let s = job.live.snapshot(0);
        assert_eq!(s["counters"]["error"], 1);
        assert_eq!(s["events"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn minute_chart_counts_clips_per_minute() {
        let mut r = Rate::default();
        r.t0 = Instant::now().checked_sub(Duration::from_secs(185)).unwrap_or_else(Instant::now);
        if r.t0.elapsed().as_secs() >= 185 {
            r.record(30);
            assert_eq!(r.per_min.len(), 3, "three full minutes passed");
            assert_eq!(r.per_min.iter().sum::<u64>(), 30);
        }
    }

    #[test]
    fn pictures_are_made_only_for_a_viewer_and_not_too_often() {
        let l = Live::default();
        assert!(!l.want_frame() && !l.take_slot(true), "nobody watches: no frame copies");
        l.viewed(false);
        assert!(l.want_frame());
        assert!(l.take_slot(false));
        assert!(!l.take_slot(true), "the same interval: no second picture");
        l.last_shot_ms.store(now_ms() - 2000, Ordering::SeqCst);
        assert!(l.take_slot(false), "the normal mode shows a quiet clip too");
        l.viewed(true);
        l.last_shot_ms.store(now_ms() - 2500, Ordering::SeqCst);
        assert!(!l.take_slot(false), "the slow mode: a quiet clip waits 15 s");
        assert!(l.take_slot(true), "the slow mode: a clip with movement waits only 2 s");
        assert!(!l.take_slot(true), "...and not less");
        l.last_shot_ms.store(now_ms() - 16_000, Ordering::SeqCst);
        assert!(l.take_slot(false), "a quiet clip after a long pause");
        l.seen_ms.store(now_ms() - 60_000, Ordering::SeqCst);
        l.last_shot_ms.store(0, Ordering::SeqCst);
        assert!(!l.take_slot(true), "a viewer who left stops the copies");
    }

    #[test]
    fn ticker_keeps_the_tail_and_counts_everything() {
        let l = Live::default();
        for i in 0..200 {
            l.event(if i % 2 == 0 { "quiet" } else { "motion" }, format!("клип {i}"));
        }
        let s = l.snapshot(0);
        assert_eq!(s["events"].as_array().unwrap().len(), LIVE_KEEP_EVENTS);
        assert_eq!(s["counters"]["quiet"], 100);
        let newer = l.snapshot(195);
        assert_eq!(newer["events"].as_array().unwrap().len(), 5);
    }

    #[test]
    fn shrink_keeps_size_and_colours() {
        let (sw, sh) = (320usize, 180usize);
        let mut src = vec![0u8; sw * sh * 3];
        for i in 0..sw * sh {
            src[i * 3] = 200;
        }
        let out = shrink_rgb(&src, sw, sh, SHOT_W, SHOT_H);
        assert_eq!(out.len(), SHOT_W * SHOT_H * 3);
        assert!(out.chunks(3).all(|p| p[0] == 200 && p[1] == 0));
        assert_eq!(shrink_rgb(&[1, 2, 3], 320, 180, 4, 4), vec![0u8; 48], "a short buffer gives black, not a panic");
    }
}
