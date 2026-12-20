//! Stage `blocks` (docs/design.md §4 step 7, docs/methods.md): glue junk clips into blocks
//! of continuous time inside an epoch, by the policy of the epoch's role.
//!
//! Works on the numbers stored by `motion` (no video is read), so changing a threshold
//! here and rebuilding takes seconds. Only clips whose motion result is current for the
//! epoch (same method / parameters / zones / masks) take part; anything unanalysed breaks
//! a run. A block is a proposal: nothing happens to files until a human approves it.

use crate::analysis::{self, EpochInfo};
use crate::db;
use crate::detect::{self, DParams};
use crate::method::Method;
use rusqlite::{params, Connection};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};

pub const METHOD: &str = "b2";
/// Smallest motion trace worth counting as "this clip has motion outside the mask".
pub const TRACE: f32 = 0.001;

/// (id, label) of the reasons offered when a block is rejected.
pub const REJECT_REASONS: &[(&str, &str)] = &[
    ("people_animals", "там люди или звери"),
    ("memory", "ценные записи (семья, память)"),
    ("child", "в кадре ребёнок"),
    ("harsh", "методика слишком жёсткая"),
    ("unsure", "не уверен, нужен второй взгляд"),
    ("other", "другое"),
];

#[derive(Clone, Debug)]
pub struct BlockParams {
    /// A clip is static when the most active frame pair changes less than this share of the
    /// frame outside the mask: day / night (infrared is noisier).
    pub static_day: f32,
    pub static_night: f32,
    /// A clip is calm when its largest coherent moving region outside the mask is below this share of the frame.
    pub calm_day: f32,
    pub calm_night: f32,
    /// A gap between two clips longer than this ends a block.
    pub split_gap: i64,
    /// A block never spans more than this.
    pub max_span: i64,
    /// Proposals below this size are not shown (they are counted as "small stuff").
    pub min_bytes: i64,
    /// Time-lapse step for static blocks of roles that keep one.
    pub timelapse: i64,
    /// A coop block spans at most this many days (one best clip is kept for each day).
    pub coop_days: i64,
    /// Empty-room check of the nursery: the detector looks at one quiet clip per this many seconds.
    pub empty_step: i64,
}

impl Default for BlockParams {
    fn default() -> Self {
        Self { static_day: 0.003, static_night: 0.005, calm_day: 0.008, calm_night: 0.012, split_gap: 2 * 3600, max_span: 72 * 3600, min_bytes: 64 << 20, timelapse: 600, coop_days: 7, empty_step: 600 }
    }
}

impl BlockParams {
    pub fn text(&self) -> String {
        format!("{METHOD}|{self:?}")
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Policy {
    /// Long static stretches. `min_secs` = how long it must last; `timelapse` = keep 1 clip per step.
    Static { min_secs: i64, timelapse: bool },
    /// No coherent moving region outside the mask.
    Calm,
    /// One best clip per day stays.
    Coop,
    /// The whole epoch, one block.
    Whole,
}

/// The policy of an epoch: its role's, with the epoch's own minimum static stretch (stage M5).
pub fn policy_for(role: &str, m: &Method) -> Policy {
    match (policy(role), m.static_min()) {
        (Policy::Static { timelapse, .. }, Some(min_secs)) => Policy::Static { min_secs, timelapse },
        (p, _) => p,
    }
}

/// The policy of a role (docs/methods.md). Roles that have no method of their own follow "garden".
pub fn policy(role: &str) -> Policy {
    match role {
        "nursery" | "trap" => Policy::Static { min_secs: 30 * 60, timelapse: true },
        "room" => Policy::Static { min_secs: 10 * 60, timelapse: true },
        "blocked" => Policy::Static { min_secs: 0, timelapse: false },
        "coop" => Policy::Coop,
        "test" => Policy::Whole,
        _ => Policy::Calm,
    }
}

#[derive(Clone, Debug)]
struct MClip {
    path: String,
    ts: i64,
    size: i64,
    dur: i64,
    night: bool,
    m_out_max: f32,
    /// Blob used by the calm policy: inside the plausible zones when the epoch has them.
    blob: f32,
    /// Motion outside the mask was big enough for the detector to look at the clip.
    gated: bool,
    /// What the detector said (current model and parameters); `None` = not looked at.
    det: Option<Seen>,
}

#[derive(Clone, Debug, PartialEq)]
struct Seen {
    verdict: String,
    person_seen: bool,
}

impl MClip {
    /// A person or an animal was found moving in a plausible place: the clip stays.
    fn finding(&self) -> bool {
        self.det.as_ref().is_some_and(|d| d.verdict == "person" || d.verdict == "animal")
    }
    fn unsure(&self) -> bool {
        self.det.as_ref().is_some_and(|d| d.verdict == "unsure")
    }
    fn unchecked(&self) -> bool {
        self.gated && self.det.is_none()
    }
}

struct NewBlock {
    kind: &'static str,
    t0: i64,
    t1: i64,
    clips: Vec<(String, i64, i64, bool)>, // path, ts, size, keep
    reason: String,
    risk: &'static str,
    moving: i64,
    /// Junk clips the detector doubts / junk clips with motion the detector has not seen.
    unsure: i64,
    pending: i64,
}

fn is_static(c: &MClip, bp: &BlockParams) -> bool {
    c.m_out_max < if c.night { bp.static_night } else { bp.static_day }
}

fn is_calm(c: &MClip, bp: &BlockParams) -> bool {
    c.blob < if c.night { bp.calm_night } else { bp.calm_day }
}

/// Consecutive clips that satisfy `pred`, cut at long gaps and at `max_span`.
fn runs<'a>(clips: &'a [MClip], pred: &dyn Fn(&MClip) -> bool, gap: i64, max_span: i64) -> Vec<Vec<&'a MClip>> {
    let mut out: Vec<Vec<&MClip>> = Vec::new();
    let mut cur: Vec<&MClip> = Vec::new();
    for c in clips {
        let cut = cur.last().is_some_and(|p| c.ts - p.ts - p.dur > gap) || cur.first().is_some_and(|f| c.ts - f.ts > max_span);
        if !pred(c) || cut {
            if !cur.is_empty() {
                out.push(std::mem::take(&mut cur));
            }
        }
        if pred(c) {
            cur.push(c);
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

fn span_of(run: &[&MClip]) -> i64 {
    let (a, b) = (run.first().unwrap(), run.last().unwrap());
    b.ts + b.dur - a.ts
}

fn pct1(v: f32) -> String {
    format!("{:.1}", v * 100.0).replace('.', ",")
}
fn pct2(v: f32) -> String {
    format!("{:.2}", v * 100.0).replace('.', ",")
}

/// Blocks of one epoch from its analysed clips. Pure: no database access.
#[cfg(test)]
fn blocks_of(role: &str, clips: &[MClip], bp: &BlockParams, has_zones: bool) -> Vec<NewBlock> {
    blocks_with(role, policy(role), clips, bp, has_zones)
}

fn blocks_with(role: &str, pol: Policy, clips: &[MClip], bp: &BlockParams, has_zones: bool) -> Vec<NewBlock> {
    let mut out = Vec::new();
    let to_clip = |c: &MClip, keep: bool| (c.path.clone(), c.ts, c.size, keep);
    match pol {
        Policy::Static { min_secs, timelapse } => {
            // Nursery only: stretches where the detector confirmed an empty room go whole, without a time-lapse.
            let mut claimed: HashSet<&str> = HashSet::new();
            if role == "nursery" {
                let buckets = buckets_of(clips, bp.empty_step);
                let empty = |c: &MClip| is_static(c, bp) && empty_confirmed(c, &buckets, bp.empty_step);
                for run in runs(clips, &empty, bp.split_gap, bp.max_span) {
                    if span_of(&run) < min_secs {
                        continue;
                    }
                    let checked = run.iter().filter(|c| c.det.is_some()).count();
                    claimed.extend(run.iter().map(|c| c.path.as_str()));
                    let reason = format!(
                        "Пустая комната: YOLO проверил кадры-образцы ({} клипов, по одному на ≤ {} мин) и людей нет; кадр не меняется (< {} % днём / < {} % ночью). Таймлапс не оставляется",
                        checked, bp.empty_step / 60, pct2(bp.static_day), pct2(bp.static_night)
                    );
                    out.push(NewBlock { kind: "empty", t0: run[0].ts, t1: run.last().unwrap().ts, moving: run.iter().filter(|c| c.m_out_max >= TRACE).count() as i64, clips: run.iter().map(|c| to_clip(c, false)).collect(), reason, risk: "", unsure: 0, pending: 0 });
                }
            }
            for run in runs(clips, &|c| is_static(c, bp) && !c.finding() && !claimed.contains(c.path.as_str()), bp.split_gap, bp.max_span) {
                if span_of(&run) < min_secs {
                    continue;
                }
                let t_first = run[0].ts;
                let mut last_bucket = -1i64;
                let mut items = Vec::new();
                for c in &run {
                    let bucket = (c.ts - t_first) / bp.timelapse.max(1);
                    let keep = timelapse && bucket != last_bucket;
                    last_bucket = bucket;
                    items.push(to_clip(c, keep));
                }
                let min_text = if min_secs > 0 { format!("от {} мин подряд", min_secs / 60) } else { "(полка / закрыто: сразу)".to_string() };
                let tl = if timelapse { format!("; остаётся таймлапс — 1 клип на {} мин", bp.timelapse / 60) } else { String::new() };
                let reason = format!("Статика {min_text}: вне шумовой маски кадр меняется < {} % днём / < {} % ночью{tl}", pct2(bp.static_day), pct2(bp.static_night));
                out.push(NewBlock { kind: "static", t0: run[0].ts, t1: run.last().unwrap().ts, moving: run.iter().filter(|c| c.m_out_max >= TRACE).count() as i64, clips: items, reason, risk: "", unsure: 0, pending: 0 });
            }
        }
        Policy::Calm => {
            for run in runs(clips, &|c| is_calm(c, bp) && !c.finding(), bp.split_gap, bp.max_span) {
                let zone = if has_zones { " в зонах «ходят люди/звери»" } else { "" };
                let reason = format!("Нет движущегося пятна вне шумовой маски{zone}: крупнейшее < {} % кадра днём / < {} % ночью", pct1(bp.calm_day), pct1(bp.calm_night));
                out.push(NewBlock { kind: "calm", t0: run[0].ts, t1: run.last().unwrap().ts, moving: run.iter().filter(|c| c.m_out_max >= TRACE).count() as i64, clips: run.iter().map(|c| to_clip(c, false)).collect(), reason, risk: "", unsure: 0, pending: 0 });
            }
        }
        Policy::Coop => {
            // Days are grouped by whether the detector has seen every clip with motion: a block of checked
            // days is clean, a block with unseen clips keeps the "people / predators not checked" mark.
            let day = |c: &MClip| c.ts.div_euclid(86400);
            let unseen: HashSet<i64> = clips.iter().filter(|c| c.unchecked()).map(|c| day(c)).collect();
            let mut groups: Vec<Vec<&MClip>> = Vec::new();
            let mut cur: Vec<&MClip> = Vec::new();
            let mut cur_unseen = false;
            for c in clips {
                let u = unseen.contains(&day(c));
                let cut = cur.last().is_some_and(|p| u != cur_unseen || day(c) - day(p) > bp.coop_days || day(c) - day(cur[0]) >= bp.coop_days);
                if cut {
                    groups.push(std::mem::take(&mut cur));
                }
                cur_unseen = u;
                cur.push(c);
            }
            if !cur.is_empty() {
                groups.push(cur);
            }
            for run in groups {
                let mut best: HashMap<i64, usize> = HashMap::new();
                for (i, c) in run.iter().enumerate() {
                    let e = best.entry(day(c)).or_insert(i);
                    if c.m_out_max > run[*e].m_out_max {
                        *e = i;
                    }
                }
                let keepers: HashSet<usize> = best.values().copied().collect();
                let items: Vec<_> = run.iter().enumerate().map(|(i, c)| to_clip(c, keepers.contains(&i) || c.finding())).collect();
                let found = run.iter().filter(|c| c.finding()).count();
                let seen = run.iter().filter(|c| c.det.is_some()).count();
                let unseen_n = run.iter().filter(|c| c.unchecked()).count();
                let reason = if seen == 0 && unseen_n > 0 {
                    format!("Курятник: куры — фон, остаётся 1 самый активный клип в день ({} дн.); детектор людей и хищников ещё не запускался", keepers.len())
                } else {
                    format!("Курятник: куры — фон; остаются 1 самый активный клип в день ({} дн.) и клипы, где детектор нашёл человека или зверя ({})", keepers.len(), found)
                };
                out.push(NewBlock { kind: "coop", t0: run[0].ts, t1: run.last().unwrap().ts, moving: run.iter().filter(|c| c.m_out_max >= TRACE).count() as i64, clips: items, reason, risk: if unseen_n > 0 { "needs_detect" } else { "" }, unsure: 0, pending: 0 });
            }
        }
        Policy::Whole => {} // built from the file list, see `build`
    }
    let by_path: HashMap<&str, &MClip> = clips.iter().map(|c| (c.path.as_str(), c)).collect();
    for b in &mut out {
        for (path, _, _, keep) in &b.clips {
            if *keep {
                continue;
            }
            if let Some(c) = by_path.get(path.as_str()) {
                b.unsure += c.unsure() as i64;
                b.pending += c.unchecked() as i64;
            }
        }
    }
    out
}

/// bucket -> (clips the detector looked at, of them with a person-like box).
fn buckets_of(clips: &[MClip], step: i64) -> HashMap<i64, (u32, u32)> {
    let mut m: HashMap<i64, (u32, u32)> = HashMap::new();
    for c in clips {
        if let Some(d) = &c.det {
            let e = m.entry(c.ts.div_euclid(step.max(1))).or_default();
            e.0 += 1;
            e.1 += d.person_seen as u32;
        }
    }
    m
}

/// The room was shown to the detector (in this clip, or in a quiet clip of the same ten minutes)
/// and no person-like box was there at any confidence.
fn empty_confirmed(c: &MClip, buckets: &HashMap<i64, (u32, u32)>, step: i64) -> bool {
    match &c.det {
        Some(d) => !d.person_seen,
        None => buckets.get(&c.ts.div_euclid(step.max(1))).is_some_and(|b| b.0 > 0 && b.1 == 0),
    }
}

pub struct EpochStat {
    pub epoch: String,
    pub role: String,
    pub analysed: i64,
    pub stale: i64,
    pub blocks: usize,
    pub bytes: i64,
    pub clips: i64,
    pub small_bytes: i64,
    pub small_clips: i64,
    pub detected: i64,
    pub note: String,
}

fn decided_paths(conn: &Connection, camera_id: i64) -> rusqlite::Result<HashSet<String>> {
    let mut st = conn.prepare(
        "SELECT bc.path FROM block_clips bc JOIN blocks b ON b.id=bc.block_id WHERE bc.camera_id=?1 AND b.status IN ('rejected','quarantined','restored','purged')",
    )?;
    let v = st.query_map([camera_id], |r| r.get::<_, String>(0))?.collect::<Result<_, _>>();
    v
}

fn load_clips(conn: &Connection, e: &EpochInfo, hash: &str, det_hash: &str, excluded: &HashSet<String>) -> rusqlite::Result<Vec<MClip>> {
    let (t0, t1) = e.ts_range();
    let mut st = conn.prepare(
        "SELECT m.path, m.ts, m.size, m.dur, m.phase, m.m_out_max, m.blob_max, m.zblob_max, d.verdict, d.person_seen, d.hash FROM motion m
         JOIN files f ON f.camera_id=m.camera_id AND f.path=m.path AND f.missing=0
         LEFT JOIN detect d ON d.camera_id=m.camera_id AND d.path=m.path AND d.state=1
         WHERE m.camera_id=?1 AND m.ts>=?2 AND m.ts<?3 AND m.hash=?4 AND m.state=1 ORDER BY m.ts",
    )?;
    let gate = DParams::default().gate;
    let rows = st.query_map(params![e.camera_id, t0, t1, hash], |r| {
        let blob: f64 = r.get(6)?;
        let zblob: Option<f64> = r.get(7)?;
        Ok(MClip {
            path: r.get(0)?,
            ts: r.get(1)?,
            size: r.get(2)?,
            dur: r.get::<_, Option<f64>>(3)?.unwrap_or(60.0) as i64,
            night: r.get::<_, Option<i64>>(4)?.unwrap_or(0) == 1,
            m_out_max: r.get::<_, Option<f64>>(5)?.unwrap_or(0.0) as f32,
            blob: zblob.unwrap_or(blob) as f32,
            gated: r.get::<_, Option<f64>>(5)?.unwrap_or(0.0) as f32 >= gate,
            det: {
                // A result computed under other thresholds counts only when it found someone: a person or an
                // animal found earlier is never proposed as junk while the detector has not looked again.
                let current = r.get::<_, Option<String>>(10)?.as_deref() == Some(det_hash);
                r.get::<_, Option<String>>(8)?
                    .filter(|v| current || v == "person" || v == "animal")
                    .map(|verdict| Seen { verdict, person_seen: r.get::<_, i64>(9).unwrap_or(0) == 1 })
            },
        })
    })?;
    let mut out = Vec::new();
    for r in rows {
        let c = r?;
        if !excluded.contains(&c.path) {
            out.push(c);
        }
    }
    Ok(out)
}

fn insert_block(tx: &Connection, e: &EpochInfo, b: &NewBlock, params_text: &str) -> rusqlite::Result<(i64, i64)> {
    let junk: Vec<_> = b.clips.iter().filter(|c| !c.3).collect();
    let keep: Vec<_> = b.clips.iter().filter(|c| c.3).collect();
    let bytes: i64 = junk.iter().map(|c| c.2).sum();
    tx.execute(
        "INSERT INTO blocks(camera_id,epoch_id,role,kind,t0,t1,clips,bytes,keep_clips,keep_bytes,moving,reason,risk,status,params,method,created,unsure,pending_detect,mver)
         VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,'new',?14,?15,?16,?17,?18,?19)",
        params![e.camera_id, e.id, e.role, b.kind, b.t0, b.t1, junk.len() as i64, bytes, keep.len() as i64, keep.iter().map(|c| c.2).sum::<i64>(), b.moving, b.reason, b.risk, params_text, METHOD, db::now(), b.unsure, b.pending, e.mver],
    )?;
    let id = tx.last_insert_rowid();
    let mut st = tx.prepare_cached("INSERT INTO block_clips(block_id,camera_id,path,ts,size,keep,marked) VALUES(?1,?2,?3,?4,?5,?6,0)")?;
    for c in &b.clips {
        st.execute(params![id, e.camera_id, c.0, c.1, c.2, c.3 as i64])?;
    }
    Ok((id, bytes))
}

/// Rebuilds the proposals of the given cameras (all when `None`). Blocks the user already
/// decided on stay as they are and their clips are never proposed again.
pub fn build(conn: &mut Connection, only_cameras: Option<&[i64]>) -> Result<Value, String> {
    let e2s = |x: rusqlite::Error| x.to_string();
    let min_bytes = BlockParams::default().min_bytes;
    let epochs: Vec<EpochInfo> = analysis::role_epochs(conn, None).map_err(e2s)?.into_iter().filter(|e| only_cameras.is_none_or(|c| c.contains(&e.camera_id))).collect();
    let mut cam_ids: Vec<i64> = epochs.iter().map(|e| e.camera_id).collect();
    cam_ids.sort_unstable();
    cam_ids.dedup();

    let mut stats: Vec<EpochStat> = Vec::new();
    for cam in &cam_ids {
        let tx = conn.transaction().map_err(e2s)?;
        tx.execute("DELETE FROM block_clips WHERE block_id IN (SELECT id FROM blocks WHERE camera_id=?1 AND status IN ('new','later'))", [cam]).map_err(e2s)?;
        tx.execute("DELETE FROM blocks WHERE camera_id=?1 AND status IN ('new','later')", [cam]).map_err(e2s)?;
        let excluded = decided_paths(&tx, *cam).map_err(e2s)?;
        for e in epochs.iter().filter(|e| e.camera_id == *cam) {
            let bp = e.method.bp();
            let dp = e.method.dp();
            let ptxt = db::fnv_hex(&[bp.text().as_bytes(), dp.text().as_bytes(), e.method.text().as_bytes()]);
            let mut st = EpochStat { epoch: e.label(), role: e.role.clone(), analysed: 0, stale: 0, blocks: 0, bytes: 0, clips: 0, small_bytes: 0, small_clips: 0, detected: 0, note: String::new() };
            let (t0, t1) = e.ts_range();
            let blocks: Vec<NewBlock> = if policy(&e.role) == Policy::Whole {
                let mut q = tx.prepare("SELECT path,ts,size FROM files WHERE camera_id=?1 AND missing=0 AND ts>=?2 AND ts<?3 ORDER BY ts").map_err(e2s)?;
                let rows: Vec<(String, i64, i64, bool)> = q
                    .query_map(params![e.camera_id, t0, t1], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, false)))
                    .map_err(e2s)?
                    .collect::<Result<_, _>>()
                    .map_err(e2s)?;
                let rows: Vec<_> = rows.into_iter().filter(|r| !excluded.contains(&r.0)).collect();
                st.analysed = rows.len() as i64;
                if rows.is_empty() {
                    Vec::new()
                } else {
                    let (a, b) = (rows[0].1, rows[rows.len() - 1].1);
                    vec![NewBlock { kind: "whole", t0: a, t1: b, clips: rows, reason: "Роль «Тест»: вся эпоха одним блоком — посмотрите сетку кадров и решите".into(), risk: "", moving: 0, unsure: 0, pending: 0 }]
                }
            } else {
                let hash = analysis::current_hash(&tx, &e.method.mp(), e).map_err(e2s)?;
                st.stale = tx.query_row("SELECT count(*) FROM motion WHERE camera_id=?1 AND ts>=?2 AND ts<?3 AND hash<>?4", params![e.camera_id, t0, t1, hash], |r| r.get(0)).map_err(e2s)?;
                // Detector results count only for the current model and parameters.
                let det_hash = db::kv_get(&tx, "detect_model_id").map(|m| detect::hash_for(&m, &dp, &hash)).unwrap_or_default();
                let clips = load_clips(&tx, e, &hash, &det_hash, &excluded).map_err(e2s)?;
                st.analysed = clips.len() as i64;
                st.detected = clips.iter().filter(|c| c.det.is_some()).count() as i64;
                if clips.is_empty() {
                    st.note = if st.stale > 0 { "результаты движения устарели (изменились маски, зоны или параметры): пересчитайте этап «Движение»".into() } else { "клипы ещё не проанализированы: этапы «Профиль» и «Движение»".into() };
                }
                let zones = e.zones.contains("plausible");
                let mut v = blocks_with(&e.role, policy_for(&e.role, &e.method), &clips, &bp, zones);
                if e.method.broken() {
                    v.extend(broken_block(&tx, e, &excluded).map_err(e2s)?);
                }
                v
            };
            for b in blocks {
                let junk_bytes: i64 = b.clips.iter().filter(|c| !c.3).map(|c| c.2).sum();
                let junk_clips = b.clips.iter().filter(|c| !c.3).count() as i64;
                if junk_clips == 0 || (junk_bytes < min_bytes && b.kind != "broken") {
                    st.small_bytes += junk_bytes;
                    st.small_clips += junk_clips;
                    continue;
                }
                let (_, bytes) = insert_block(&tx, e, &b, &ptxt).map_err(e2s)?;
                st.blocks += 1;
                st.bytes += bytes;
                st.clips += junk_clips;
            }
            stats.push(st);
        }
        tx.commit().map_err(e2s)?;
    }
    Ok(json!({
        "method": METHOD, "min_bytes": min_bytes,
        "epochs": stats.iter().map(|s| json!({ "epoch": s.epoch, "role": s.role, "analysed": s.analysed, "stale": s.stale, "blocks": s.blocks, "bytes": s.bytes, "clips": s.clips, "small_bytes": s.small_bytes, "small_clips": s.small_clips, "detected": s.detected, "note": s.note })).collect::<Vec<_>>(),
        "blocks": stats.iter().map(|s| s.blocks).sum::<usize>(), "bytes": stats.iter().map(|s| s.bytes).sum::<i64>(), "clips": stats.iter().map(|s| s.clips).sum::<i64>(),
    }))
}

// ---------------------------------------------------------------- screens

fn block_json(r: &rusqlite::Row) -> rusqlite::Result<Value> {
    Ok(json!({
        "id": r.get::<_, i64>(0)?, "camera_id": r.get::<_, i64>(1)?, "camera": r.get::<_, String>(2)?, "epoch_id": r.get::<_, i64>(3)?,
        "epoch": r.get::<_, Option<String>>(4)?, "role": r.get::<_, String>(5)?, "kind": r.get::<_, String>(6)?,
        "t0": r.get::<_, i64>(7)?, "t1": r.get::<_, i64>(8)?, "clips": r.get::<_, i64>(9)?, "bytes": r.get::<_, i64>(10)?,
        "keep_clips": r.get::<_, i64>(11)?, "keep_bytes": r.get::<_, i64>(12)?, "moving": r.get::<_, i64>(13)?, "reason": r.get::<_, String>(14)?,
        "risk": r.get::<_, String>(15)?, "status": r.get::<_, String>(16)?, "batch_id": r.get::<_, Option<i64>>(17)?,
        "unsure": r.get::<_, i64>(18)?, "pending_detect": r.get::<_, i64>(19)?,
        "dur": r.get::<_, i64>(8)? - r.get::<_, i64>(7)?,
    }))
}

const BLOCK_COLS: &str = "b.id,b.camera_id,c.name,b.epoch_id,e.name,b.role,b.kind,b.t0,b.t1,b.clips,b.bytes,b.keep_clips,b.keep_bytes,b.moving,b.reason,b.risk,b.status,b.batch_id,b.unsure,b.pending_detect";
const BLOCK_FROM: &str = "FROM blocks b JOIN cameras c ON c.id=b.camera_id LEFT JOIN epochs e ON e.id=b.epoch_id";

/// Proposals still waiting for a decision, heaviest first.
pub fn list(conn: &Connection, camera_id: Option<i64>, statuses: &[&str], limit: usize) -> rusqlite::Result<Vec<Value>> {
    let st_list = statuses.iter().map(|s| format!("'{}'", s.replace('\'', ""))).collect::<Vec<_>>().join(",");
    let sql = format!("SELECT {BLOCK_COLS} {BLOCK_FROM} WHERE b.status IN ({st_list}) AND (?1 IS NULL OR b.camera_id=?1) ORDER BY b.bytes DESC, b.id LIMIT ?2");
    let mut st = conn.prepare(&sql)?;
    let v = st.query_map(params![camera_id, limit as i64], block_json)?.collect::<Result<_, _>>();
    v
}

/// Numbers for the overview: what is proposed, what is decided.
pub fn summary(conn: &Connection) -> rusqlite::Result<Value> {
    let q = |sql: &str| -> rusqlite::Result<(i64, i64, i64)> { conn.query_row(sql, [], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))) };
    let (nb, nc, nbytes) = q("SELECT count(*), coalesce(sum(clips),0), coalesce(sum(bytes),0) FROM blocks WHERE status IN ('new','later')")?;
    let (qb, qc, qbytes) = q("SELECT count(*), coalesce(sum(moved),0), coalesce(sum(moved_bytes),0) FROM quarantine_batches WHERE state IN ('done','restoring')")?;
    let (pb, pc, pbytes) = q("SELECT count(*), coalesce(sum(moved),0), coalesce(sum(moved_bytes),0) FROM quarantine_batches WHERE state='purged'")?;
    let (rb, rc, rbytes) = q("SELECT count(*), coalesce(sum(clips),0), coalesce(sum(bytes),0) FROM blocks WHERE status='rejected'")?;
    let per_cam: Vec<Value> = conn
        .prepare("SELECT b.camera_id, c.name, count(*), sum(b.clips), sum(b.bytes) FROM blocks b JOIN cameras c ON c.id=b.camera_id WHERE b.status IN ('new','later') GROUP BY b.camera_id")?
        .query_map([], |r| Ok(json!({ "camera_id": r.get::<_, i64>(0)?, "camera": r.get::<_, String>(1)?, "blocks": r.get::<_, i64>(2)?, "clips": r.get::<_, i64>(3)?, "bytes": r.get::<_, i64>(4)? })))?
        .collect::<Result<_, _>>()?;
    let decisions: i64 = conn.query_row("SELECT count(*) FROM decisions", [], |r| r.get(0))?;
    // Findings of the detector (people in the family rooms are not counted: they are expected there).
    let (people, animals, unsure, checked): (i64, i64, i64, i64) = conn.query_row(
        "SELECT coalesce(sum(d.verdict='person' AND coalesce(e.role,'') NOT IN ('nursery','room')),0), coalesce(sum(d.verdict='animal'),0), coalesce(sum(d.verdict='unsure'),0), count(*)
         FROM detect d LEFT JOIN epochs e ON e.id=d.epoch_id WHERE d.state=1",
        [],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
    )?;
    Ok(json!({
        "findings": { "people": people, "animals": animals, "unsure": unsure, "checked": checked },
        "proposed": { "blocks": nb, "clips": nc, "bytes": nbytes },
        "quarantine": { "batches": qb, "clips": qc, "bytes": qbytes },
        "purged": { "batches": pb, "clips": pc, "bytes": pbytes },
        "rejected": { "blocks": rb, "clips": rc, "bytes": rbytes },
        "cameras": per_cam, "decisions": decisions,
    }))
}

fn b64(data: &[u8]) -> String {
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

const CLIP_COLS: &str = "bc.path,bc.ts,bc.size,bc.keep,bc.marked,m.state,m.phase,m.m_out_max,m.blob_max,m.zblob_max,m.peak,m.flashes,m.map,m.dur,d.verdict,d.cls,d.conf,d.t,d.x0,d.y0,d.x1,d.y1,d.prio,d.flags,d.person_seen,d.src,d.ai_note,d.yolo";
const CLIP_FROM: &str = "FROM block_clips bc LEFT JOIN motion m ON m.camera_id=bc.camera_id AND m.path=bc.path LEFT JOIN detect d ON d.camera_id=bc.camera_id AND d.path=bc.path AND d.state=1";

/// What the detector said about a clip (columns 14..=27 of `CLIP_COLS`), with what an AI or the
/// user laid over it; null when the detector has not looked.
fn det_json(r: &rusqlite::Row) -> rusqlite::Result<Value> {
    let Some(verdict) = r.get::<_, Option<String>>(14)? else { return Ok(Value::Null) };
    let cls: Option<String> = r.get(15)?;
    let flags: String = r.get::<_, Option<String>>(23)?.unwrap_or_default();
    let b = (r.get::<_, Option<f64>>(18)?, r.get::<_, Option<f64>>(19)?, r.get::<_, Option<f64>>(20)?, r.get::<_, Option<f64>>(21)?);
    Ok(json!({
        "verdict": verdict, "cls": cls.clone(), "cls_ru": cls.as_deref().map(crate::ai::cls_ru), "conf": r.get::<_, Option<f64>>(16)?, "t": r.get::<_, Option<f64>>(17)?,
        "box": match b { (Some(a), Some(b), Some(c), Some(d)) => json!([a, b, c, d]), _ => Value::Null },
        "prio": r.get::<_, Option<i64>>(22)?, "flags": crate::findings::flag_text(&flags), "person_seen": r.get::<_, Option<i64>>(24)?.unwrap_or(0) == 1,
        "src": r.get::<_, Option<String>>(25)?.unwrap_or_else(|| "yolo".into()), "ai_note": r.get::<_, Option<String>>(26)?,
        "yolo": r.get::<_, Option<String>>(27)?.and_then(|y| serde_json::from_str::<Value>(&y).ok()).map(|y| { let c = y["cls"].as_str().map(crate::ai::cls_ru); json!({ "verdict": y["verdict"], "cls_ru": c, "conf": y["conf"] }) }),
    }))
}

fn clip_json(r: &rusqlite::Row) -> rusqlite::Result<Value> {
    let map: Option<Vec<u8>> = r.get(12)?;
    Ok(json!({
        "p": r.get::<_, String>(0)?, "ts": r.get::<_, i64>(1)?, "size": r.get::<_, i64>(2)?, "keep": r.get::<_, i64>(3)? == 1, "marked": r.get::<_, i64>(4)? == 1,
        "analysed": r.get::<_, Option<i64>>(5)?.is_some(), "night": r.get::<_, Option<i64>>(6)?.map(|v| v == 1),
        "m": r.get::<_, Option<f64>>(7)?, "blob": r.get::<_, Option<f64>>(8)?, "zblob": r.get::<_, Option<f64>>(9)?,
        "peak": r.get::<_, Option<f64>>(10)?, "flashes": r.get::<_, Option<i64>>(11)?, "map": map.map(|m| b64(&m)), "dur": r.get::<_, Option<f64>>(13)?,
        "det": det_json(r)?,
    }))
}

fn clips_where(conn: &Connection, block_id: i64, filter: &str, order: &str, limit: usize) -> rusqlite::Result<Vec<Value>> {
    let sql = format!(
        "SELECT {CLIP_COLS} {CLIP_FROM} WHERE bc.block_id=?1 AND {filter} ORDER BY {order} LIMIT ?2"
    );
    let mut st = conn.prepare(&sql)?;
    let v = st.query_map(params![block_id, limit as i64], clip_json)?.collect::<Result<_, _>>();
    v
}

/// The block screen: summary, numbers, suspicious clips, an even grid over the block.
pub fn detail(conn: &Connection, id: i64, grid_n: usize) -> rusqlite::Result<Option<Value>> {
    let sql = format!("SELECT {BLOCK_COLS} {BLOCK_FROM} WHERE b.id=?1");
    let Some(block) = conn.query_row(&sql, [id], block_json).ok() else { return Ok(None) };
    let cam = block["camera_id"].as_i64().unwrap_or(0);
    // Evenly spread picks over the clips that would be deleted.
    let mut st = conn.prepare("SELECT path FROM block_clips WHERE block_id=?1 AND keep=0 ORDER BY ts")?;
    let all: Vec<String> = st.query_map([id], |r| r.get(0))?.collect::<Result<_, _>>()?;
    let n = all.len();
    let k = n.min(grid_n);
    let picks: Vec<&String> = (0..k).map(|i| &all[i * n / k.max(1)]).collect();
    let mut grid = Vec::new();
    {
        let mut q = conn.prepare(&format!("SELECT {CLIP_COLS} {CLIP_FROM} WHERE bc.block_id=?1 AND bc.path=?2"))?;
        for path in picks {
            if let Ok(v) = q.query_row(params![id, path], clip_json) {
                grid.push(v);
            }
        }
    }
    let suspects = clips_where(conn, id, "bc.keep=0 AND m.m_out_max IS NOT NULL", "m.m_out_max DESC, m.blob_max DESC", 12)?;
    let marked = clips_where(conn, id, "bc.marked=1", "bc.ts", 200)?;
    let findings = clips_where(conn, id, "bc.keep=0 AND d.verdict IN ('person','animal')", "d.prio, d.conf DESC, bc.ts", 48)?;
    let unsure_clips = clips_where(conn, id, "bc.keep=0 AND d.verdict='unsure'", "d.prio, d.conf DESC, bc.ts", 24)?;
    // Doubtful clips an AI (or the user) found empty or only birds: shown so the call can be checked.
    let ai_cleared = clips_where(conn, id, "bc.keep=0 AND d.src<>'yolo' AND d.verdict IN ('none','bird')", "bc.ts", 24)?;
    let dsum: (i64, i64, i64, i64, i64, i64) = conn.query_row(
        "SELECT count(*), coalesce(sum(m.m_out_max>=?2),0), coalesce(sum(m.m_out_max>=?2 AND d.id IS NOT NULL),0), coalesce(sum(d.id IS NOT NULL AND d.mode=1),0),
                coalesce(sum(d.verdict IN ('person','animal')),0), coalesce(sum(d.verdict='unsure'),0)
         FROM block_clips bc LEFT JOIN motion m ON m.camera_id=bc.camera_id AND m.path=bc.path LEFT JOIN detect d ON d.camera_id=bc.camera_id AND d.path=bc.path AND d.state=1
         WHERE bc.block_id=?1 AND bc.keep=0",
        params![id, DParams::default().gate as f64],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)),
    )?;
    let keepers = clips_where(conn, id, "bc.keep=1", "bc.ts", 8)?;
    // Distribution of the motion measure over the junk clips.
    let mut st = conn.prepare("SELECT m.m_out_max, m.blob_max, m.phase, m.flashes FROM block_clips bc JOIN motion m ON m.camera_id=bc.camera_id AND m.path=bc.path WHERE bc.block_id=?1 AND bc.keep=0")?;
    let rows: Vec<(f64, f64, i64, i64)> = st
        .query_map([id], |r| Ok((r.get::<_, Option<f64>>(0)?.unwrap_or(0.0), r.get::<_, Option<f64>>(1)?.unwrap_or(0.0), r.get::<_, Option<i64>>(2)?.unwrap_or(0), r.get::<_, Option<i64>>(3)?.unwrap_or(0))))?
        .collect::<Result<_, _>>()?;
    let mut ms: Vec<f64> = rows.iter().map(|r| r.0).collect();
    ms.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let q = |f: f64| ms.get(((ms.len().max(1) - 1) as f64 * f).round() as usize).copied();
    let (marked_n, marked_bytes): (i64, i64) = conn.query_row("SELECT count(*), coalesce(sum(size),0) FROM block_clips WHERE block_id=?1 AND marked=1 AND keep=0", [id], |r| Ok((r.get(0)?, r.get(1)?)))?;
    let next: Option<i64> = conn
        .query_row("SELECT id FROM blocks WHERE camera_id=?1 AND status='new' AND id<>?2 ORDER BY bytes DESC, id LIMIT 1", params![cam, id], |r| r.get(0))
        .ok();
    let epoch_zones: Option<String> = conn.query_row("SELECT zones FROM epochs WHERE id=?1", [block["epoch_id"].as_i64().unwrap_or(0)], |r| r.get(0)).ok();
    let bp = crate::method::load(conn, block["epoch_id"].as_i64().unwrap_or(0)).map(|m| m.0.bp()).unwrap_or_default();
    Ok(Some(json!({
        "block": block,
        "stats": {
            "analysed": rows.len(), "median": q(0.5), "p95": q(0.95), "max": ms.last(),
            "blob_max": rows.iter().map(|r| r.1).fold(0.0, f64::max),
            "night": rows.iter().filter(|r| r.2 == 1).count(), "flashes": rows.iter().map(|r| r.3).sum::<i64>(),
            "marked": marked_n, "marked_bytes": marked_bytes,
        },
        "thresholds": { "static_day": bp.static_day, "static_night": bp.static_night, "calm_day": bp.calm_day, "calm_night": bp.calm_night, "trace": TRACE, "timelapse": bp.timelapse, "min_bytes": bp.min_bytes },
        "detect": { "clips": dsum.0, "gated": dsum.1, "checked": dsum.2, "samples": dsum.3, "findings": dsum.4, "unsure": dsum.5, "gate": DParams::default().gate },
        "findings": findings, "unsure_clips": unsure_clips, "ai_cleared": ai_cleared,
        "suspects": suspects, "grid": grid, "marked": marked, "keepers": keepers, "next_id": next,
        "has_zones": epoch_zones.map(|z| z.contains("plausible")).unwrap_or(false),
        "reasons": REJECT_REASONS.iter().map(|r| json!({ "id": r.0, "label": r.1 })).collect::<Vec<_>>(),
    })))
}

pub fn mark(conn: &Connection, block_id: i64, path: &str, on: bool) -> Result<(), String> {
    let n = conn.execute("UPDATE block_clips SET marked=?3 WHERE block_id=?1 AND path=?2 AND keep=0", params![block_id, path, on as i64]).map_err(|e| e.to_string())?;
    if n == 0 {
        return Err("клип не из этого блока".into());
    }
    Ok(())
}

/// Marks every clip of the block in which the detector found a person or an animal as "keep it".
pub fn mark_findings(conn: &Connection, block_id: i64) -> Result<i64, String> {
    let n = conn
        .execute(
            "UPDATE block_clips SET marked=1 WHERE block_id=?1 AND keep=0 AND EXISTS
               (SELECT 1 FROM detect d WHERE d.camera_id=block_clips.camera_id AND d.path=block_clips.path AND d.state=1 AND d.verdict IN ('person','animal'))",
            [block_id],
        )
        .map_err(|e| e.to_string())?;
    Ok(n as i64)
}

/// Reject / postpone: database only, nothing on the share changes.
pub fn decide_soft(conn: &Connection, block_id: i64, action: &str, reason: &str) -> Result<(), String> {
    let (cam, epoch, status, clips, bytes): (i64, i64, String, i64, i64) = conn
        .query_row("SELECT camera_id,epoch_id,status,clips,bytes FROM blocks WHERE id=?1", [block_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)))
        .map_err(|_| "блок не найден".to_string())?;
    if status != "new" && status != "later" {
        return Err("По этому блоку решение уже принято".into());
    }
    let new_status = match action {
        "reject" => "rejected",
        "later" => "later",
        _ => return Err("неизвестное действие".into()),
    };
    if action == "reject" && !REJECT_REASONS.iter().any(|r| r.0 == reason) {
        return Err("Укажите причину из списка".into());
    }
    let marked: i64 = conn.query_row("SELECT count(*) FROM block_clips WHERE block_id=?1 AND marked=1", [block_id], |r| r.get(0)).map_err(|e| e.to_string())?;
    let features = features_json(conn, block_id).map_err(|e| e.to_string())?;
    conn.execute("UPDATE blocks SET status=?2, decided=?3 WHERE id=?1", params![block_id, new_status, db::now()]).map_err(|e| e.to_string())?;
    conn.execute(
        "INSERT INTO decisions(block_id,camera_id,epoch_id,action,reason,marked,clips,bytes,features,at,mver,dry) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,0)",
        params![block_id, cam, epoch, action, reason, marked, clips, bytes, features, db::now(), block_mver(conn, block_id)],
    )
    .map_err(|e| e.to_string())?;
    Ok(())
}

/// Version of the epoch's method under which the block was proposed.
pub fn block_mver(conn: &Connection, block_id: i64) -> i64 {
    conn.query_row("SELECT coalesce(mver,0) FROM blocks WHERE id=?1", [block_id], |r| r.get(0)).unwrap_or(0)
}

/// Clips ffmpeg could not read (motion state 2): one block for a manual decision (questions.md №42).
fn broken_block(conn: &Connection, e: &EpochInfo, excluded: &HashSet<String>) -> rusqlite::Result<Option<NewBlock>> {
    let (t0, t1) = e.ts_range();
    let mut st = conn.prepare(
        "SELECT m.path, m.ts, f.size FROM motion m JOIN files f ON f.camera_id=m.camera_id AND f.path=m.path AND f.missing=0
         WHERE m.camera_id=?1 AND m.ts>=?2 AND m.ts<?3 AND m.state=2 ORDER BY m.ts",
    )?;
    let rows: Vec<(String, i64, i64, bool)> = st
        .query_map(params![e.camera_id, t0, t1], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, false)))?
        .collect::<Result<Vec<_>, _>>()?
        .into_iter()
        .filter(|r| !excluded.contains(&r.0))
        .collect();
    if rows.is_empty() {
        return Ok(None);
    }
    let (a, b) = (rows[0].1, rows[rows.len() - 1].1);
    Ok(Some(NewBlock {
        kind: "broken",
        t0: a,
        t1: b,
        clips: rows,
        reason: "Битые файлы: ffmpeg не смог их прочитать, даже когда заголовок поправлен (обрыв записи, нулевой размер). Посмотреть нечего — решите вручную: удалить или оставить".into(),
        risk: "",
        moving: 0,
        unsure: 0,
        pending: 0,
    }))
}

// ---------------------------------------------------------------- forecasts (stage M5)

/// One block of a simulated build.
#[derive(Clone, Debug)]
pub struct SimBlock {
    pub kind: &'static str,
    pub t0: i64,
    pub t1: i64,
    pub clips: i64,
    pub bytes: i64,
}

/// What `build` would propose for one epoch under a method, without writing anything.
#[derive(Clone, Debug, Default)]
pub struct Sim {
    /// Junk clips of the shown blocks: path -> size.
    pub junk: HashMap<String, i64>,
    pub blocks: Vec<SimBlock>,
    /// Clips the detector (with the AI and the user over it) calls person / animal.
    pub findings: i64,
    /// Motion results exist under this method (a mask change needs the motion stage first).
    pub ready: bool,
}

/// Effective detector verdicts of an epoch under a method: from the stored results when the
/// judging thresholds are the epoch's current ones, otherwise re-judged from stored boxes;
/// AI answers and the user's word are laid over as `ai::apply_effective` would.
pub fn sim_verdicts(conn: &Connection, e: &EpochInfo, m: &Method, motion_hash: &str) -> rusqlite::Result<HashMap<String, (String, bool)>> {
    let Some(model) = db::kv_get(conn, "detect_model_id") else { return Ok(HashMap::new()) };
    let dp = m.dp();
    let base: HashMap<String, (String, bool, String)> = if dp.text() == e.method.dp().text() {
        let h = detect::hash_for(&model, &dp, motion_hash);
        let (t0, t1) = e.ts_range();
        let mut st = conn.prepare("SELECT path, coalesce(json_extract(yolo,'$.verdict'), verdict), person_seen, hash FROM detect WHERE camera_id=?1 AND ts>=?2 AND ts<?3 AND hash=?4 AND state=1")?;
        let v = st
            .query_map(params![e.camera_id, t0, t1, h], |r| Ok((r.get::<_, String>(0)?, (r.get::<_, String>(1)?, r.get::<_, i64>(2)? == 1, r.get::<_, String>(3)?))))?
            .collect::<Result<_, _>>()?;
        v
    } else {
        detect::simulate_verdicts(conn, e, &model, motion_hash, &dp)?
    };
    let answers = crate::ai::epoch_answers(conn, e.id)?;
    Ok(base.into_iter().map(|(p, (v, seen, h))| { let ev = crate::ai::effective_verdict(&v, &e.role, &h, answers.get(&p), m); (p, (ev, seen)) }).collect())
}

/// Simulated build of one epoch under `m` (all clips, decided ones included: forecasts compare two simulations).
pub fn simulate(conn: &Connection, e: &EpochInfo, m: &Method) -> rusqlite::Result<Sim> {
    let mut out = Sim::default();
    let bp = m.bp();
    let none = HashSet::new();
    let blocks: Vec<NewBlock> = if policy(&e.role) == Policy::Whole {
        out.ready = true;
        return Ok(out);
    } else {
        let hash = analysis::current_hash(conn, &m.mp(), e)?;
        let mut clips = load_clips(conn, e, &hash, "", &none)?;
        out.ready = !clips.is_empty();
        let verdicts = sim_verdicts(conn, e, m, &hash)?;
        for c in clips.iter_mut() {
            c.det = verdicts.get(&c.path).map(|(v, seen)| Seen { verdict: v.clone(), person_seen: *seen });
        }
        out.findings = clips.iter().filter(|c| c.finding()).count() as i64;
        let mut v = blocks_with(&e.role, policy_for(&e.role, m), &clips, &bp, e.zones.contains("plausible"));
        if m.broken() {
            v.extend(broken_block(conn, e, &none)?);
        }
        v
    };
    for b in blocks {
        let junk: Vec<_> = b.clips.iter().filter(|c| !c.3).collect();
        let bytes: i64 = junk.iter().map(|c| c.2).sum();
        if junk.is_empty() || (bytes < bp.min_bytes && b.kind != "broken") {
            continue;
        }
        out.junk.extend(junk.iter().map(|c| (c.0.clone(), c.2)));
        out.blocks.push(SimBlock { kind: b.kind, t0: b.t0, t1: b.t1, clips: junk.len() as i64, bytes });
    }
    Ok(out)
}

/// Numbers of the block at decision time: what stage M5 will learn from.
pub fn features_json(conn: &Connection, block_id: i64) -> rusqlite::Result<String> {
    let (role, kind, t0, t1, clips, moving, method): (String, String, i64, i64, i64, i64, String) = conn.query_row(
        "SELECT role,kind,t0,t1,clips,moving,method FROM blocks WHERE id=?1",
        [block_id],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?)),
    )?;
    let (mmax, blob, night): (Option<f64>, Option<f64>, Option<f64>) = conn.query_row(
        "SELECT max(m.m_out_max), max(m.blob_max), avg(m.phase) FROM block_clips bc JOIN motion m ON m.camera_id=bc.camera_id AND m.path=bc.path WHERE bc.block_id=?1 AND bc.keep=0",
        [block_id],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )?;
    // The clips the user kept back: after a rebuild the block's clip list is gone, the decision keeps them.
    let mut st = conn.prepare("SELECT path FROM block_clips WHERE block_id=?1 AND marked=1 AND keep=0 ORDER BY ts LIMIT 2000")?;
    let marked: Vec<String> = st.query_map([block_id], |r| r.get(0))?.collect::<Result<_, _>>()?;
    Ok(json!({ "role": role, "kind": kind, "t0": t0, "t1": t1, "clips": clips, "moving": moving, "method": method, "m_out_max": mmax, "blob_max": blob, "night_share": night, "marked_paths": marked, "mver": block_mver(conn, block_id) }).to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn clip(i: i64, m: f32, blob: f32, night: bool) -> MClip {
        MClip { path: format!("c{i}.mp4"), ts: 1_000_000 + i * 60, size: 5 << 20, dur: 60, night, m_out_max: m, blob, gated: m >= TRACE, det: None }
    }

    fn series(spec: &[(f32, f32)]) -> Vec<MClip> {
        spec.iter().enumerate().map(|(i, (m, b))| clip(i as i64, *m, *b, false)).collect()
    }

    #[test]
    fn nursery_needs_half_an_hour_of_static_and_keeps_a_timelapse() {
        let bp = BlockParams::default();
        let mut spec = vec![(0.0005, 0.0); 25]; // 25 min static: too short
        spec.push((0.05, 0.05)); // someone walks in
        spec.extend(vec![(0.0005, 0.0); 100]); // 100 min static
        let clips = series(&spec);
        let b = blocks_of("nursery", &clips, &bp, false);
        assert_eq!(b.len(), 1, "the 25-minute stretch is not a block");
        let b = &b[0];
        assert_eq!(b.clips.len(), 100);
        let keep = b.clips.iter().filter(|c| c.3).count();
        assert!((10..=11).contains(&keep), "one clip per 10 minutes: {keep}");
        assert!(b.clips[0].3, "the first clip of the stretch stays");
        assert_eq!(b.risk, "");
    }

    #[test]
    fn blocked_camera_deletes_static_at_once_without_timelapse() {
        let bp = BlockParams::default();
        let clips = series(&[(0.0, 0.0), (0.0, 0.0), (0.02, 0.02), (0.0, 0.0)]);
        let b = blocks_of("blocked", &clips, &bp, false);
        assert_eq!(b.len(), 2);
        assert!(b.iter().all(|x| x.clips.iter().all(|c| !c.3)));
    }

    #[test]
    fn a_gap_in_recording_ends_a_block() {
        let bp = BlockParams::default();
        let mut clips = series(&vec![(0.0, 0.0); 40]);
        let mut late = series(&vec![(0.0, 0.0); 40]);
        late.iter_mut().for_each(|c| c.ts += 40 * 60 + 3 * 3600 + 7);
        late.iter_mut().enumerate().for_each(|(i, c)| c.path = format!("late{i}.mp4"));
        clips.extend(late);
        assert_eq!(blocks_of("room", &clips, &bp, false).len(), 2, "3 hours of silence splits the run");
    }

    #[test]
    fn night_uses_its_own_threshold() {
        let bp = BlockParams::default();
        let quiet_day = clip(0, 0.004, 0.0, false);
        let quiet_night = clip(1, 0.004, 0.0, true);
        assert!(!is_static(&quiet_day, &bp) && is_static(&quiet_night, &bp));
    }

    #[test]
    fn garden_clip_with_a_person_sized_blob_is_not_junk() {
        let bp = BlockParams::default();
        let mut spec = vec![(0.01, 0.002); 30];
        spec.push((0.04, 0.05));
        spec.extend(vec![(0.01, 0.002); 30]);
        let b = blocks_of("garden", &series(&spec), &bp, false);
        assert_eq!(b.len(), 2, "leaf-only clips are junk, the person splits the run");
        assert_eq!(b.iter().map(|x| x.clips.len()).sum::<usize>(), 60);
        assert!(b.iter().all(|x| x.moving >= 30), "the leaf motion is counted as a trace");
    }

    #[test]
    fn coop_keeps_the_most_active_clip_of_each_day_and_flags_the_risk() {
        let bp = BlockParams::default();
        let mut clips = Vec::new();
        for day in 0..3i64 {
            for i in 0..50i64 {
                let mut c = clip(i, 0.01, 0.0, false);
                c.ts = (11_000 + day) * 86400 + i * 600;
                c.path = format!("d{day}c{i}.mp4");
                if i == 7 + day {
                    c.m_out_max = 0.2;
                }
                clips.push(c);
            }
        }
        let b = blocks_of("coop", &clips, &bp, false);
        assert_eq!(b.len(), 1);
        assert_eq!(b[0].risk, "needs_detect");
        let kept: Vec<_> = b[0].clips.iter().filter(|c| c.3).map(|c| c.0.clone()).collect();
        assert_eq!(kept, vec!["d0c7.mp4", "d1c8.mp4", "d2c9.mp4"]);
    }

    fn seen(c: &mut MClip, verdict: &str, person_seen: bool) {
        c.det = Some(Seen { verdict: verdict.into(), person_seen });
    }

    #[test]
    fn coop_blocks_are_clean_where_the_detector_looked_and_keep_every_finding() {
        let bp = BlockParams::default();
        let mut clips = Vec::new();
        for day in 0..4i64 {
            for i in 0..30i64 {
                let mut c = clip(i, 0.02, 0.0, false);
                c.ts = (11_000 + day) * 86400 + i * 600;
                c.path = format!("d{day}c{i}.mp4");
                if day < 2 {
                    seen(&mut c, "bird", false); // days 0-1: the detector has seen everything
                }
                if day == 1 && i == 20 {
                    seen(&mut c, "animal", false); // a cat on day 1
                }
                if day == 0 && i == 25 {
                    seen(&mut c, "unsure", false); // doubtful: stays in the block, counted
                }
                clips.push(c);
            }
        }
        let b = blocks_of("coop", &clips, &bp, false);
        assert_eq!(b.len(), 2, "checked days and unchecked days make separate blocks: {:?}", b.iter().map(|x| (x.t0, x.risk)).collect::<Vec<_>>());
        let (clean, open) = (&b[0], &b[1]);
        assert_eq!(clean.risk, "", "the mark is lifted where the detector worked");
        assert_eq!(clean.pending, 0);
        assert_eq!(clean.unsure, 1);
        let kept: Vec<_> = clean.clips.iter().filter(|c| c.3).map(|c| c.0.as_str()).collect();
        assert!(kept.contains(&"d1c20.mp4"), "the clip with the cat stays: {kept:?}");
        assert_eq!(kept.len(), 3, "best clip of each of two days + the cat");
        assert_eq!(open.risk, "needs_detect");
        assert_eq!(open.pending, 58, "all but the best clip of each of the two unseen days");
    }

    #[test]
    fn a_person_found_in_a_calm_stretch_splits_the_block() {
        let bp = BlockParams::default();
        let mut clips = series(&vec![(0.01, 0.002); 61]);
        seen(&mut clips[30], "person", true);
        let b = blocks_of("garden", &clips, &bp, false);
        assert_eq!(b.len(), 2);
        assert_eq!(b.iter().map(|x| x.clips.len()).sum::<usize>(), 60);
    }

    #[test]
    fn the_nursery_drops_a_confirmed_empty_room_whole_and_keeps_the_time_lapse_elsewhere() {
        let bp = BlockParams::default();
        // 100 minutes static; the detector looked at the first clip of each ten minutes. The first 40 minutes: nobody; then a person-like box.
        let mut clips = series(&vec![(0.0, 0.0); 100]);
        for (i, c) in clips.iter_mut().enumerate() {
            if i % 10 == 0 {
                seen(c, "none", i >= 40);
            }
        }
        let b = blocks_of("nursery", &clips, &bp, false);
        let empty: Vec<_> = b.iter().filter(|x| x.kind == "empty").collect();
        let stat: Vec<_> = b.iter().filter(|x| x.kind == "static").collect();
        assert_eq!(empty.len(), 1);
        assert!(empty[0].clips.iter().all(|c| !c.3), "no time-lapse in an empty room");
        assert!((30..=40).contains(&empty[0].clips.len()), "ten-minute buckets are not aligned with the clips: {}", empty[0].clips.len());
        assert_eq!(stat.len(), 1, "where a person-like box was seen the time-lapse stays");
        assert!(stat[0].clips.iter().any(|c| c.3));
        assert_eq!(empty[0].clips.len() + stat[0].clips.len(), 100);
    }

    #[test]
    fn without_detector_results_the_nursery_behaves_as_before() {
        let bp = BlockParams::default();
        let b = blocks_of("nursery", &series(&vec![(0.0, 0.0); 100]), &bp, false);
        assert_eq!(b.len(), 1);
        assert_eq!(b[0].kind, "static");
        assert!(b[0].clips.iter().any(|c| c.3));
    }

    #[test]
    fn other_roles_never_get_the_empty_room_rule() {
        let bp = BlockParams::default();
        let mut clips = series(&vec![(0.0, 0.0); 100]);
        for c in clips.iter_mut().step_by(10) {
            seen(c, "none", false);
        }
        assert!(blocks_of("room", &clips, &bp, false).iter().all(|x| x.kind == "static"));
    }

    #[test]
    fn roles_without_a_method_follow_the_garden() {
        assert_eq!(policy("other"), Policy::Calm);
        assert_eq!(policy("street"), Policy::Calm);
        assert_eq!(policy("test"), Policy::Whole);
        assert_eq!(policy("nursery"), Policy::Static { min_secs: 1800, timelapse: true });
    }

    #[test]
    fn the_block_screen_reads_the_detector_verdicts_of_its_clips() {
        // Regression: the detector columns of CLIP_COLS were read one position off, so the block API failed.
        let conn = crate::db::open(std::path::Path::new(":memory:")).unwrap();
        conn.execute_batch(
            "INSERT INTO cameras(id,name) VALUES (1,'camA');
             INSERT INTO blocks(id,camera_id,epoch_id,role,kind,t0,t1,clips,bytes,reason,params,method,created)
               VALUES (7,1,10,'coop','coop',100,400,3,3000,'r','{}','b2',1);
             INSERT INTO block_clips(block_id,camera_id,path,ts,size,keep,marked) VALUES
               (7,1,'a/1.mp4',100,1000,0,0),(7,1,'a/2.mp4',200,1000,0,0),(7,1,'a/3.mp4',300,1000,1,0);
             INSERT INTO detect(camera_id,path,ts,epoch_id,hash,model,mode,state,verdict,cls,conf,t,x0,y0,x1,y1,prio,person_seen,flags,at) VALUES
               (1,'a/1.mp4',100,10,'h','m',0,1,'animal','dog',0.8,3.0,0.1,0.2,0.3,0.4,1,0,'',1),
               (1,'a/2.mp4',200,10,'h','m',0,1,'unsure',NULL,NULL,NULL,NULL,NULL,NULL,NULL,3,1,'night_blob',1);",
        )
        .unwrap();
        let d = detail(&conn, 7, 9).unwrap().expect("block exists");
        assert_eq!(d["findings"].as_array().unwrap().len(), 1);
        assert_eq!(d["findings"][0]["det"]["cls"], "dog");
        assert_eq!(d["findings"][0]["det"]["prio"], 1);
        let u = &d["unsure_clips"][0]["det"];
        assert_eq!(u["person_seen"], true);
        assert_eq!(u["flags"].as_array().unwrap().len(), 1, "the night_blob flag is shown: {u}");
    }

    #[test]
    fn base64_matches_the_standard() {
        assert_eq!(b64(b""), "");
        assert_eq!(b64(b"f"), "Zg==");
        assert_eq!(b64(b"fo"), "Zm8=");
        assert_eq!(b64(b"foo"), "Zm9v");
        assert_eq!(b64(b"foobar"), "Zm9vYmFy");
    }
}
