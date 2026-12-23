//! Quarantine (docs/design.md §8): the ONLY code that changes files on the share.
//!
//! Approved clips are *renamed* into `<share>/<quarantine>/<camera>/b<N>/<original path>`
//! (same volume, so it is instant and nothing is copied). The manifest is kept in the
//! database and next to the files on the share. A batch can be restored with one button;
//! only `purge` (after `purge_after_days`, or by typing the word) really deletes.
//!
//! Safety rules enforced here, not only in the UI:
//! * `cleanup.mode = "dry"` (the default): every function only *checks* and reports, no
//!   file on the share is created, moved or removed;
//! * paths come from the database, are split into plain components and refused when they
//!   contain `..`, a drive, a root or an empty part;
//! * a file is moved only when it still has the size recorded by the index;
//! * every moved file is recorded before the next one starts; an interrupted batch resumes.

use crate::config::Config;
use crate::stage::{share_alive, wait_for_share, StageJob, Unit};
use crate::{db, indexer, sys};
use rusqlite::{params, Connection};
use serde_json::{json, Value};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

pub const PURGE_WORD: &str = "УДАЛИТЬ";

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Action {
    Apply,
    Restore,
    Purge,
}

impl Action {
    pub fn name(self) -> &'static str {
        match self {
            Action::Apply => "apply",
            Action::Restore => "restore",
            Action::Purge => "purge",
        }
    }
}

// item states
const PLANNED: i64 = 0;
const MOVED: i64 = 1;
const GONE: i64 = 2;
const CHANGED: i64 = 3;
const ERROR: i64 = 4;
const RESTORED: i64 = 5;
const PURGED: i64 = 6;

/// A single folder name without separators or tricks.
pub fn plain_name(name: &str) -> bool {
    !name.is_empty() && name != "." && name != ".." && !name.contains(['/', '\\', ':', '\0']) && name.trim() == name
}

/// `a/b/c.mp4` → components, refusing anything that could leave the camera folder.
pub fn safe_rel(rel: &str) -> Option<PathBuf> {
    if rel.is_empty() {
        return None;
    }
    let mut out = PathBuf::new();
    for part in rel.split('/') {
        if part.is_empty() || part == "." || part.contains(['\\', ':', '\0']) {
            return None;
        }
        let p = Path::new(part);
        if !matches!(p.components().collect::<Vec<_>>().as_slice(), [Component::Normal(_)]) {
            return None;
        }
        out.push(part);
    }
    Some(out)
}

struct Paths {
    root: PathBuf,
    camera: String,
    /// `<root>/<quarantine>/<camera>/b<N>`
    batch_dir: PathBuf,
}

impl Paths {
    fn new(cfg: &Config, camera: &str, batch: i64) -> Result<Paths, String> {
        let q = &cfg.archive.quarantine;
        if !plain_name(q) {
            return Err(format!("Папка карантина «{q}» задана неверно: нужно одно имя без слэшей"));
        }
        if !plain_name(camera) {
            return Err(format!("Имя камеры «{camera}» нельзя использовать как папку"));
        }
        if cfg.archive.root.trim().is_empty() {
            return Err("Не задан путь к архиву (Настройки)".into());
        }
        let root = PathBuf::from(&cfg.archive.root);
        let batch_dir = root.join(q).join(camera).join(format!("b{batch}"));
        Ok(Paths { root, camera: camera.to_string(), batch_dir })
    }
    fn source(&self, rel: &Path) -> PathBuf {
        self.root.join(&self.camera).join(rel)
    }
    fn target(&self, rel: &Path) -> PathBuf {
        self.batch_dir.join(rel)
    }
}

// ---------------------------------------------------------------- planning

/// Creates the batch for an approved block (database only). `except_marked`: the user's marks stay.
/// In dry mode the block keeps its status: nothing was decided yet.
pub fn plan(conn: &Connection, cfg: &Config, block_id: i64, except_marked: bool, reason: &str) -> Result<i64, String> {
    let e2s = |x: rusqlite::Error| x.to_string();
    let dry = !cfg.cleanup.is_live();
    let (cam, epoch, status, waiting_except): (i64, i64, String, bool) = conn
        .query_row("SELECT camera_id,epoch_id,status,except_marked FROM blocks WHERE id=?1", [block_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get::<_, i64>(3)? == 1)))
        .map_err(|_| "блок не найден".to_string())?;
    // An approval that waited (`blocks::approve`) was written down with its decision already.
    let waited = status == "approved";
    if status != "new" && status != "later" && !waited {
        return Err("По этому блоку решение уже принято".into());
    }
    let except_marked = if waited { waiting_except } else { except_marked };
    let busy: i64 = conn.query_row("SELECT count(*) FROM quarantine_batches WHERE block_id=?1 AND state IN ('planned','moving')", [block_id], |r| r.get(0)).map_err(e2s)?;
    if busy > 0 {
        return Err("Перенос этого блока уже идёт".into());
    }
    let camera: String = conn.query_row("SELECT name FROM cameras WHERE id=?1", [cam], |r| r.get(0)).map_err(e2s)?;
    let items: Vec<(String, i64, i64)> = conn
        .prepare("SELECT path,size,ts FROM block_clips WHERE block_id=?1 AND keep=0 AND (?2=0 OR marked=0) ORDER BY ts")
        .and_then(|mut s| s.query_map(params![block_id, except_marked as i64], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?.collect::<Result<_, _>>())
        .map_err(e2s)?;
    if items.is_empty() {
        return Err("В блоке нечего переносить: все клипы отмечены или остаются".into());
    }
    for (p, _, _) in &items {
        if safe_rel(p).is_none() {
            return Err(format!("Путь клипа выглядит небезопасно, блок не принят: {p}"));
        }
    }
    let bytes: i64 = items.iter().map(|i| i.1).sum();
    let marked: i64 = conn.query_row("SELECT count(*) FROM block_clips WHERE block_id=?1 AND marked=1 AND keep=0", [block_id], |r| r.get(0)).map_err(e2s)?;
    let features = crate::blocks::features_json(conn, block_id).map_err(e2s)?;
    let now = db::now();
    conn.execute(
        "INSERT INTO quarantine_batches(block_id,camera_id,state,dry,dir,clips,bytes,created) VALUES(?1,?2,'planned',?3,'',?4,?5,?6)",
        params![block_id, cam, dry as i64, items.len() as i64, bytes, now],
    )
    .map_err(e2s)?;
    let batch = conn.last_insert_rowid();
    let paths = Paths::new(cfg, &camera, batch)?;
    let rel_dir = format!("{}/{}/b{}", cfg.archive.quarantine, camera, batch);
    conn.execute("UPDATE quarantine_batches SET dir=?2 WHERE id=?1", params![batch, rel_dir]).map_err(e2s)?;
    {
        let mut st = conn.prepare_cached("INSERT INTO quarantine_items(batch_id,camera_id,path,size,ts,state) VALUES(?1,?2,?3,?4,?5,0)").map_err(e2s)?;
        for (p, size, ts) in &items {
            st.execute(params![batch, cam, p, size, ts]).map_err(e2s)?;
        }
    }
    let _ = paths;
    if !dry {
        conn.execute("UPDATE blocks SET status='quarantined', decided=?2, batch_id=?3 WHERE id=?1", params![block_id, now, batch]).map_err(e2s)?;
    }
    if waited {
        return Ok(batch);
    }
    // A dry approval is a decision too (stage M5 learns from it); the block itself stays open.
    conn.execute(
        "INSERT INTO decisions(block_id,camera_id,epoch_id,action,reason,marked,clips,bytes,features,at,mver,dry) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12)",
        params![block_id, cam, epoch, if except_marked && marked > 0 { "approve_except" } else { "approve" }, reason, marked, items.len() as i64, bytes, features, now, crate::blocks::block_mver(conn, block_id), dry as i64],
    )
    .map_err(e2s)?;
    Ok(batch)
}

/// Moves every approved block to the quarantine, one after another (live mode only).
/// `camera_id` = only this camera's. A person or an animal found in a block after its approval
/// stays where it is: the user did not see it when saying yes.
pub fn start_approved(job: Arc<StageJob>, cfg: Config, db_path: PathBuf, camera_id: Option<i64>) -> Result<usize, String> {
    if !cfg.cleanup.is_live() {
        return Err("Учебный режим: решения сохранены, файлы не тронуты. Чтобы переносить, включите боевой режим в Настройках".into());
    }
    let conn = db::open(&db_path).map_err(|e| e.to_string())?;
    let ids: Vec<(i64, String, i64)> = conn
        .prepare("SELECT b.id, c.name, b.clips FROM blocks b JOIN cameras c ON c.id=b.camera_id WHERE b.status='approved' AND (?1 IS NULL OR b.camera_id=?1) ORDER BY b.bytes DESC")
        .and_then(|mut s| s.query_map([camera_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?.collect::<Result<_, _>>())
        .map_err(|e| e.to_string())?;
    if ids.is_empty() {
        return Err("Нет одобренных блоков, которые ждут переноса".into());
    }
    let n = ids.len();
    job.begin("apply", 1, 0, vec![Unit { name: "перенос".into(), state: "working".into(), ..Default::default() }])?;
    std::thread::spawn(move || {
        if cfg.resources.prevent_sleep {
            sys::keep_awake(true);
        }
        let r = move_approved(&job, &cfg, &db_path, &ids);
        sys::keep_awake(false);
        job.end(r);
    });
    Ok(n)
}

fn move_approved(job: &StageJob, cfg: &Config, db_path: &Path, ids: &[(i64, String, i64)]) -> Result<(), String> {
    let conn = db::open(db_path).map_err(|e| e.to_string())?;
    let mut problems = 0;
    for (i, (id, camera, clips)) in ids.iter().enumerate() {
        if job.cancelled() {
            break;
        }
        job.restep(&format!("{}/{} · {camera}", i + 1, ids.len()), vec![Unit { name: format!("{camera} · блок {id}"), id: *id, state: "working".into(), total: *clips as u64, ..Default::default() }]);
        job.add_todo(*clips as u64);
        let found = conn
            .execute(
                "UPDATE block_clips SET marked=1 WHERE block_id=?1 AND keep=0 AND marked=0 AND (SELECT kind FROM blocks WHERE id=?1)<>'whole' AND EXISTS
                   (SELECT 1 FROM detect d WHERE d.camera_id=block_clips.camera_id AND d.path=block_clips.path AND d.state=1 AND d.verdict IN ('person','animal'))",
                [id],
            )
            .map_err(|e| e.to_string())?;
        if found > 0 {
            conn.execute("UPDATE blocks SET except_marked=1 WHERE id=?1", [id]).map_err(|e| e.to_string())?;
            job.note(format!("{camera}, блок {id}: после одобрения найдены люди или звери ({found}) — эти клипы остаются"));
        }
        match plan(&conn, cfg, *id, false, "").and_then(|b| execute(job, cfg, db_path, Action::Apply, b)) {
            Ok(()) => {}
            Err(e) => {
                problems += 1;
                job.note(format!("{camera}, блок {id}: {e}"));
            }
        }
    }
    if problems > 0 {
        return Err(format!("Не перенесено блоков: {problems} (причины в подробностях)"));
    }
    Ok(())
}

// ---------------------------------------------------------------- the job

pub fn start(job: Arc<StageJob>, cfg: Config, db_path: PathBuf, action: Action, batch_id: i64) -> Result<(), String> {
    let conn = db::open(&db_path).map_err(|e| e.to_string())?;
    let (state, total): (String, i64) = conn.query_row("SELECT state,clips FROM quarantine_batches WHERE id=?1", [batch_id], |r| Ok((r.get(0)?, r.get(1)?))).map_err(|_| "пакет не найден".to_string())?;
    // The originals of re-encoded clips are moved by the converter itself, together with the new file:
    // "resuming" such a batch here would take originals away without putting anything in their place.
    if action == Action::Apply && is_convert_batch(&conn, batch_id) {
        return Err("Это пакет пережатия: он продолжается только конвертером (экран «🎞️ Конвертер»)".into());
    }
    match (action, state.as_str()) {
        (Action::Apply, "planned" | "moving") => {}
        (Action::Restore, "done" | "restoring") => {}
        (Action::Purge, "done" | "purging") => {}
        _ => return Err(format!("С пакетом в состоянии «{state}» это действие недоступно")),
    }
    let unit = Unit { name: format!("пакет {batch_id}"), id: batch_id, state: "working".into(), total: total as u64, ..Default::default() };
    job.begin(action.name(), 1, total as u64, vec![unit])?;
    std::thread::spawn(move || {
        if cfg.resources.prevent_sleep {
            sys::keep_awake(true);
        }
        let r = execute(&job, &cfg, &db_path, action, batch_id);
        sys::keep_awake(false);
        job.end(r);
    });
    Ok(())
}

struct Item {
    path: String,
    size: i64,
    state: i64,
}

fn set_item(conn: &Connection, batch: i64, path: &str, state: i64, err: Option<&str>) {
    let _ = conn.execute("UPDATE quarantine_items SET state=?3, err=?4 WHERE batch_id=?1 AND path=?2", params![batch, path, state, err]);
}

fn set_files(conn: &Connection, camera: i64, path: &str, missing: i64) {
    let _ = conn.execute("UPDATE files SET missing=?3 WHERE camera_id=?1 AND path=?2", params![camera, path, missing]);
}

/// Runs one batch to the end (or to a stop). The caller guarantees a state check was done by `start`.
pub fn execute(job: &StageJob, cfg: &Config, db_path: &Path, action: Action, batch: i64) -> Result<(), String> {
    let conn = db::open(db_path).map_err(|e| e.to_string())?;
    let e2s = |x: rusqlite::Error| x.to_string();
    let (camera_id, block_id, dry_batch): (i64, Option<i64>, i64) =
        conn.query_row("SELECT camera_id,block_id,dry FROM quarantine_batches WHERE id=?1", [batch], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).map_err(e2s)?;
    let camera: String = conn.query_row("SELECT name FROM cameras WHERE id=?1", [camera_id], |r| r.get(0)).map_err(e2s)?;
    let paths = Paths::new(cfg, &camera, batch)?;
    let convert = is_convert_batch(&conn, batch);
    let live = cfg.cleanup.is_live() && dry_batch == 0;
    if !live && action != Action::Apply {
        // Restore and purge only exist for live batches; in dry mode they just report.
    }
    let want = match action {
        Action::Apply => PLANNED,
        Action::Restore | Action::Purge => MOVED,
    };
    let items: Vec<Item> = conn
        .prepare("SELECT path,size,state FROM quarantine_items WHERE batch_id=?1 AND state=?2 ORDER BY path")
        .and_then(|mut s| s.query_map(params![batch, want], |r| Ok(Item { path: r.get(0)?, size: r.get(1)?, state: r.get(2)? }))?.collect::<Result<_, _>>())
        .map_err(e2s)?;
    let dry = !cfg.cleanup.is_live();
    if action == Action::Apply && dry != (dry_batch == 1) {
        return Err("Режим карантина изменился после одобрения: одобрите блок заново".into());
    }
    if !dry && !share_alive(&paths.root) && !wait_for_share(job, &paths.root) {
        return Ok(());
    }
    if !dry {
        conn.execute(
            "UPDATE quarantine_batches SET state=?2 WHERE id=?1",
            params![batch, match action { Action::Apply => "moving", Action::Restore => "restoring", Action::Purge => "purging" }],
        )
        .map_err(e2s)?;
        if action == Action::Apply {
            write_manifest(&conn, &paths, batch, block_id, false).map_err(|e| format!("манифест на шаре: {e}"))?;
        }
    }

    let (mut ok, mut bytes, mut errors, mut would) = (0i64, 0i64, 0i64, 0i64);
    let mut last_err = String::new();
    for it in &items {
        if job.cancelled() {
            break;
        }
        let Some(rel) = safe_rel(&it.path) else {
            set_item(&conn, batch, &it.path, ERROR, Some("небезопасный путь"));
            errors += 1;
            job.tick(0, false, Some(format!("{}: небезопасный путь", it.path)));
            continue;
        };
        let (src, dst) = (paths.source(&rel), paths.target(&rel));
        let outcome = loop {
            let r = match action {
                Action::Apply => apply_one(&src, &dst, it.size, dry),
                Action::Restore if convert => match crate::convert::before_restore(&conn, cfg, camera_id, &it.path, dry) {
                    Ok(()) => restore_one(&src, &dst, dry),
                    Err(e) => Outcome::Error(e),
                },
                Action::Restore => restore_one(&src, &dst, dry),
                Action::Purge => purge_one(&dst, dry),
            };
            if let Outcome::Error(e) = &r {
                if !dry && !share_alive(&paths.root) {
                    if !wait_for_share(job, &paths.root) {
                        return Ok(()); // stopped: the batch stays resumable
                    }
                    let _ = e;
                    continue;
                }
            }
            break r;
        };
        match outcome {
            Outcome::Done => {
                ok += 1;
                bytes += it.size;
                if dry {
                    would += 1;
                } else {
                    match action {
                        Action::Apply => {
                            set_item(&conn, batch, &it.path, MOVED, None);
                            set_files(&conn, camera_id, &it.path, 2);
                        }
                        Action::Restore => {
                            set_item(&conn, batch, &it.path, RESTORED, None);
                            if convert {
                                crate::convert::after_restore(&conn, camera_id, &it.path, it.size);
                            } else {
                                set_files(&conn, camera_id, &it.path, 0);
                            }
                        }
                        Action::Purge => {
                            set_item(&conn, batch, &it.path, PURGED, None);
                            // A re-encoded clip's path now holds the NEW file: the index row stays.
                            if !convert {
                                set_files(&conn, camera_id, &it.path, 1);
                            }
                        }
                    }
                }
                job.tick(0, true, None);
            }
            Outcome::Gone => {
                errors += 1;
                last_err = format!("{}: файла нет на месте", it.path);
                if !dry {
                    set_item(&conn, batch, &it.path, if action == Action::Purge { PURGED } else { GONE }, Some("файла нет на месте"));
                    if !convert {
                        set_files(&conn, camera_id, &it.path, 1);
                    }
                }
                job.tick(0, false, Some(last_err.clone()));
            }
            Outcome::Changed => {
                errors += 1;
                last_err = format!("{}: размер не совпал с индексом, не тронут", it.path);
                if !dry {
                    set_item(&conn, batch, &it.path, CHANGED, Some("размер изменился после индекса"));
                }
                job.tick(0, false, Some(last_err.clone()));
            }
            Outcome::Error(e) => {
                errors += 1;
                last_err = format!("{}: {e}", it.path);
                if !dry {
                    // A failed restore / purge leaves the file in quarantine: it stays "moved" so it can be retried.
                    set_item(&conn, batch, &it.path, if action == Action::Apply { ERROR } else { MOVED }, Some(&e));
                }
                job.tick(0, false, Some(last_err.clone()));
            }
        }
        let _ = it.state;
    }
    let stopped = job.cancelled();
    finish(&conn, cfg, &paths, action, batch, block_id, camera_id, dry, stopped, ok, bytes, errors, would, &last_err)
}

#[allow(clippy::too_many_arguments)]
fn finish(conn: &Connection, cfg: &Config, paths: &Paths, action: Action, batch: i64, block_id: Option<i64>, camera_id: i64, dry: bool, stopped: bool, _ok: i64, bytes: i64, errors: i64, would: i64, last_err: &str) -> Result<(), String> {
    let e2s = |x: rusqlite::Error| x.to_string();
    let now = db::now();
    if dry {
        let verb = match action { Action::Apply => "перенесено бы", Action::Restore => "возвращено бы", Action::Purge => "удалено бы" };
        let note = format!("Сухой прогон: {verb} {would} клипов, {} МиБ; не прошли проверку: {errors}. Ничего не изменено. {last_err}", bytes / (1 << 20));
        if action == Action::Apply {
            conn.execute("UPDATE quarantine_batches SET state='dry', note=?2, moved=?3, moved_bytes=?4, errors=?5, done_at=?6 WHERE id=?1", params![batch, note, would, bytes, errors, now]).map_err(e2s)?;
        } else {
            conn.execute("UPDATE quarantine_batches SET note=?2 WHERE id=?1", params![batch, note]).map_err(e2s)?;
        }
        return Ok(());
    }
    let counts = |state: i64| -> i64 { conn.query_row("SELECT count(*) FROM quarantine_items WHERE batch_id=?1 AND state=?2", params![batch, state], |r| r.get(0)).unwrap_or(0) };
    let moved_now = counts(MOVED);
    let moved_bytes: i64 = conn.query_row("SELECT coalesce(sum(size),0) FROM quarantine_items WHERE batch_id=?1 AND state=?2", params![batch, MOVED], |r| r.get(0)).unwrap_or(0);
    let bad: i64 = conn.query_row("SELECT count(*) FROM quarantine_items WHERE batch_id=?1 AND err IS NOT NULL", [batch], |r| r.get(0)).unwrap_or(0);
    match action {
        Action::Apply => {
            let pending = counts(PLANNED);
            let state = if stopped || pending > 0 { "moving" } else { "done" };
            let purge_after = now + cfg.archive.purge_after_days as i64 * 86400;
            conn.execute(
                "UPDATE quarantine_batches SET state=?2, moved=?3, moved_bytes=?4, errors=?5, done_at=CASE WHEN ?2='done' THEN ?6 ELSE done_at END, purge_after=?7, note=?8 WHERE id=?1",
                params![batch, state, moved_now, moved_bytes, bad, now, purge_after, last_err],
            )
            .map_err(e2s)?;
            if !stopped {
                indexer::rebuild_summary(conn, camera_id).map_err(e2s)?;
                write_manifest(conn, paths, batch, block_id, true).map_err(|e| format!("манифест на шаре: {e}"))?;
            }
        }
        Action::Restore => {
            let left = counts(MOVED);
            let state = if stopped { "restoring" } else if left > 0 { "done" } else { "restored" };
            conn.execute("UPDATE quarantine_batches SET state=?2, moved=?3, moved_bytes=?4, errors=?5, restored_at=CASE WHEN ?2='restored' THEN ?6 ELSE restored_at END, note=?7 WHERE id=?1", params![batch, state, moved_now, moved_bytes, bad, now, last_err]).map_err(e2s)?;
            if !stopped {
                indexer::rebuild_summary(conn, camera_id).map_err(e2s)?;
            }
            if state == "restored" {
                if let Some(b) = block_id {
                    conn.execute("UPDATE blocks SET status='restored' WHERE id=?1", [b]).map_err(e2s)?;
                }
                let _ = std::fs::remove_file(paths.batch_dir.join("manifest.json"));
                remove_empty_dirs(&paths.batch_dir);
            }
        }
        Action::Purge => {
            let left = counts(MOVED);
            let state = if stopped { "purging" } else if left > 0 { "done" } else { "purged" };
            conn.execute("UPDATE quarantine_batches SET state=?2, moved=?3, moved_bytes=?4, errors=?5, purged_at=CASE WHEN ?2='purged' THEN ?6 ELSE purged_at END, note=?7 WHERE id=?1", params![batch, state, moved_now, moved_bytes, bad, now, last_err]).map_err(e2s)?;
            if state == "purged" {
                if let Some(b) = block_id {
                    conn.execute("UPDATE blocks SET status='purged' WHERE id=?1", [b]).map_err(e2s)?;
                }
                // Keep what was purged in the totals: moved/moved_bytes count the PURGED items.
                let purged: i64 = counts(PURGED);
                let purged_bytes: i64 = conn.query_row("SELECT coalesce(sum(size),0) FROM quarantine_items WHERE batch_id=?1 AND state=?2", params![batch, PURGED], |r| r.get(0)).unwrap_or(0);
                conn.execute("UPDATE quarantine_batches SET moved=?2, moved_bytes=?3 WHERE id=?1", params![batch, purged, purged_bytes]).map_err(e2s)?;
                let _ = std::fs::remove_file(paths.batch_dir.join("manifest.json"));
                remove_empty_dirs(&paths.batch_dir);
                indexer::rebuild_summary(conn, camera_id).map_err(e2s)?;
            }
        }
    }
    Ok(())
}

enum Outcome {
    Done,
    Gone,
    Changed,
    Error(String),
}

/// Moves `src` into the quarantine. A leftover of an interrupted run (file already at `dst`) counts as moved.
fn apply_one(src: &Path, dst: &Path, size: i64, dry: bool) -> Outcome {
    match std::fs::metadata(src) {
        Ok(m) if m.is_file() => {
            if m.len() as i64 != size {
                return Outcome::Changed;
            }
            if dry {
                return Outcome::Done;
            }
            if let Some(dir) = dst.parent() {
                if let Err(e) = std::fs::create_dir_all(dir) {
                    return Outcome::Error(format!("папка карантина: {e}"));
                }
            }
            if dst.exists() {
                return Outcome::Error("в карантине уже есть файл с таким именем".into());
            }
            match std::fs::rename(src, dst) {
                Ok(()) => Outcome::Done,
                Err(e) => Outcome::Error(e.to_string()),
            }
        }
        Ok(_) => Outcome::Error("это не файл".into()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => match std::fs::metadata(dst) {
            Ok(m) if m.is_file() && m.len() as i64 == size => Outcome::Done, // moved before a crash
            _ => Outcome::Gone,
        },
        Err(e) => Outcome::Error(e.to_string()),
    }
}

/// `src` is the original place, `dst` the quarantine copy: moves it back.
fn restore_one(orig: &Path, quarantined: &Path, dry: bool) -> Outcome {
    match std::fs::metadata(quarantined) {
        Ok(m) if m.is_file() => {
            if orig.exists() {
                return Outcome::Error("на старом месте уже лежит файл".into());
            }
            if dry {
                return Outcome::Done;
            }
            if let Some(dir) = orig.parent() {
                if let Err(e) = std::fs::create_dir_all(dir) {
                    return Outcome::Error(format!("папка камеры: {e}"));
                }
            }
            match std::fs::rename(quarantined, orig) {
                Ok(()) => Outcome::Done,
                Err(e) => Outcome::Error(e.to_string()),
            }
        }
        Ok(_) => Outcome::Error("это не файл".into()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Outcome::Gone,
        Err(e) => Outcome::Error(e.to_string()),
    }
}

fn purge_one(quarantined: &Path, dry: bool) -> Outcome {
    match std::fs::metadata(quarantined) {
        Ok(m) if m.is_file() => {
            if dry {
                return Outcome::Done;
            }
            match std::fs::remove_file(quarantined) {
                Ok(()) => Outcome::Done,
                Err(e) => Outcome::Error(e.to_string()),
            }
        }
        Ok(_) => Outcome::Error("это не файл".into()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Outcome::Gone,
        Err(e) => Outcome::Error(e.to_string()),
    }
}

/// Removes empty folders below `dir` and `dir` itself when it ends up empty. Never touches files.
fn remove_empty_dirs(dir: &Path) -> bool {
    let Ok(rd) = std::fs::read_dir(dir) else { return false };
    let mut empty = true;
    for e in rd.flatten() {
        let p = e.path();
        if e.file_type().map(|t| t.is_dir()).unwrap_or(false) {
            if !remove_empty_dirs(&p) {
                empty = false;
            }
        } else {
            empty = false;
        }
    }
    empty && std::fs::remove_dir(dir).is_ok()
}

/// The manifest next to the files: enough to restore by hand if the database is lost.
fn write_manifest(conn: &Connection, paths: &Paths, batch: i64, block_id: Option<i64>, final_: bool) -> Result<(), String> {
    let e2s = |x: rusqlite::Error| x.to_string();
    let items: Vec<Value> = conn
        .prepare("SELECT path,size,ts,state FROM quarantine_items WHERE batch_id=?1 AND (?2=0 OR state=1) ORDER BY path")
        .and_then(|mut s| s.query_map(params![batch, final_ as i64], |r| Ok(json!({ "path": r.get::<_, String>(0)?, "size": r.get::<_, i64>(1)?, "ts": r.get::<_, i64>(2)?, "state": r.get::<_, i64>(3)? })))?.collect::<Result<_, _>>())
        .map_err(e2s)?;
    let doc = json!({
        "camclean_manifest": 1, "camera": paths.camera, "batch": batch, "block": block_id, "complete": final_,
        "written": db::now(), "how_to_restore": "move each file from this folder back to <share>/<camera>/<path>",
        "items": items,
    });
    std::fs::create_dir_all(&paths.batch_dir).map_err(|e| e.to_string())?;
    let tmp = paths.batch_dir.join("manifest.json.tmp");
    std::fs::write(&tmp, serde_json::to_vec(&doc).map_err(|e| e.to_string())?).map_err(|e| e.to_string())?;
    std::fs::rename(&tmp, paths.batch_dir.join("manifest.json")).map_err(|e| e.to_string())
}

// ---------------------------------------------------------------- screens

pub fn list(conn: &Connection) -> rusqlite::Result<Vec<Value>> {
    let mut st = conn.prepare(
        "SELECT q.id,q.block_id,c.name,q.state,q.dry,q.dir,q.clips,q.bytes,q.moved,q.moved_bytes,q.errors,q.created,q.done_at,q.purge_after,q.purged_at,q.restored_at,q.note,b.role,b.kind,b.t0,b.t1,q.kind
         FROM quarantine_batches q JOIN cameras c ON c.id=q.camera_id LEFT JOIN blocks b ON b.id=q.block_id ORDER BY q.id DESC LIMIT 300",
    )?;
    let v = st
        .query_map([], |r| {
            Ok(json!({
                "id": r.get::<_, i64>(0)?, "block_id": r.get::<_, Option<i64>>(1)?, "camera": r.get::<_, String>(2)?, "state": r.get::<_, String>(3)?, "dry": r.get::<_, i64>(4)? == 1,
                "dir": r.get::<_, String>(5)?, "clips": r.get::<_, i64>(6)?, "bytes": r.get::<_, i64>(7)?, "moved": r.get::<_, i64>(8)?, "moved_bytes": r.get::<_, i64>(9)?,
                "errors": r.get::<_, i64>(10)?, "created": r.get::<_, i64>(11)?, "done_at": r.get::<_, Option<i64>>(12)?, "purge_after": r.get::<_, Option<i64>>(13)?,
                "purged_at": r.get::<_, Option<i64>>(14)?, "restored_at": r.get::<_, Option<i64>>(15)?, "note": r.get::<_, String>(16)?,
                "role": r.get::<_, Option<String>>(17)?, "kind": r.get::<_, Option<String>>(18)?, "t0": r.get::<_, Option<i64>>(19)?, "t1": r.get::<_, Option<i64>>(20)?,
                "batch_kind": r.get::<_, String>(21)?,
            }))
        })?
        .collect::<Result<_, _>>();
    v
}

// ---------------------------------------------------------------- batches of re-encoded clips (stage M6)

pub fn is_convert_batch(conn: &Connection, batch: i64) -> bool {
    conn.query_row("SELECT kind FROM quarantine_batches WHERE id=?1", [batch], |r| r.get::<_, String>(0)).map(|k| k == "convert").unwrap_or(false)
}

/// `<share>/<quarantine>/<camera>/b<N>` for a batch of the converter (names checked like everywhere here).
pub fn convert_batch_dir(cfg: &Config, camera: &str, batch: i64) -> Result<PathBuf, String> {
    Ok(Paths::new(cfg, camera, batch)?.batch_dir)
}

/// The open batch of the converter for a camera, or a new one. Live mode only.
pub fn convert_batch_open(conn: &Connection, cfg: &Config, camera_id: i64, camera: &str) -> Result<i64, String> {
    let e2s = |x: rusqlite::Error| x.to_string();
    if let Ok(id) = conn.query_row("SELECT id FROM quarantine_batches WHERE camera_id=?1 AND kind='convert' AND state='moving' ORDER BY id DESC LIMIT 1", [camera_id], |r| r.get::<_, i64>(0)) {
        Paths::new(cfg, camera, id)?;
        return Ok(id);
    }
    conn.execute(
        "INSERT INTO quarantine_batches(block_id,camera_id,state,dry,dir,clips,bytes,created,kind) VALUES(NULL,?1,'moving',0,'',0,0,?2,'convert')",
        params![camera_id, db::now()],
    )
    .map_err(e2s)?;
    let id = conn.last_insert_rowid();
    Paths::new(cfg, camera, id)?; // validates the folder names
    conn.execute("UPDATE quarantine_batches SET dir=?2 WHERE id=?1", params![id, format!("{}/{}/b{}", cfg.archive.quarantine, camera, id)]).map_err(e2s)?;
    Ok(id)
}

/// Records one original of the batch (`state` 0 = about to move, 1 = moved).
pub fn convert_batch_item(conn: &Connection, batch: i64, camera_id: i64, path: &str, size: i64, ts: i64, state: i64) -> Result<(), String> {
    conn.execute("INSERT OR REPLACE INTO quarantine_items(batch_id,camera_id,path,size,ts,state) VALUES(?1,?2,?3,?4,?5,?6)", params![batch, camera_id, path, size, ts, state]).map_err(|e| e.to_string())?;
    Ok(())
}

/// Totals, manifest on the share and the purge date. A batch with nothing moved is dropped.
pub fn convert_batch_close(conn: &Connection, cfg: &Config, batch: i64, camera: &str) -> Result<(), String> {
    let e2s = |x: rusqlite::Error| x.to_string();
    let (n, bytes): (i64, i64) = conn.query_row("SELECT count(*), coalesce(sum(size),0) FROM quarantine_items WHERE batch_id=?1 AND state=1", [batch], |r| Ok((r.get(0)?, r.get(1)?))).map_err(e2s)?;
    let pending: i64 = conn.query_row("SELECT count(*) FROM quarantine_items WHERE batch_id=?1 AND state=0", [batch], |r| r.get(0)).map_err(e2s)?;
    if n == 0 && pending == 0 {
        conn.execute("DELETE FROM quarantine_batches WHERE id=?1", [batch]).map_err(e2s)?;
        let _ = std::fs::remove_dir(Paths::new(cfg, camera, batch)?.batch_dir);
        return Ok(());
    }
    let now = db::now();
    // `clips`/`bytes` = what the batch holds now; an item still at 0 is a swap that must be recovered by the converter.
    conn.execute(
        "UPDATE quarantine_batches SET state=?2, clips=?3, bytes=?4, moved=?3, moved_bytes=?4, done_at=?5, purge_after=?6 WHERE id=?1",
        params![batch, if pending > 0 { "moving" } else { "done" }, n + pending, bytes, now, now + cfg.archive.purge_after_days as i64 * 86400],
    )
    .map_err(e2s)?;
    let paths = Paths::new(cfg, camera, batch)?;
    write_manifest(conn, &paths, batch, None, pending == 0).map_err(|e| format!("манифест на шаре: {e}"))
}

/// Batches whose quarantine time is over.
pub fn due(conn: &Connection) -> rusqlite::Result<Vec<i64>> {
    conn.prepare("SELECT id FROM quarantine_batches WHERE state='done' AND dry=0 AND purge_after IS NOT NULL AND purge_after<=?1 ORDER BY id")?.query_map([db::now()], |r| r.get(0))?.collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Sandbox {
        dir: PathBuf,
    }
    impl Sandbox {
        fn new(tag: &str) -> Sandbox {
            let dir = std::env::temp_dir().join(format!("camclean-test-{tag}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(dir.join("share/camA/2022Y08M14D21H")).unwrap();
            Sandbox { dir }
        }
        fn cfg(&self, live: bool) -> Config {
            let mut c = Config::default();
            c.archive.root = self.dir.join("share").display().to_string();
            c.cleanup.mode = if live { "live".into() } else { "dry".into() };
            c.resources.prevent_sleep = false;
            c
        }
        fn db(&self) -> PathBuf {
            self.dir.join("t.sqlite")
        }
    }
    impl Drop for Sandbox {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    /// A camera with `n` clips on disk and in the index, and one block holding all of them.
    fn world(sb: &Sandbox, n: usize) -> (Connection, i64) {
        let conn = db::open(&sb.db()).unwrap();
        conn.execute("INSERT INTO cameras(id,name) VALUES(1,'camA')", []).unwrap();
        conn.execute("INSERT INTO blocks(id,camera_id,epoch_id,role,kind,t0,t1,clips,bytes,reason,status,params,method,created) VALUES(1,1,1,'nursery','static',0,100,?1,?2,'t','new','p','b1',0)", params![n as i64, n as i64 * 10]).unwrap();
        for i in 0..n {
            let rel = format!("2022Y08M14D21H/{i:02}M00S00.mp4");
            std::fs::write(sb.dir.join("share/camA").join(&rel), vec![7u8; 10]).unwrap();
            conn.execute("INSERT INTO files(camera_id,path,top,size,ts,ts_src,seen_run,missing) VALUES(1,?1,'2022Y08M14D21H',10,?2,0,1,0)", params![rel, i as i64 * 60]).unwrap();
            conn.execute("INSERT INTO block_clips(block_id,camera_id,path,ts,size,keep,marked) VALUES(1,1,?1,?2,10,0,0)", params![rel, i as i64 * 60]).unwrap();
        }
        (conn, 1)
    }

    fn run(sb: &Sandbox, cfg: &Config, action: Action, batch: i64) -> Result<(), String> {
        let job = StageJob::default();
        job.begin(action.name(), 1, 0, vec![Unit::default()]).unwrap();
        execute(&job, cfg, &sb.db(), action, batch)
    }

    fn on_share(sb: &Sandbox, rel: &str) -> bool {
        sb.dir.join("share/camA").join(rel).exists()
    }
    fn in_quarantine(sb: &Sandbox, batch: i64, rel: &str) -> bool {
        sb.dir.join(format!("share/_camclean_quarantine/camA/b{batch}")).join(rel).exists()
    }

    #[test]
    fn dry_mode_touches_nothing_and_keeps_the_decision_for_learning() {
        let sb = Sandbox::new("dry");
        let (conn, block) = world(&sb, 5);
        let cfg = sb.cfg(false);
        let batch = plan(&conn, &cfg, block, false, "").unwrap();
        run(&sb, &cfg, Action::Apply, batch).unwrap();
        for i in 0..5 {
            assert!(on_share(&sb, &format!("2022Y08M14D21H/{i:02}M00S00.mp4")));
        }
        assert!(!sb.dir.join("share/_camclean_quarantine").exists(), "no folder is created on the share");
        let (state, note): (String, String) = conn.query_row("SELECT state,note FROM quarantine_batches WHERE id=?1", [batch], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        assert_eq!(state, "dry");
        assert!(note.contains("Ничего не изменено"), "{note}");
        let status: String = conn.query_row("SELECT status FROM blocks WHERE id=1", [], |r| r.get(0)).unwrap();
        assert_eq!(status, "new", "a dry run does not close the block");
        let (live, dry): (i64, i64) = conn.query_row("SELECT coalesce(sum(dry=0),0), coalesce(sum(dry=1),0) FROM decisions", [], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        assert_eq!((live, dry), (0, 1), "the dry approval is kept for learning only");
        let missing: i64 = conn.query_row("SELECT count(*) FROM files WHERE missing<>0", [], |r| r.get(0)).unwrap();
        assert_eq!(missing, 0);
    }

    #[test]
    fn an_approval_waits_can_be_taken_back_and_then_moves_without_a_second_decision() {
        let sb = Sandbox::new("wait");
        let (conn, block) = world(&sb, 5);
        let status = |c: &Connection| c.query_row("SELECT status FROM blocks WHERE id=1", [], |r| r.get::<_, String>(0)).unwrap();
        let decisions = |c: &Connection| c.query_row("SELECT count(*) FROM decisions", [], |r| r.get::<_, i64>(0)).unwrap();
        crate::blocks::approve(&conn, block, false, true).unwrap();
        assert_eq!((status(&conn).as_str(), decisions(&conn)), ("approved", 1));
        assert!(crate::blocks::approve(&conn, block, false, true).is_err(), "decided once");
        crate::blocks::undo(&conn, block).unwrap();
        assert_eq!((status(&conn).as_str(), decisions(&conn)), ("new", 0));
        crate::blocks::approve(&conn, block, false, true).unwrap();
        // the training mode refuses to move anything
        let job = Arc::new(StageJob::default());
        assert!(start_approved(job.clone(), sb.cfg(false), sb.db(), None).unwrap_err().contains("Учебный"));
        assert!(on_share(&sb, "2022Y08M14D21H/00M00S00.mp4"));
        // a fox turned up after the approval: its clip stays
        conn.execute("INSERT INTO detect(camera_id,path,ts,epoch_id,hash,model,mode,state,verdict,at) VALUES(1,'2022Y08M14D21H/03M00S00.mp4',0,1,'h','m',0,1,'animal',0)", []).unwrap();
        assert_eq!(start_approved(job.clone(), sb.cfg(true), sb.db(), Some(1)).unwrap(), 1);
        while job.running() {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let st = job.snapshot();
        assert!(st.error.is_empty(), "{}", st.error);
        assert!(on_share(&sb, "2022Y08M14D21H/03M00S00.mp4") && !on_share(&sb, "2022Y08M14D21H/00M00S00.mp4"));
        assert_eq!((status(&conn).as_str(), decisions(&conn)), ("quarantined", 1));
        assert!(crate::blocks::undo(&conn, block).unwrap_err().contains("карантина"));
    }

    #[test]
    fn live_apply_restore_and_purge_round_trip() {
        let sb = Sandbox::new("live");
        let (conn, block) = world(&sb, 6);
        let cfg = sb.cfg(true);
        // the user marks one clip: it must stay
        conn.execute("UPDATE block_clips SET marked=1 WHERE path='2022Y08M14D21H/02M00S00.mp4'", []).unwrap();
        let batch = plan(&conn, &cfg, block, true, "").unwrap();
        run(&sb, &cfg, Action::Apply, batch).unwrap();
        assert!(on_share(&sb, "2022Y08M14D21H/02M00S00.mp4"), "the marked clip stays");
        assert!(!on_share(&sb, "2022Y08M14D21H/00M00S00.mp4") && in_quarantine(&sb, batch, "2022Y08M14D21H/00M00S00.mp4"));
        assert!(sb.dir.join(format!("share/_camclean_quarantine/camA/b{batch}/manifest.json")).exists());
        let (state, moved): (String, i64) = conn.query_row("SELECT state,moved FROM quarantine_batches WHERE id=?1", [batch], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        assert_eq!((state.as_str(), moved), ("done", 5));
        let missing: i64 = conn.query_row("SELECT count(*) FROM files WHERE missing=2", [], |r| r.get(0)).unwrap();
        assert_eq!(missing, 5);
        let cam_files: i64 = conn.query_row("SELECT files FROM cameras WHERE id=1", [], |r| r.get(0)).unwrap();
        assert_eq!(cam_files, 1, "the index no longer counts what is in quarantine");
        let status: String = conn.query_row("SELECT status FROM blocks WHERE id=1", [], |r| r.get(0)).unwrap();
        assert_eq!(status, "quarantined");
        let action: String = conn.query_row("SELECT action FROM decisions", [], |r| r.get(0)).unwrap();
        assert_eq!(action, "approve_except");

        // restore
        run(&sb, &cfg, Action::Restore, batch).unwrap();
        for i in 0..6 {
            assert!(on_share(&sb, &format!("2022Y08M14D21H/{i:02}M00S00.mp4")), "clip {i} is back");
        }
        assert!(!sb.dir.join("share/_camclean_quarantine/camA/b1").exists(), "empty quarantine folders are cleaned up");
        let (state, files): (String, i64) = conn.query_row("SELECT (SELECT state FROM quarantine_batches WHERE id=?1), (SELECT files FROM cameras WHERE id=1)", [batch], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        assert_eq!((state.as_str(), files), ("restored", 6));
        let status: String = conn.query_row("SELECT status FROM blocks WHERE id=1", [], |r| r.get(0)).unwrap();
        assert_eq!(status, "restored");
    }

    #[test]
    fn purge_deletes_only_quarantined_files() {
        let sb = Sandbox::new("purge");
        let (conn, block) = world(&sb, 4);
        let cfg = sb.cfg(true);
        let batch = plan(&conn, &cfg, block, false, "").unwrap();
        run(&sb, &cfg, Action::Apply, batch).unwrap();
        std::fs::write(sb.dir.join("share/camA/precious.mp4"), b"keep me").unwrap();
        run(&sb, &cfg, Action::Purge, batch).unwrap();
        assert!(!in_quarantine(&sb, batch, "2022Y08M14D21H/00M00S00.mp4"));
        assert!(sb.dir.join("share/camA/precious.mp4").exists(), "everything else is untouched");
        assert!(!sb.dir.join(format!("share/_camclean_quarantine/camA/b{batch}")).exists());
        let (state, moved): (String, i64) = conn.query_row("SELECT state,moved FROM quarantine_batches WHERE id=?1", [batch], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        assert_eq!((state.as_str(), moved), ("purged", 4));
        let gone: i64 = conn.query_row("SELECT count(*) FROM files WHERE missing=1", [], |r| r.get(0)).unwrap();
        assert_eq!(gone, 4);
    }

    #[test]
    fn a_file_that_changed_since_the_index_is_not_moved() {
        let sb = Sandbox::new("changed");
        let (conn, block) = world(&sb, 3);
        std::fs::write(sb.dir.join("share/camA/2022Y08M14D21H/01M00S00.mp4"), vec![1u8; 999]).unwrap();
        let cfg = sb.cfg(true);
        let batch = plan(&conn, &cfg, block, false, "").unwrap();
        run(&sb, &cfg, Action::Apply, batch).unwrap();
        assert!(on_share(&sb, "2022Y08M14D21H/01M00S00.mp4"));
        let errs: i64 = conn.query_row("SELECT errors FROM quarantine_batches WHERE id=?1", [batch], |r| r.get(0)).unwrap();
        assert_eq!(errs, 1);
    }

    #[test]
    fn an_interrupted_move_is_recognised_on_resume() {
        let sb = Sandbox::new("resume");
        let (conn, block) = world(&sb, 3);
        let cfg = sb.cfg(true);
        let batch = plan(&conn, &cfg, block, false, "").unwrap();
        // simulate a crash right after the rename of the first clip, before the database was told
        let rel = "2022Y08M14D21H/00M00S00.mp4";
        let q = sb.dir.join(format!("share/_camclean_quarantine/camA/b{batch}")).join(rel);
        std::fs::create_dir_all(q.parent().unwrap()).unwrap();
        std::fs::rename(sb.dir.join("share/camA").join(rel), &q).unwrap();
        run(&sb, &cfg, Action::Apply, batch).unwrap();
        let moved: i64 = conn.query_row("SELECT count(*) FROM quarantine_items WHERE batch_id=?1 AND state=1", [batch], |r| r.get(0)).unwrap();
        assert_eq!(moved, 3);
    }

    #[test]
    fn dangerous_paths_are_refused() {
        for bad in ["", "../x.mp4", "a/../b.mp4", "/abs.mp4", "C:/x.mp4", "a//b.mp4", "a\\b.mp4", "./a.mp4", "a/."] {
            assert!(safe_rel(bad).is_none(), "{bad:?}");
        }
        assert!(safe_rel("2022Y08M14D21H/16M37S03.mp4").is_some());
        assert!(plain_name("_camclean_quarantine") && !plain_name("a/b") && !plain_name("..") && !plain_name("") && !plain_name("C:"));
    }

    #[test]
    fn a_block_cannot_be_planned_twice_and_a_bad_quarantine_name_is_refused() {
        let sb = Sandbox::new("twice");
        let (conn, block) = world(&sb, 2);
        let mut cfg = sb.cfg(true);
        cfg.archive.quarantine = "../outside".into();
        assert!(Paths::new(&cfg, "camA", 1).is_err());
        cfg.archive.quarantine = "_camclean_quarantine".into();
        let b = plan(&conn, &cfg, block, false, "").unwrap();
        assert!(plan(&conn, &cfg, block, false, "").is_err(), "already decided");
        run(&sb, &cfg, Action::Apply, b).unwrap();
        assert!(due(&conn).unwrap().is_empty(), "not due yet");
        conn.execute("UPDATE quarantine_batches SET purge_after=1 WHERE id=?1", [b]).unwrap();
        assert_eq!(due(&conn).unwrap(), vec![b]);
    }
}
