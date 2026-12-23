//! SQLite (WAL). One file; every writer opens its own connection.

use rusqlite::Connection;
use std::path::Path;

/// Current schema version (`PRAGMA user_version`).
pub const SCHEMA_VERSION: i64 = 9;

const SCHEMA_V1: &str = "
CREATE TABLE cameras (
  id INTEGER PRIMARY KEY,
  name TEXT NOT NULL UNIQUE,
  state TEXT NOT NULL DEFAULT 'new',      -- new | scanning | done | incomplete | interrupted | error
  files INTEGER NOT NULL DEFAULT 0,
  bytes INTEGER NOT NULL DEFAULT 0,
  first_ts INTEGER, last_ts INTEGER,
  mtime_files INTEGER NOT NULL DEFAULT 0, -- clips whose time is NOT in the name (file mtime used)
  other_files INTEGER NOT NULL DEFAULT 0, -- not video (snapshots etc.)
  other_bytes INTEGER NOT NULL DEFAULT 0,
  active_days INTEGER NOT NULL DEFAULT 0,
  dense_hours INTEGER NOT NULL DEFAULT 0, -- hours with >= 30 clips (continuous recording)
  dense_clips INTEGER NOT NULL DEFAULT 0,
  dense_bytes INTEGER NOT NULL DEFAULT 0,
  night_bytes INTEGER NOT NULL DEFAULT 0, -- 20:00-07:00
  missing_files INTEGER NOT NULL DEFAULT 0,
  scanned_at INTEGER, scan_secs REAL,
  last_error TEXT
);
CREATE TABLE files (
  camera_id INTEGER NOT NULL,
  path TEXT NOT NULL,                     -- relative to the camera folder, '/' separators
  top TEXT NOT NULL,                      -- first folder under the camera ('' = in the root)
  size INTEGER NOT NULL,
  ts INTEGER NOT NULL,                    -- start, wall clock as if UTC
  ts_src INTEGER NOT NULL,                -- 0 = from the name, 1 = file mtime
  seen_run INTEGER NOT NULL,
  missing INTEGER NOT NULL DEFAULT 0,
  PRIMARY KEY (camera_id, path)
) WITHOUT ROWID;
CREATE INDEX files_ts ON files (camera_id, ts);
CREATE TABLE rollup (
  camera_id INTEGER NOT NULL,
  day INTEGER NOT NULL,                   -- days since 1970-01-01
  hour INTEGER NOT NULL,
  clips INTEGER NOT NULL,
  bytes INTEGER NOT NULL,
  PRIMARY KEY (camera_id, day, hour)
) WITHOUT ROWID;
CREATE TABLE runs (
  id INTEGER PRIMARY KEY,
  kind TEXT NOT NULL,
  started INTEGER NOT NULL,
  finished INTEGER,
  state TEXT NOT NULL,
  note TEXT
);
CREATE TABLE kv (key TEXT PRIMARY KEY, value TEXT NOT NULL);
";

/// M1: one frame per day, epochs and their profiles.
const SCHEMA_V2: &str = "
CREATE TABLE epoch_days (
  camera_id INTEGER NOT NULL,
  day INTEGER NOT NULL,                   -- days since 1970-01-01
  state INTEGER NOT NULL,                 -- 1 = frame taken, 2 = no readable clip that day
  clip TEXT,                              -- clip the frame was taken from (relative path)
  clip_ts INTEGER,                        -- its start time
  clip_size INTEGER,
  edges BLOB,                             -- 64x36 edge map, u8 (scene structure)
  bright REAL,                            -- mean brightness 0..255
  sat REAL,                               -- colour spread 0..255 (about 0 = infrared)
  err TEXT,
  at INTEGER NOT NULL,
  PRIMARY KEY (camera_id, day)
) WITHOUT ROWID;
CREATE TABLE epochs (
  id INTEGER PRIMARY KEY,
  camera_id INTEGER NOT NULL,
  start_day INTEGER NOT NULL,             -- first day of the epoch; the first epoch starts at the camera's first day
  name TEXT NOT NULL DEFAULT '',
  role TEXT NOT NULL DEFAULT '',          -- nursery | garden | coop | trap | room | blocked | test | street | other
  note TEXT NOT NULL DEFAULT '',
  zones TEXT NOT NULL DEFAULT '[]',       -- JSON: [{kind: plausible|noise, points: [[x,y]..]}], relative 0..1
  no_cloud INTEGER NOT NULL DEFAULT 0,    -- user ban on cloud AI (the nursery role bans it always)
  confirmed INTEGER NOT NULL DEFAULT 0,   -- the user confirmed this boundary
  origin TEXT NOT NULL DEFAULT 'auto',    -- first | auto | manual
  score REAL,                             -- similarity across the boundary when it was suggested
  created INTEGER NOT NULL,
  updated INTEGER NOT NULL,
  UNIQUE (camera_id, start_day)
);
CREATE TABLE epoch_rejects (
  camera_id INTEGER NOT NULL,
  day INTEGER NOT NULL,                   -- a suggested boundary the user removed: do not suggest it again
  PRIMARY KEY (camera_id, day)
) WITHOUT ROWID;
";

/// M2: noise masks, per-clip motion, blocks, decisions, quarantine.
/// Additive only: nothing of M0/M1 is changed.
const SCHEMA_V3: &str = "
CREATE TABLE masks (
  epoch_id INTEGER NOT NULL,
  phase INTEGER NOT NULL,                 -- 0 = day (coloured picture), 1 = night (infrared / dark)
  day_from INTEGER NOT NULL,              -- the window's core: clips of these days use this mask
  day_to INTEGER NOT NULL,
  clips INTEGER NOT NULL,                 -- sampled clips of this phase in the (wider) sampling window
  freq BLOB NOT NULL,                     -- 160x90 u8: share of the sampled clips in which the cell kept moving
  bright REAL,                            -- mean brightness 0..255
  dur REAL,                               -- median clip length, seconds
  hash TEXT NOT NULL,                     -- hash of the method, its parameters and the epoch span
  at INTEGER NOT NULL,
  PRIMARY KEY (epoch_id, phase, day_from)
) WITHOUT ROWID;
CREATE TABLE motion (
  id INTEGER PRIMARY KEY,
  camera_id INTEGER NOT NULL,
  path TEXT NOT NULL,                     -- as in files.path
  ts INTEGER NOT NULL,
  size INTEGER NOT NULL,
  epoch_id INTEGER NOT NULL,
  hash TEXT NOT NULL,                     -- method + parameters + zones + masks of the epoch when this was computed
  state INTEGER NOT NULL,                 -- 1 = ok, 2 = bad (ffmpeg failed 3 times), 3 = no usable frame pairs
  phase INTEGER,
  frames INTEGER, dur REAL,
  bright REAL, sat REAL,
  flashes INTEGER,                        -- infrared switches / sudden light changes (> 60 % of the frame at once)
  m_all REAL,                             -- mean share of changed pixels, whole frame (flash pairs left out)
  m_out REAL, m_out_p90 REAL, m_out_max REAL,   -- same outside the noise mask
  blob_max REAL,                          -- largest coherent moving region outside the mask, share of the frame
  zp_max REAL, zblob_max REAL,            -- the same inside the 'plausible' zones (NULL without zones)
  peak REAL,                              -- second of the clip with the most motion outside the mask
  map BLOB,                               -- 32x18 u8: how often each cell moved (outside the mask)
  err TEXT,
  at INTEGER NOT NULL,
  UNIQUE (camera_id, path)
);
CREATE INDEX motion_ts ON motion (camera_id, ts);
CREATE TABLE blocks (
  id INTEGER PRIMARY KEY,
  camera_id INTEGER NOT NULL,
  epoch_id INTEGER NOT NULL,
  role TEXT NOT NULL,
  kind TEXT NOT NULL,                     -- static | calm | coop | whole
  t0 INTEGER NOT NULL, t1 INTEGER NOT NULL,
  clips INTEGER NOT NULL, bytes INTEGER NOT NULL,           -- what is proposed for deletion
  keep_clips INTEGER NOT NULL DEFAULT 0, keep_bytes INTEGER NOT NULL DEFAULT 0,  -- kept on purpose (time-lapse, best clip of a day)
  moving INTEGER NOT NULL DEFAULT 0,      -- clips with a trace of motion outside the mask
  reason TEXT NOT NULL,
  risk TEXT NOT NULL DEFAULT '',          -- '' | needs_detect (people / predators are not checked yet)
  status TEXT NOT NULL DEFAULT 'new',     -- new | later | rejected | quarantined | restored | purged
  params TEXT NOT NULL,
  method TEXT NOT NULL,
  created INTEGER NOT NULL,
  decided INTEGER,
  batch_id INTEGER
);
CREATE INDEX blocks_cam ON blocks (camera_id, status, bytes);
CREATE TABLE block_clips (
  block_id INTEGER NOT NULL,
  camera_id INTEGER NOT NULL,
  path TEXT NOT NULL,
  ts INTEGER NOT NULL,
  size INTEGER NOT NULL,
  keep INTEGER NOT NULL DEFAULT 0,        -- 1 = stays (time-lapse frame, best clip of the day)
  marked INTEGER NOT NULL DEFAULT 0,      -- 1 = the user marked it: not junk
  PRIMARY KEY (block_id, path)
) WITHOUT ROWID;
CREATE INDEX block_clips_path ON block_clips (camera_id, path);
CREATE TABLE decisions (
  id INTEGER PRIMARY KEY,
  block_id INTEGER NOT NULL,
  camera_id INTEGER NOT NULL,
  epoch_id INTEGER NOT NULL,
  action TEXT NOT NULL,                   -- approve | approve_except | reject | later
  reason TEXT NOT NULL DEFAULT '',
  marked INTEGER NOT NULL DEFAULT 0,
  clips INTEGER NOT NULL DEFAULT 0, bytes INTEGER NOT NULL DEFAULT 0,
  features TEXT NOT NULL DEFAULT '{}',    -- JSON: numbers of the block at decision time (for learning, stage M5)
  at INTEGER NOT NULL
);
CREATE TABLE quarantine_batches (
  id INTEGER PRIMARY KEY,
  block_id INTEGER,
  camera_id INTEGER NOT NULL,
  state TEXT NOT NULL,                    -- planned | moving | done | restoring | restored | purging | purged | error | dry
  dry INTEGER NOT NULL DEFAULT 0,
  dir TEXT NOT NULL,                      -- relative to the share root
  clips INTEGER NOT NULL, bytes INTEGER NOT NULL,
  moved INTEGER NOT NULL DEFAULT 0, moved_bytes INTEGER NOT NULL DEFAULT 0,
  errors INTEGER NOT NULL DEFAULT 0,
  created INTEGER NOT NULL,
  done_at INTEGER, purge_after INTEGER, purged_at INTEGER, restored_at INTEGER,
  note TEXT NOT NULL DEFAULT ''
);
CREATE TABLE quarantine_items (
  batch_id INTEGER NOT NULL,
  camera_id INTEGER NOT NULL,
  path TEXT NOT NULL,
  size INTEGER NOT NULL,
  ts INTEGER NOT NULL,
  state INTEGER NOT NULL,                 -- 0 planned, 1 moved, 2 gone from the share, 3 changed since the index, 4 error, 5 restored, 6 purged
  err TEXT,
  PRIMARY KEY (batch_id, path)
) WITHOUT ROWID;
";

/// M3: people / animals found by the detector, and what blocks know about them.
/// Additive only: nothing of M0..M2 is changed.
const SCHEMA_V4: &str = "
CREATE TABLE detect (
  id INTEGER PRIMARY KEY,
  camera_id INTEGER NOT NULL,
  path TEXT NOT NULL,                     -- as in files.path
  ts INTEGER NOT NULL,
  epoch_id INTEGER NOT NULL,
  hash TEXT NOT NULL,                     -- model + parameters + the motion hash of the epoch this was computed with
  model TEXT NOT NULL,                    -- model id (name, size, fingerprint)
  mode INTEGER NOT NULL,                  -- 0 = frames around the motion peak, 1 = frames spread over a quiet clip (empty-room sample)
  state INTEGER NOT NULL,                 -- 1 = ok, 2 = bad (ffmpeg failed), 3 = no frames
  frames INTEGER, ms INTEGER,
  verdict TEXT NOT NULL DEFAULT 'none',   -- person | animal | bird | unsure | none
  cls TEXT, conf REAL, t REAL,            -- the best counted object: class, confidence, second of the clip
  x0 REAL, y0 REAL, x1 REAL, y1 REAL,     -- its box, 0..1 of the frame
  prio INTEGER NOT NULL DEFAULT 9,        -- importance: 1 predator, 2 person, 3 other animal / doubtful, 4 bird, 9 nothing
  person_seen INTEGER NOT NULL DEFAULT 0, -- a person-like box at any confidence >= min, moving or not (empty-room check)
  flags TEXT NOT NULL DEFAULT '',         -- comma list: species | weak | night_blob
  err TEXT,
  at INTEGER NOT NULL,
  UNIQUE (camera_id, path)
);
CREATE INDEX detect_find ON detect (verdict, prio, ts);
CREATE INDEX detect_cam ON detect (camera_id, ts);
CREATE TABLE detections (
  detect_id INTEGER NOT NULL,
  t REAL NOT NULL,                        -- second of the clip
  cls TEXT NOT NULL,
  conf REAL NOT NULL,
  x0 REAL NOT NULL, y0 REAL NOT NULL, x1 REAL NOT NULL, y1 REAL NOT NULL,
  moving REAL,                            -- share of the box (outside the mask) that changed between frames; NULL = not measurable
  in_zone INTEGER NOT NULL,               -- 1 = lies in a plausible area of the epoch (or the epoch has no zones)
  counted INTEGER NOT NULL                -- 1 = moves, lies in a plausible area, confident enough
);
CREATE INDEX detections_d ON detections (detect_id);
ALTER TABLE blocks ADD COLUMN unsure INTEGER NOT NULL DEFAULT 0;           -- clips proposed for deletion that the detector doubts
ALTER TABLE blocks ADD COLUMN pending_detect INTEGER NOT NULL DEFAULT 0;   -- clips with motion not yet checked by the detector
";

/// M4: answers of AI models about doubtful clips, the money spent, the user's own verdicts.
/// Additive only. `detect.verdict` keeps being what the screens and blocks read; the detector's
/// own verdict is kept in `detect.yolo` while an AI answer or the user overrides it.
const SCHEMA_V5: &str = "
CREATE TABLE ai_requests (
  id INTEGER PRIMARY KEY,
  provider TEXT NOT NULL,                 -- ollama | gemini
  model TEXT NOT NULL,
  state TEXT NOT NULL,                    -- sending | batch (in a Gemini batch, waiting) | ok | error | dry (cloud dry run: nothing sent)
  clips INTEGER NOT NULL,
  grid TEXT,                              -- picture sent (file in the cache)
  hash TEXT NOT NULL,                     -- prompt + picture
  tokens_in INTEGER, tokens_out INTEGER,
  est_eur REAL NOT NULL DEFAULT 0,        -- reserved before sending (counts while state = sending)
  cost_eur REAL NOT NULL DEFAULT 0,       -- from the provider's own token counts
  ms INTEGER, err TEXT, at INTEGER NOT NULL
);
CREATE TABLE ai_verdicts (
  id INTEGER PRIMARY KEY,
  camera_id INTEGER NOT NULL,
  path TEXT NOT NULL,
  ts INTEGER NOT NULL,
  epoch_id INTEGER NOT NULL,
  request_id INTEGER,                     -- NULL for the user's own verdicts
  cell INTEGER,                           -- number of the cell in the grid
  provider TEXT NOT NULL,                 -- ollama | gemini | user
  model TEXT NOT NULL,
  pver TEXT NOT NULL,                     -- version of the question
  dhash TEXT NOT NULL,                    -- detector result (detect.hash) the question was about
  cls TEXT NOT NULL,                      -- person | predator | wild | pet | bird | noise | nothing | unclear | reset
  species TEXT, conf REAL,
  text TEXT,                              -- the model's short note: data, shown as text only
  resolved INTEGER NOT NULL DEFAULT 0,    -- 1 = confident enough to replace the detector's 'unsure'
  cost_eur REAL NOT NULL DEFAULT 0,       -- share of the request
  req_hash TEXT NOT NULL,
  at INTEGER NOT NULL
);
CREATE INDEX ai_verdicts_clip ON ai_verdicts (camera_id, path);
ALTER TABLE detect ADD COLUMN src TEXT NOT NULL DEFAULT 'yolo';   -- who decided the verdict: yolo | ollama | gemini | user
ALTER TABLE detect ADD COLUMN yolo TEXT;                          -- JSON of the detector's own verdict while overridden
ALTER TABLE detect ADD COLUMN ai_note TEXT;
ALTER TABLE epochs ADD COLUMN cloud_ok INTEGER NOT NULL DEFAULT 0;  -- rooms / street: the user allowed the cloud
";

/// M5: learning from the user's decisions. Every epoch carries its own method (overrides of the
/// default thresholds, JSON) and a version; the history of versions keeps every change with its
/// diff, so a change can be rolled back. Additive only.
const SCHEMA_V6: &str = "
CREATE TABLE method_versions (
  id INTEGER PRIMARY KEY,
  epoch_id INTEGER NOT NULL,
  ver INTEGER NOT NULL,                   -- 1, 2, ... (0 = the defaults, implicit)
  params TEXT NOT NULL,                   -- JSON: the epoch's overrides after this version
  zones TEXT NOT NULL,                    -- the epoch's zones after this version (a zone change is a version too)
  diff TEXT NOT NULL,                     -- JSON: [{key, label, from, to}]
  note TEXT NOT NULL DEFAULT '',          -- why: the suggestion, rollback, manual edit
  origin TEXT NOT NULL,                   -- suggestion | manual | rollback | zones
  forecast TEXT NOT NULL DEFAULT '{}',    -- what the forecast said when the user pressed the button
  at INTEGER NOT NULL,
  UNIQUE (epoch_id, ver)
);
CREATE TABLE learn_runs (
  id INTEGER PRIMARY KEY,
  epoch_id INTEGER NOT NULL,
  ver INTEGER NOT NULL,                   -- method version the re-run brings the results to
  state TEXT NOT NULL,                    -- running | done | stopped | error
  steps TEXT NOT NULL DEFAULT '[]',       -- JSON: stages run (motion, detect, rejudge, escalate, blocks)
  before TEXT NOT NULL,                   -- JSON: junk proposed before (blocks and clips)
  after TEXT,                             -- JSON: what changed
  started INTEGER NOT NULL, finished INTEGER, note TEXT
);
ALTER TABLE epochs ADD COLUMN method TEXT NOT NULL DEFAULT '{}';
ALTER TABLE epochs ADD COLUMN method_ver INTEGER NOT NULL DEFAULT 0;
ALTER TABLE blocks ADD COLUMN mver INTEGER NOT NULL DEFAULT 0;         -- method version of the epoch when the block was built
ALTER TABLE decisions ADD COLUMN mver INTEGER NOT NULL DEFAULT 0;
ALTER TABLE decisions ADD COLUMN dry INTEGER NOT NULL DEFAULT 0;       -- an approval in the dry-run mode: the user's judgement, nothing moved
ALTER TABLE detections ADD COLUMN geo INTEGER;                         -- 1 = moves, in a plausible area, outside the mask (all but confidence); NULL = older row
";

/// M6: the H.265 converter (its journal, trial runs, per-epoch quality) and the monthly mode.
/// Additive only. `convert_files` keeps the columns of the old converter's `files` table, so its
/// journal on the share (`_h265-journal/convert.sqlite`) can be imported and exported as it is.
const SCHEMA_V7: &str = "
CREATE TABLE convert_files (
  camera_id INTEGER NOT NULL,
  path TEXT NOT NULL,                     -- as in files.path: the ORIGINAL name
  size INTEGER NOT NULL,                  -- size of the original when it was processed
  mtime INTEGER NOT NULL DEFAULT 0,       -- its modification time (unix seconds)
  state TEXT NOT NULL,                    -- done | kept | hevc | gone | conflict | bad | error | changed | swapping | restored | dry
  new_path TEXT,                          -- where the result lies (differs from path when the container changed)
  new_size INTEGER,
  saving REAL,                            -- 1 - new_size / size
  attempts INTEGER NOT NULL DEFAULT 0,
  err TEXT,
  batch_id INTEGER,                       -- quarantine batch holding the original
  ssim REAL, secs REAL,
  src TEXT NOT NULL DEFAULT 'camclean',   -- camclean | legacy (imported from the old converter's journal)
  at INTEGER NOT NULL,
  PRIMARY KEY (camera_id, path)
) WITHOUT ROWID;
CREATE INDEX convert_files_state ON convert_files (camera_id, state);
CREATE TABLE convert_trials (
  id INTEGER PRIMARY KEY,
  epoch_id INTEGER NOT NULL,
  camera_id INTEGER NOT NULL,
  path TEXT NOT NULL,
  qhash TEXT NOT NULL,                    -- quality settings the trial was made with
  state TEXT NOT NULL,                    -- ok | kept | hevc | bad | error
  size INTEGER NOT NULL, new_size INTEGER, saving REAL,
  secs REAL, dur REAL, ssim REAL,
  vcodec TEXT, w INTEGER, h INTEGER, ow INTEGER, oh INTEGER,
  img TEXT,                               -- key of the before/after pictures in cache/convert/trial
  err TEXT,
  at INTEGER NOT NULL
);
CREATE INDEX convert_trials_epoch ON convert_trials (epoch_id, at);
CREATE TABLE monthly_runs (
  id INTEGER PRIMARY KEY,
  started INTEGER NOT NULL, finished INTEGER,
  state TEXT NOT NULL,                    -- running | done | stopped | error
  since TEXT NOT NULL DEFAULT '{}',       -- JSON: camera id -> first day (days since 1970) of the new clips
  steps TEXT NOT NULL DEFAULT '[]',       -- JSON: [{id, label, state, note}]
  plan TEXT NOT NULL DEFAULT '{}',        -- the forecast shown before the start
  card TEXT NOT NULL DEFAULT '{}',        -- what piled up over the month (built after the analysis)
  note TEXT NOT NULL DEFAULT ''
);
ALTER TABLE epochs ADD COLUMN convert TEXT NOT NULL DEFAULT '{}';       -- JSON: the epoch's quality overrides and the `enabled` flag
ALTER TABLE quarantine_batches ADD COLUMN kind TEXT NOT NULL DEFAULT 'block';   -- block | convert (originals of re-encoded clips)
";

/// M4: Gemini Batch mode. A batch is one asynchronous job at Google holding several grid requests
/// (`ai_requests.batch_id`; state `batch` = waiting for the answer, its `est_eur` stays reserved
/// against the budget until the answer arrives). `ai_batch_items` keeps what is needed to write
/// the verdicts after a restart: which clip sat in which cell, in which question version.
/// Additive only.
const SCHEMA_V8: &str = "
CREATE TABLE ai_batches (
  id INTEGER PRIMARY KEY,
  provider TEXT NOT NULL,                 -- gemini
  model TEXT NOT NULL,
  name TEXT,                              -- the job's name at Google (batches/...); NULL until the server accepted it
  state TEXT NOT NULL,                    -- preparing (written, may not have reached Google) | pending | running | ok | error
  remote_state TEXT,                      -- the server's own state word, as last read
  requests INTEGER NOT NULL,
  est_eur REAL NOT NULL DEFAULT 0,        -- reserved at submit (already at the batch price)
  cost_eur REAL NOT NULL DEFAULT 0,       -- real, from the token counts, at the batch price
  discount REAL NOT NULL DEFAULT 1,       -- share of the normal price this batch was priced at
  err TEXT,
  created INTEGER NOT NULL, checked INTEGER, finished INTEGER
);
CREATE INDEX ai_batches_state ON ai_batches (state);
CREATE TABLE ai_batch_items (
  request_id INTEGER NOT NULL,
  cell INTEGER NOT NULL,                  -- 1-based number of the cell in the grid
  camera_id INTEGER NOT NULL,
  path TEXT NOT NULL,
  ts INTEGER NOT NULL,
  epoch_id INTEGER NOT NULL,
  pver TEXT NOT NULL,                     -- version of the question
  dhash TEXT NOT NULL,                    -- detector result the question was about
  min_conf REAL,                          -- the epoch's own threshold (NULL = the global one)
  PRIMARY KEY (request_id, cell)
) WITHOUT ROWID;
CREATE INDEX ai_batch_items_clip ON ai_batch_items (camera_id, path);
ALTER TABLE ai_requests ADD COLUMN batch_id INTEGER;
";

/// The camera path (`flow.rs`): the person gate's memory, AI packs and their answers, suggestions for
/// epochs, films, and approvals that wait for the move. Additive only.
const SCHEMA_V9: &str = "
CREATE TABLE person_checks (              -- the person gate looked at this frame on this PC
  key TEXT PRIMARY KEY,                   -- detector + care + camera + clip + second
  person INTEGER NOT NULL,                -- 1 = a person may be there: the frame never leaves
  at INTEGER NOT NULL
) WITHOUT ROWID;
CREATE TABLE packs (
  id INTEGER PRIMARY KEY,
  camera_id INTEGER NOT NULL,
  kind TEXT NOT NULL,                     -- scenes | clips | blocks
  dir TEXT NOT NULL,                      -- folder name inside [storage] packs
  state TEXT NOT NULL,                    -- building | ready | done | dropped
  items TEXT NOT NULL,                    -- JSON: [{id, ...}] what each picture and cell shows (stays on this PC)
  images INTEGER NOT NULL DEFAULT 0,
  locked INTEGER NOT NULL DEFAULT 0,      -- frames the person gate kept on this PC
  created INTEGER NOT NULL
);
CREATE INDEX packs_cam ON packs (camera_id, kind, state);
CREATE TABLE pack_answers (
  id INTEGER PRIMARY KEY,
  pack_id INTEGER NOT NULL,
  executor TEXT NOT NULL,                 -- claude | gemini | openrouter | ollama
  model TEXT NOT NULL,
  answers TEXT NOT NULL,                  -- JSON, already read and cleaned
  answered INTEGER NOT NULL,              -- how many items of the pack got a usable answer
  tokens_in INTEGER NOT NULL DEFAULT 0, tokens_out INTEGER NOT NULL DEFAULT 0,
  cost_eur REAL NOT NULL DEFAULT 0, ms INTEGER NOT NULL DEFAULT 0,
  hash TEXT NOT NULL,                     -- fingerprint of the answer file: the same file is read once
  at INTEGER NOT NULL
);
CREATE INDEX pack_answers_pack ON pack_answers (pack_id);
CREATE TABLE films (
  id INTEGER PRIMARY KEY,
  camera_id INTEGER NOT NULL,
  kind TEXT NOT NULL,                     -- days (one frame per day) | clips (one frame per clip of a block or a span)
  title TEXT NOT NULL,
  file TEXT NOT NULL,                     -- file name inside [storage] films
  t0 INTEGER NOT NULL, t1 INTEGER NOT NULL,
  frames INTEGER NOT NULL, fps INTEGER NOT NULL,
  bytes INTEGER NOT NULL, secs REAL NOT NULL,   -- how long it took to make
  block_id INTEGER,
  created INTEGER NOT NULL
);
CREATE INDEX films_cam ON films (camera_id, created);
ALTER TABLE epochs ADD COLUMN ai TEXT NOT NULL DEFAULT '';               -- JSON: what an AI suggested (name, role, areas); shown until confirmed
ALTER TABLE blocks ADD COLUMN ai TEXT NOT NULL DEFAULT '';               -- JSON: second look of an AI (verdict, words, living things)
ALTER TABLE blocks ADD COLUMN except_marked INTEGER NOT NULL DEFAULT 0;  -- an approval that waits for the move: the marked clips stay
";

#[cfg(test)]
pub fn open_memory() -> Connection {
    let conn = Connection::open_in_memory().unwrap();
    migrate(&conn).unwrap();
    conn
}

pub fn open(path: &Path) -> rusqlite::Result<Connection> {
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let conn = Connection::open(path)?;
    conn.busy_timeout(std::time::Duration::from_secs(30))?;
    conn.pragma_update(None, "journal_mode", "WAL")?;
    conn.pragma_update(None, "synchronous", "NORMAL")?;
    migrate(&conn)?;
    Ok(conn)
}

/// Applies missing schema versions. Several connections may open at once (web requests),
/// so the version is re-read inside an exclusive transaction.
fn migrate(conn: &Connection) -> rusqlite::Result<()> {
    let version = |c: &Connection| c.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0));
    let found = version(conn)?;
    if found > SCHEMA_VERSION {
        // Written by a newer program or by another branch: its tables may differ, so nothing is touched.
        let text = format!("эта база создана другой версией программы (версия базы {found}, здесь {SCHEMA_VERSION}); укажите другой файл в camclean.toml, [storage] db");
        return Err(rusqlite::Error::SqliteFailure(rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_MISMATCH), Some(text)));
    }
    if found == SCHEMA_VERSION {
        return Ok(());
    }
    conn.execute_batch("BEGIN IMMEDIATE")?;
    let result = (|| {
        let v = version(conn)?;
        if v < 1 {
            conn.execute_batch(SCHEMA_V1)?;
        }
        if v < 2 {
            conn.execute_batch(SCHEMA_V2)?;
        }
        if v < 3 {
            conn.execute_batch(SCHEMA_V3)?;
        }
        if v < 4 {
            conn.execute_batch(SCHEMA_V4)?;
        }
        if v < 5 {
            conn.execute_batch(SCHEMA_V5)?;
        }
        if v < 6 {
            conn.execute_batch(SCHEMA_V6)?;
        }
        if v < 7 {
            conn.execute_batch(SCHEMA_V7)?;
        }
        if v < 8 {
            conn.execute_batch(SCHEMA_V8)?;
        }
        if v < 9 {
            conn.execute_batch(SCHEMA_V9)?;
            // The old epoch screen ticked "no cloud" for every nursery by itself. The user has decided that
            // any room may be shown once the person gate has passed the frame, so that tick is not theirs.
            conn.execute("UPDATE epochs SET no_cloud=0 WHERE role='nursery'", [])?;
        }
        conn.pragma_update(None, "user_version", SCHEMA_VERSION)
    })();
    match result {
        Ok(()) => conn.execute_batch("COMMIT"),
        Err(e) => {
            let _ = conn.execute_batch("ROLLBACK");
            Err(e)
        }
    }
}

pub fn now() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}

pub fn kv_get(conn: &Connection, key: &str) -> Option<String> {
    conn.query_row("SELECT value FROM kv WHERE key=?1", [key], |r| r.get(0)).ok()
}

pub fn kv_set(conn: &Connection, key: &str, value: &str) -> rusqlite::Result<()> {
    conn.execute("INSERT INTO kv(key,value) VALUES(?1,?2) ON CONFLICT(key) DO UPDATE SET value=excluded.value", [key, value])?;
    Ok(())
}

/// 64-bit FNV-1a as 16 hex digits: a cheap, stable fingerprint of parameters and data.
pub fn fnv_hex(parts: &[&[u8]]) -> String {
    let mut h: u64 = 0xcbf29ce484222325;
    for p in parts {
        for b in *p {
            h ^= *b as u64;
            h = h.wrapping_mul(0x100000001b3);
        }
        h ^= 0xff;
        h = h.wrapping_mul(0x100000001b3);
    }
    format!("{h:016x}")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A database of the previous version: everything stays, the forced ban of the nursery goes.
    #[test]
    fn a_base_of_another_version_is_refused_and_left_alone() {
        let c = Connection::open_in_memory().unwrap();
        c.pragma_update(None, "user_version", SCHEMA_VERSION + 1).unwrap();
        let e = migrate(&c).unwrap_err().to_string();
        assert!(e.contains("другой версией программы"), "{e}");
        assert_eq!(c.query_row("SELECT COUNT(*) FROM sqlite_master", [], |r| r.get::<_, i64>(0)).unwrap(), 0);
    }

    #[test]
    fn version_8_moves_to_9_and_only_the_forced_ban_is_lifted() {
        let c = Connection::open_in_memory().unwrap();
        for s in [SCHEMA_V1, SCHEMA_V2, SCHEMA_V3, SCHEMA_V4, SCHEMA_V5, SCHEMA_V6, SCHEMA_V7, SCHEMA_V8] {
            c.execute_batch(s).unwrap();
        }
        c.execute_batch(
            "INSERT INTO epochs(id,camera_id,start_day,name,role,no_cloud,created,updated) VALUES(1,1,0,'a','nursery',1,0,0),(2,1,9,'b','garden',1,0,0);
             PRAGMA user_version=8;",
        )
        .unwrap();
        migrate(&c).unwrap();
        let ban = |id: i64| c.query_row("SELECT no_cloud FROM epochs WHERE id=?1", [id], |r| r.get::<_, i64>(0)).unwrap();
        assert_eq!((ban(1), ban(2)), (0, 1), "a ban the user chose stays");
        c.execute("UPDATE epochs SET no_cloud=1 WHERE id=1", []).unwrap();
        migrate(&c).unwrap();
        assert_eq!(ban(1), 1, "done once: a later ban of the nursery is the user's own");
        assert_eq!(c.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0)).unwrap(), SCHEMA_VERSION);
    }
}
