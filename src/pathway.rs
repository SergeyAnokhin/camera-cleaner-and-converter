//! The guide "Путь": ten steps from the archive index to the H.265 pass, each with a status that is COMPUTED from the
//! database and the files (never kept by hand), and the user's skips (kept in `kv`, key `path.skips`).
//!
//! `gather` reads the facts, `compute` is a pure function from facts and skips to the steps (tested without a server).
//! Nothing here changes data except the skip marks.

use crate::config::Config;
use crate::web::{bad, with_db, ApiResult, Shared};
use crate::{applybatch, db, epochs, exchange};
use axum::routing::{get, post};
use axum::{Json, Router};
use rusqlite::Connection;
use serde_json::{json, Value};
use std::collections::BTreeMap;

pub fn routes() -> Router<Shared> {
    Router::new().route("/api/path", get(path_state)).route("/api/path/skip", post(path_skip)).route("/api/path/unskip", post(path_unskip))
}

const SKIPS_KEY: &str = "path.skips";
const ZONE_ROLES: &[&str] = &["garden", "coop", "trap", "street"];
/// An epoch smaller than this is not worth drawing zones for (same bar as the zones step of the epoch screens).
const ZONE_MIN_BYTES: i64 = 1_073_741_824;
const STALE_INDEX_SECS: i64 = 14 * 86_400;

/// What the bridge folder says about one kind of package.
#[derive(Default, Clone, Debug)]
pub struct Pkg {
    /// Newest package that still waits for Claude: (id, the line to paste into the chat).
    pub waiting: Option<(String, String)>,
    /// Packages with an answer (not yet taken in, or taken in).
    pub answered: usize,
}

#[derive(Default, Clone, Debug)]
pub struct Facts {
    pub files: i64,
    pub index_running: bool,
    pub last_index: Option<i64>,
    pub video_cameras: i64,
    pub frames_ok: i64,
    pub frames_todo: i64,
    pub frames_running: bool,
    pub bounds_total: i64,
    pub bounds_confirmed: i64,
    pub first_open_camera: Option<String>,
    pub bounds_pkg: Pkg,
    pub zones_pkg: Pkg,
    /// Answer cards of boundaries that wait for a yes.
    pub bounds_open: i64,
    /// Answer cards of epochs plus drafts of Claude that wait for a yes.
    pub zones_open: i64,
    pub zone_epochs: i64,
    pub zone_evidence: i64,
    pub scout_running: bool,
    pub roles_set: i64,
    pub analysis_running: bool,
    pub blocks_open: i64,
    pub blocks_bytes: i64,
    pub decisions: i64,
    pub quarantine_batches: i64,
    pub purged_batches: i64,
    pub convert_done: i64,
    pub convert_running: bool,
}

/// Which long jobs run now (the server knows, the database does not).
#[derive(Default, Clone, Copy, Debug)]
pub struct Running {
    pub index: bool,
    pub frames: bool,
    pub scout: bool,
    pub analysis: bool,
    pub convert: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Skip {
    pub at: i64,
}

#[derive(Clone, Debug)]
pub struct Step {
    pub id: &'static str,
    pub n: usize,
    pub ic: &'static str,
    pub title: &'static str,
    pub why: &'static str,
    pub skippable: bool,
    pub skip_hint: &'static str,
    /// done | working | you | claude | todo | blocked | skipped
    pub status: &'static str,
    /// One short line: why this status (for blocked: what is missing).
    pub reason: String,
    pub hash: String,
    pub focus: Option<&'static str>,
    pub prompt: Option<(String, String)>,
    pub skipped_by: Option<&'static str>,
}

struct Def {
    id: &'static str,
    ic: &'static str,
    title: &'static str,
    why: &'static str,
    skippable: bool,
    skip_hint: &'static str,
}

const DEFS: [Def; 10] = [
    Def { id: "index", ic: "📂", title: "Индекс архива", why: "Программа читает список клипов на шаре. Только чтение: ничего не меняется.", skippable: false, skip_hint: "" },
    Def { id: "frames", ic: "🖼️", title: "Эпохи: кадры и границы", why: "По одному кадру в день: видно, когда камеру переставили, и программа предлагает границы эпох.", skippable: false, skip_hint: "" },
    Def { id: "eyes", ic: "👀", title: "Проверка глазами", why: "Вы смотрите пары кадров «до» и «после» границы и подтверждаете или убираете её.", skippable: false, skip_hint: "" },
    Def { id: "claude_bounds", ic: "🟣", title: "Claude: границы", why: "Claude Code смотрит спорные границы вместе с мерой сдвига и говорит: настоящая или временная.", skippable: true, skip_hint: "Границы останутся такими, какие вы подтвердили сами." },
    Def { id: "answers_bounds", ic: "📥", title: "Разобрать ответы: границы", why: "Ответы Claude по границам: склеить, сдвинуть или оставить. Меняется только после вашего «да».", skippable: true, skip_hint: "Ответы по границам не разбираются." },
    Def { id: "scout", ic: "🔭", title: "Зоны: разведка", why: "Программа находит, где шум, а где ходят люди и звери, и считает долю ложных срабатываний.", skippable: true, skip_hint: "Зоны придётся рисовать вручную, без улик." },
    Def { id: "claude_zones", ic: "🟣", title: "Claude: зоны", why: "Claude Code по уликам предлагает роль и зоны каждой эпохи.", skippable: true, skip_hint: "Роли и зоны вы поставите сами." },
    Def { id: "answers_zones", ic: "📥", title: "Разобрать ответы: зоны", why: "Зоны и роли от Claude с долей срабатываний «до → после». Применяется пачкой, с копией для отката.", skippable: true, skip_hint: "Ответы по зонам не разбираются." },
    Def { id: "cleanup", ic: "🧹", title: "Чистка: методы, блоки, одобрение", why: "Программа находит мусорные блоки; вы смотрите кадры и одобряете. Удаление только через карантин.", skippable: false, skip_hint: "" },
    Def { id: "convert", ic: "🎞️", title: "Пережатие H.265", why: "То, что осталось после чистки, сжимается с проверкой качества.", skippable: false, skip_hint: "" },
];

/// Skipping a step skips the one that only makes sense after it.
fn follows(id: &str) -> Option<&'static str> {
    match id {
        "claude_bounds" => Some("answers_bounds"),
        "claude_zones" => Some("answers_zones"),
        _ => None,
    }
}

/// The steps from the facts and the skips. Pure: same input, same output.
pub fn compute(f: &Facts, skips: &BTreeMap<String, Skip>) -> Vec<Step> {
    let mut out: Vec<Step> = Vec::with_capacity(DEFS.len());
    let done_of = |out: &[Step], id: &str| out.iter().any(|s| s.id == id && s.status == "done");
    for (i, d) in DEFS.iter().enumerate() {
        let own_skip = d.skippable && skips.contains_key(d.id);
        let by = DEFS.iter().find(|x| follows(x.id) == Some(d.id)).filter(|x| skips.contains_key(x.id)).map(|x| x.id);
        #[allow(unused_assignments)] // every branch sets its own defaults first
        let (mut status, mut reason, mut hash, mut focus): (&'static str, String, String, Option<&'static str>) = ("todo", String::new(), "#/".into(), None);
        let mut prompt = None;
        let frames_ok = done_of(&out, "frames");
        match d.id {
            "index" => {
                hash = "#/stages".into();
                focus = Some("#idxbox");
                if f.index_running || f.frames_running && f.files == 0 {
                    status = "working";
                    reason = "индекс идёт".into();
                } else if f.files > 0 {
                    status = "done";
                    reason = match f.last_index {
                        Some(t) if db::now() - t > STALE_INDEX_SECS => "индекс давно не обновлялся".into(),
                        _ => format!("клипов в индексе: {}", f.files),
                    };
                } else {
                    reason = "архив ещё не прочитан".into();
                }
            }
            "frames" => {
                hash = "#/stages".into();
                focus = Some("#epbox");
                if f.files == 0 {
                    status = "blocked";
                    reason = "сначала индекс архива (шаг 1)".into();
                    hash = "#/stages".into();
                    focus = Some("#idxbox");
                } else if f.frames_running {
                    status = "working";
                    reason = "кадры берутся".into();
                } else if f.video_cameras > 0 && f.frames_todo == 0 && f.frames_ok > 0 {
                    status = "done";
                    reason = format!("кадров: {}", f.frames_ok);
                } else {
                    reason = format!("осталось дней без кадра: {}", f.frames_todo);
                }
            }
            "eyes" => {
                hash = f.first_open_camera.as_ref().map_or("#/epochs".into(), |c| format!("#/epochs/{}", enc(c)));
                if !frames_ok {
                    status = "blocked";
                    reason = "сначала кадры по дням (шаг 2)".into();
                    hash = "#/stages".into();
                    focus = Some("#epbox");
                } else if f.bounds_confirmed >= f.bounds_total {
                    status = "done";
                    reason = if f.bounds_total == 0 { "границ нет".into() } else { format!("границ подтверждено: {}", f.bounds_total) };
                } else {
                    status = "you";
                    reason = format!("не подтверждено границ: {}", f.bounds_total - f.bounds_confirmed);
                }
            }
            "claude_bounds" | "claude_zones" => {
                let zones = d.id == "claude_zones";
                let pkg = if zones { &f.zones_pkg } else { &f.bounds_pkg };
                hash = "#/bridge".into();
                focus = Some(if zones { "#brcand" } else { "#brbound" });
                if own_skip {
                    status = "skipped";
                    reason = "пропущено вами".into();
                } else if !frames_ok {
                    status = "blocked";
                    reason = "сначала эпохи (шаг 2)".into();
                    hash = "#/stages".into();
                    focus = Some("#epbox");
                } else if let Some(w) = &pkg.waiting {
                    status = "claude";
                    reason = "пакет готов, ждёт ответа Claude".into();
                    prompt = Some(w.clone());
                } else if pkg.answered > 0 {
                    status = "done";
                    reason = "ответ получен".into();
                } else if (!zones && f.bounds_total == 0) || (zones && f.zone_epochs == 0) {
                    status = "done";
                    reason = if zones { "эпох, которым нужны зоны, нет".into() } else { "границ нет: спрашивать нечего".into() };
                } else {
                    reason = if zones { "соберите пакет зон".into() } else { "соберите пакет границ".into() };
                }
            }
            "answers_bounds" | "answers_zones" => {
                let zones = d.id == "answers_zones";
                let (pkg, open) = if zones { (&f.zones_pkg, f.zones_open) } else { (&f.bounds_pkg, f.bounds_open) };
                hash = "#/bridge/answers".into();
                if own_skip || by.is_some() || skips.contains_key(if zones { "claude_zones" } else { "claude_bounds" }) {
                    status = "skipped";
                    reason = if skips.contains_key(d.id) { "пропущено вами".into() } else { "пропущен вместе с шагом Claude".into() };
                } else if open > 0 {
                    status = "you";
                    reason = format!("ждёт вашего решения: {}", open);
                } else if pkg.answered > 0 {
                    status = "done";
                    reason = "ответы разобраны".into();
                } else if done_of(&out, if zones { "claude_zones" } else { "claude_bounds" }) {
                    status = "done";
                    reason = "разбирать нечего".into();
                } else {
                    status = "blocked";
                    reason = format!("ответа Claude ещё нет (шаг {})", i);
                    hash = "#/bridge".into();
                    focus = Some(if zones { "#brcand" } else { "#brbound" });
                }
            }
            "scout" => {
                hash = "#/stages".into();
                focus = Some("#zsbox");
                if own_skip {
                    status = "skipped";
                    reason = "пропущено вами".into();
                } else if !frames_ok {
                    status = "blocked";
                    reason = "сначала эпохи (шаг 2)".into();
                    focus = Some("#epbox");
                } else if f.scout_running {
                    status = "working";
                    reason = "разведка идёт".into();
                } else if f.zone_epochs == 0 {
                    status = "done";
                    reason = "эпох, которым нужны зоны, нет".into();
                } else if f.zone_evidence >= f.zone_epochs {
                    status = "done";
                    reason = format!("улики есть у эпох: {}", f.zone_evidence);
                } else {
                    reason = format!("нет улик у эпох: {}", f.zone_epochs - f.zone_evidence);
                }
            }
            "cleanup" => {
                hash = "#/decide".into();
                if f.roles_set == 0 {
                    status = "blocked";
                    reason = "нет эпох с ролью: поставьте роли".into();
                    hash = "#/confirm".into();
                } else if f.analysis_running {
                    status = "working";
                    reason = "анализ или перенос идёт".into();
                } else if f.blocks_open > 0 {
                    status = "you";
                    reason = format!("блоков ждёт решения: {}", f.blocks_open);
                } else if f.decisions > 0 || f.quarantine_batches > 0 || f.purged_batches > 0 {
                    status = "done";
                    reason = "все блоки разобраны".into();
                } else {
                    reason = "запустите анализ: движение, люди, блоки".into();
                    hash = "#/stages".into();
                    focus = Some("#m2box");
                }
            }
            _ => {
                hash = "#/convert".into();
                if !done_of(&out, "cleanup") {
                    status = "blocked";
                    reason = if f.blocks_open > 0 { "сначала решите блоки (шаг 9)".into() } else { "сначала чистка (шаг 9)".into() };
                    hash = "#/decide".into();
                } else if f.convert_running {
                    status = "working";
                    reason = "пережатие идёт".into();
                } else if f.convert_done > 0 {
                    status = "done";
                    reason = format!("пережато клипов: {}", f.convert_done);
                } else {
                    reason = "пробное пережатие, затем очередь".into();
                }
            }
        }
        // an own skip of a step that is not finished yet
        if status != "done" && own_skip {
            status = "skipped";
            reason = "пропущено вами".into();
        }
        out.push(Step { id: d.id, n: i + 1, ic: d.ic, title: d.title, why: d.why, skippable: d.skippable, skip_hint: d.skip_hint, status, reason, hash, focus, prompt, skipped_by: by });
    }
    out
}

fn enc(s: &str) -> String {
    s.bytes().map(|b| if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) { (b as char).to_string() } else { format!("%{b:02X}") }).collect()
}

/// First step that is neither done nor skipped.
pub fn current(steps: &[Step]) -> Option<usize> {
    steps.iter().position(|s| !matches!(s.status, "done" | "skipped"))
}

// ---------------------------------------------------------------- facts

fn count(conn: &Connection, sql: &str) -> i64 {
    conn.query_row(sql, [], |r| r.get(0)).unwrap_or(0)
}

fn pkg_facts(pkgs: &[Value], kind: &str) -> Pkg {
    let mut p = Pkg::default();
    for v in pkgs.iter().filter(|v| v["kind"] == kind) {
        match v["state"].as_str() {
            Some("waiting") => {
                if p.waiting.is_none() {
                    p.waiting = Some((v["id"].as_str().unwrap_or("").to_string(), v["prompt"].as_str().unwrap_or("").to_string()));
                }
            }
            Some("answered" | "imported") => p.answered += 1,
            _ => {}
        }
    }
    p
}

/// Epochs that need zones: role with zones and big enough. (needing, with evidence)
fn zone_counts(conn: &Connection) -> (i64, i64) {
    let Ok(mut st) = conn.prepare("SELECT e.id, e.camera_id, e.start_day, e.role, e.origin FROM epochs e JOIN cameras c ON c.id=e.camera_id WHERE c.files>0 ORDER BY e.camera_id, e.start_day") else { return (0, 0) };
    let rows: Vec<(i64, i64, i64, String, String)> = st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))).map(|m| m.flatten().collect()).unwrap_or_default();
    let (mut need, mut have) = (0, 0);
    for (i, (id, cam, start, role, origin)) in rows.iter().enumerate() {
        if !ZONE_ROLES.contains(&role.as_str()) {
            continue;
        }
        // the epoch ends the day before the next one of the same camera starts; the first reaches back to the start of the archive
        let from = if origin == "first" { i64::MIN } else { *start };
        let to = rows.get(i + 1).filter(|n| n.1 == *cam).map_or(i64::MAX, |n| n.2 - 1);
        let bytes: i64 = conn.query_row("SELECT coalesce(sum(bytes),0) FROM rollup WHERE camera_id=?1 AND day BETWEEN ?2 AND ?3", rusqlite::params![cam, from, to], |r| r.get(0)).unwrap_or(0);
        if bytes < ZONE_MIN_BYTES {
            continue;
        }
        need += 1;
        if conn.query_row("SELECT count(*) FROM zone_evidence WHERE epoch_id=?1", [id], |r| r.get::<_, i64>(0)).unwrap_or(0) > 0 {
            have += 1;
        }
    }
    (need, have)
}

pub fn gather(conn: &Connection, cfg: &Config, run: Running) -> Facts {
    let mut f = Facts { index_running: run.index, frames_running: run.frames, scout_running: run.scout, analysis_running: run.analysis, convert_running: run.convert, ..Default::default() };
    f.files = count(conn, "SELECT coalesce(sum(files),0) FROM cameras");
    f.last_index = conn.query_row("SELECT max(finished) FROM runs WHERE kind='index' AND state='done'", [], |r| r.get(0)).unwrap_or(None);
    for (id, _) in epochs::video_cameras(conn).unwrap_or_default() {
        f.video_cameras += 1;
        if let Ok((_, todo)) = epochs::pending_days(conn, cfg, id, false) {
            f.frames_todo += todo.len() as i64;
        }
    }
    f.frames_ok = count(conn, "SELECT count(*) FROM epoch_days WHERE state=1");
    f.bounds_total = count(conn, "SELECT coalesce(sum(origin<>'first'),0) FROM epochs");
    f.bounds_confirmed = count(conn, "SELECT coalesce(sum(confirmed AND origin<>'first'),0) FROM epochs");
    f.first_open_camera = conn.query_row("SELECT c.name FROM epochs e JOIN cameras c ON c.id=e.camera_id WHERE c.files>0 AND e.origin<>'first' AND e.confirmed=0 ORDER BY c.name LIMIT 1", [], |r| r.get(0)).ok();
    f.roles_set = count(conn, "SELECT count(*) FROM epochs WHERE role<>''");
    let pkgs = exchange::list(cfg);
    f.bounds_pkg = pkg_facts(&pkgs, "boundaries");
    f.zones_pkg = pkg_facts(&pkgs, "epochs");
    if let Ok(feed) = applybatch::feed(conn, cfg) {
        for c in feed["cards"].as_array().into_iter().flatten().filter(|c| c["state"] == "new") {
            if c["kind"] == "boundary" {
                f.bounds_open += 1;
            } else {
                f.zones_open += 1;
            }
        }
    }
    f.zones_open += count(conn, "SELECT count(*) FROM epoch_drafts WHERE source='claude'");
    (f.zone_epochs, f.zone_evidence) = zone_counts(conn);
    f.blocks_open = count(conn, "SELECT count(*) FROM blocks WHERE status IN ('new','later')");
    f.blocks_bytes = count(conn, "SELECT coalesce(sum(bytes),0) FROM blocks WHERE status IN ('new','later')");
    f.decisions = count(conn, "SELECT count(*) FROM decisions");
    f.quarantine_batches = count(conn, "SELECT count(*) FROM quarantine_batches WHERE state IN ('done','restoring')");
    f.purged_batches = count(conn, "SELECT count(*) FROM quarantine_batches WHERE state='purged'");
    f.convert_done = count(conn, "SELECT count(*) FROM convert_files WHERE state='done'");
    f
}

// ---------------------------------------------------------------- skips (kv)

pub fn skips_get(conn: &Connection) -> BTreeMap<String, Skip> {
    let Some(v) = db::kv_get(conn, SKIPS_KEY).and_then(|t| serde_json::from_str::<Value>(&t).ok()) else { return BTreeMap::new() };
    v.as_object().map(|m| m.iter().filter(|(k, _)| DEFS.iter().any(|d| d.id == k.as_str() && d.skippable)).map(|(k, v)| (k.clone(), Skip { at: v["at"].as_i64().unwrap_or(0) })).collect()).unwrap_or_default()
}

fn skips_put(conn: &Connection, m: &BTreeMap<String, Skip>) -> rusqlite::Result<()> {
    let v: serde_json::Map<String, Value> = m.iter().map(|(k, s)| (k.clone(), json!({ "at": s.at }))).collect();
    db::kv_set(conn, SKIPS_KEY, &Value::Object(v).to_string())
}

pub fn skip(conn: &Connection, id: &str) -> Result<(), String> {
    if !DEFS.iter().any(|d| d.id == id && d.skippable) {
        return Err("этот шаг пропустить нельзя".into());
    }
    let mut m = skips_get(conn);
    m.insert(id.to_string(), Skip { at: db::now() });
    skips_put(conn, &m).map_err(|e| e.to_string())
}

pub fn unskip(conn: &Connection, id: &str) -> Result<(), String> {
    let mut m = skips_get(conn);
    m.remove(id);
    skips_put(conn, &m).map_err(|e| e.to_string())
}

// ---------------------------------------------------------------- json + handlers

pub fn to_json(steps: &[Step], skips: &BTreeMap<String, Skip>) -> Value {
    let cur = current(steps);
    let items: Vec<Value> = steps
        .iter()
        .map(|s| {
            json!({
                "id": s.id, "n": s.n, "ic": s.ic, "title": s.title, "why": s.why, "status": s.status, "reason": s.reason,
                "skippable": s.skippable && s.status != "done", "skip_hint": s.skip_hint, "skipped": s.status == "skipped",
                "skipped_by": s.skipped_by, "own_skip": skips.contains_key(s.id),
                "hash": s.hash, "focus": s.focus, "prompt": s.prompt.as_ref().map(|(id, line)| json!({ "id": id, "line": line })),
            })
        })
        .collect();
    let done = steps.iter().filter(|s| s.status == "done").count();
    json!({ "steps": items, "current": cur.map(|i| i + 1), "total": steps.len(), "done": done, "skipped": steps.iter().filter(|s| s.status == "skipped").count() })
}

fn running_of(app: &Shared) -> Running {
    let kind = app.sjob.snapshot().kind;
    let s_running = app.sjob.running();
    Running {
        index: app.job.snapshot().running,
        frames: app.ejob.snapshot().running,
        scout: s_running && kind == "zonescout",
        analysis: (s_running && kind != "zonescout") || app.ajob.running() || app.mjob.running(),
        convert: app.cjob.running(),
    }
}

async fn state_json(app: &Shared) -> ApiResult {
    let cfg = app.cfg.read().unwrap().clone();
    let run = running_of(app);
    let v = with_db(app, move |conn| {
        let f = gather(conn, &cfg, run);
        let skips = skips_get(conn);
        let steps = compute(&f, &skips);
        Ok(to_json(&steps, &skips))
    })
    .await?;
    Ok(Json(v))
}

async fn path_state(axum::extract::State(app): axum::extract::State<Shared>) -> ApiResult {
    state_json(&app).await
}

fn step_of(v: &Value) -> Result<String, crate::web::ApiErr> {
    v.get("step").and_then(Value::as_str).map(str::to_string).ok_or_else(|| bad("не указан шаг"))
}

async fn path_skip(axum::extract::State(app): axum::extract::State<Shared>, Json(v): Json<Value>) -> ApiResult {
    let id = step_of(&v)?;
    let r = with_db(&app, move |conn| Ok(skip(conn, &id))).await?;
    r.map_err(bad)?;
    state_json(&app).await
}

async fn path_unskip(axum::extract::State(app): axum::extract::State<Shared>, Json(v): Json<Value>) -> ApiResult {
    let id = step_of(&v)?;
    let r = with_db(&app, move |conn| Ok(unskip(conn, &id))).await?;
    r.map_err(bad)?;
    state_json(&app).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::{Path, PathBuf};

    fn facts_ready() -> Facts {
        Facts { files: 100, video_cameras: 2, frames_ok: 50, frames_todo: 0, bounds_total: 4, bounds_confirmed: 4, zone_epochs: 2, zone_evidence: 2, roles_set: 5, ..Default::default() }
    }

    fn status(steps: &[Step], id: &str) -> &'static str {
        steps.iter().find(|s| s.id == id).unwrap().status
    }

    #[test]
    fn empty_archive_waits_for_the_index_and_blocks_the_rest() {
        let s = compute(&Facts::default(), &BTreeMap::new());
        assert_eq!(status(&s, "index"), "todo");
        assert_eq!(status(&s, "frames"), "blocked");
        assert_eq!(status(&s, "eyes"), "blocked");
        assert_eq!(status(&s, "cleanup"), "blocked");
        assert_eq!(status(&s, "convert"), "blocked");
        assert_eq!(current(&s), Some(0));
    }

    #[test]
    fn unconfirmed_boundaries_wait_for_you_with_a_camera_target() {
        let mut f = facts_ready();
        f.bounds_confirmed = 1;
        f.first_open_camera = Some("cam a".into());
        let s = compute(&f, &BTreeMap::new());
        let eyes = s.iter().find(|x| x.id == "eyes").unwrap();
        assert_eq!(eyes.status, "you");
        assert_eq!(eyes.hash, "#/epochs/cam%20a");
        assert_eq!(current(&s), Some(2));
    }

    #[test]
    fn claude_steps_follow_the_package_and_the_answer() {
        let mut f = facts_ready();
        let s = compute(&f, &BTreeMap::new());
        assert_eq!((status(&s, "claude_bounds"), status(&s, "answers_bounds")), ("todo", "blocked"));
        f.bounds_pkg.waiting = Some(("p1-boundaries".into(), "Прочитай файл x".into()));
        let s = compute(&f, &BTreeMap::new());
        assert_eq!(status(&s, "claude_bounds"), "claude");
        assert_eq!(s[3].prompt.as_ref().unwrap().1, "Прочитай файл x");
        f.bounds_pkg = Pkg { waiting: None, answered: 1 };
        f.bounds_open = 3;
        let s = compute(&f, &BTreeMap::new());
        assert_eq!((status(&s, "claude_bounds"), status(&s, "answers_bounds")), ("done", "you"));
        f.bounds_open = 0;
        assert_eq!(status(&compute(&f, &BTreeMap::new()), "answers_bounds"), "done");
    }

    #[test]
    fn skipping_a_claude_step_skips_its_answers_and_can_be_undone() {
        let mut f = facts_ready();
        let mut sk = BTreeMap::new();
        sk.insert("claude_bounds".to_string(), Skip { at: 1 });
        let s = compute(&f, &sk);
        assert_eq!((status(&s, "claude_bounds"), status(&s, "answers_bounds")), ("skipped", "skipped"));
        assert_eq!(s[4].skipped_by, Some("claude_bounds"));
        assert_eq!(current(&s), Some(6), "the walk goes on past the skipped pair (the scouting is already done here)");
        // the user's mark wins until the user takes it back
        f.bounds_pkg.answered = 1;
        assert_eq!(status(&compute(&f, &sk), "claude_bounds"), "skipped");
        assert_eq!(status(&compute(&f, &BTreeMap::new()), "claude_bounds"), "done");
    }

    #[test]
    fn cleanup_and_convert_follow_the_blocks() {
        let mut f = facts_ready();
        f.blocks_open = 7;
        let s = compute(&f, &BTreeMap::new());
        assert_eq!((status(&s, "cleanup"), status(&s, "convert")), ("you", "blocked"));
        assert!(s[9].reason.contains("блоки"));
        f.blocks_open = 0;
        f.decisions = 3;
        let s = compute(&f, &BTreeMap::new());
        assert_eq!((status(&s, "cleanup"), status(&s, "convert")), ("done", "todo"));
        f.convert_done = 10;
        assert_eq!(status(&compute(&f, &BTreeMap::new()), "convert"), "done");
    }

    #[test]
    fn not_skippable_steps_refuse_a_skip_and_marks_live_in_kv() {
        let root: PathBuf = std::env::temp_dir().join(format!("camclean-path-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let conn = db::open(Path::new(&root.join("db.sqlite"))).unwrap();
        assert!(skip(&conn, "index").is_err() && skip(&conn, "nope").is_err());
        skip(&conn, "claude_zones").unwrap();
        assert!(skips_get(&conn).contains_key("claude_zones"));
        unskip(&conn, "claude_zones").unwrap();
        assert!(skips_get(&conn).is_empty());
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The facts come out of a real database: counts, targets, and the state of the steps computed from them.
    #[test]
    fn facts_are_read_from_a_real_database() {
        let root: PathBuf = std::env::temp_dir().join(format!("camclean-path-db-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let mut cfg = Config::default();
        cfg.storage.db = root.join("db.sqlite").display().to_string();
        cfg.storage.cache = root.join("cache").display().to_string();
        let conn = db::open(Path::new(&cfg.storage.db)).unwrap();
        conn.execute("INSERT INTO cameras(id,name,files) VALUES(1,'a b',10)", []).unwrap();
        conn.execute("INSERT INTO rollup(camera_id,day,hour,clips,bytes) VALUES(1,19000,1,1,3000000000)", []).unwrap();
        conn.execute("INSERT INTO rollup(camera_id,day,hour,clips,bytes) VALUES(1,19100,1,1,1)", []).unwrap();
        conn.execute_batch(
            "INSERT INTO epochs(id,camera_id,start_day,role,confirmed,origin,created,updated) VALUES
               (1,1,19000,'garden',1,'first',0,0),
               (2,1,19050,'',0,'auto',0,0);
             INSERT INTO blocks(id,camera_id,epoch_id,day,part,status,clips,bytes) VALUES (1,1,1,19000,'day','new',2,5000);",
        )
        .ok();
        let f = gather(&conn, &cfg, Running::default());
        assert_eq!((f.files, f.video_cameras, f.bounds_total, f.bounds_confirmed), (10, 1, 1, 0));
        assert_eq!(f.first_open_camera.as_deref(), Some("a b"));
        assert_eq!((f.zone_epochs, f.zone_evidence), (1, 0), "the first epoch holds 3 GB, the role is a zone role");
        assert_eq!(f.roles_set, 1);
        let s = compute(&f, &skips_get(&conn));
        assert_eq!(status(&s, "index"), "done");
        assert_eq!(status(&s, "frames"), "todo", "no frame was taken yet");
        assert_eq!(status(&s, "scout"), "blocked");
        let _ = std::fs::remove_dir_all(&root);
    }
}
