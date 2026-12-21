//! SQLite (WAL). One file; every writer opens its own connection.

use rusqlite::Connection;
use std::path::Path;

/// Current schema version (`PRAGMA user_version`).
pub const SCHEMA_VERSION: i64 = 17;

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
  zones TEXT NOT NULL DEFAULT '[]',       -- JSON: [{kind: plausible|noise|clear, points: [[x,y]..]}], relative 0..1
  no_cloud INTEGER NOT NULL DEFAULT 0,    -- user ban on cloud AI (rooms and the nursery go only as person-free frames the user confirmed)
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
/// Drafts of epoch fields proposed by an AI (a model or Claude in a chat): kept apart from the epoch
/// itself, so nothing in the method changes until the user accepts the draft and saves the epoch.
const SCHEMA_V9: &str = "
CREATE TABLE IF NOT EXISTS epoch_drafts (
  epoch_id INTEGER PRIMARY KEY,
  role TEXT NOT NULL DEFAULT '',          -- proposed role ('' = none)
  name TEXT NOT NULL DEFAULT '',
  zones TEXT NOT NULL DEFAULT '[]',       -- same format as epochs.zones
  source TEXT NOT NULL,                   -- who proposed: claude | gemini | ollama
  note TEXT NOT NULL DEFAULT '',          -- how sure and why, one line
  created INTEGER NOT NULL
);
";

/// Queue of odd clips for an AI check, and what the analyses said (Gemini, a local model, Claude in a chat).
const SCHEMA_V10: &str = "
CREATE TABLE IF NOT EXISTS review_queue (
  id INTEGER PRIMARY KEY,
  camera_id INTEGER NOT NULL,
  path TEXT NOT NULL,
  epoch_id INTEGER NOT NULL,
  ts INTEGER NOT NULL,
  t REAL NOT NULL DEFAULT 1,              -- second of the clip the frame is taken at
  box TEXT,                               -- the detector's box [x0,y0,x1,y1], 0..1
  reason TEXT NOT NULL,                   -- comma list: species | night_blob | ai_rare | ai_unclear | odd_cls
  detail TEXT NOT NULL DEFAULT '',        -- what the detector and an AI said, one line
  prio INTEGER NOT NULL DEFAULT 9,
  state TEXT NOT NULL DEFAULT 'new',      -- new | dismissed
  frame TEXT,                             -- file name in cache/review once the frame is made
  created INTEGER NOT NULL,
  UNIQUE (camera_id, path)
);
CREATE TABLE IF NOT EXISTS review_analysis (
  id INTEGER PRIMARY KEY,
  review_id INTEGER NOT NULL,
  source TEXT NOT NULL,                   -- gemini | ollama | claude
  model TEXT NOT NULL DEFAULT '',
  cls TEXT NOT NULL,                      -- ai::CLASSES id
  species TEXT NOT NULL DEFAULT '',
  unusual INTEGER NOT NULL DEFAULT 0,
  conf REAL NOT NULL DEFAULT 0,
  description TEXT NOT NULL DEFAULT '',
  boxes TEXT NOT NULL DEFAULT '[]',       -- [{label,x0,y0,x1,y1}], 0..1 of the frame
  tokens_in INTEGER, tokens_out INTEGER,
  cost_eur REAL NOT NULL DEFAULT 0,
  at INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS review_analysis_item ON review_analysis (review_id);
";

/// Journal of the questions sent to AI models from the screens (what went out, what came back).
const SCHEMA_V11: &str = "
CREATE TABLE IF NOT EXISTS ai_log (
  id INTEGER PRIMARY KEY,
  kind TEXT NOT NULL,                     -- zones | review | test
  provider TEXT NOT NULL,                 -- ollama | gemini
  model TEXT NOT NULL,                    -- the model asked (from the settings)
  model_seen TEXT NOT NULL DEFAULT '',    -- the model the server says answered
  prompt TEXT NOT NULL,
  response TEXT,                          -- NULL while the answer has not come
  state TEXT NOT NULL DEFAULT 'sending',  -- sending | ok | error
  err TEXT,
  tokens_in INTEGER, tokens_out INTEGER,
  cost_eur REAL NOT NULL DEFAULT 0,
  ms INTEGER,
  image TEXT,                             -- file name in cache/ailog (the picture that was sent)
  at INTEGER NOT NULL
);
";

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

/// Clips marked "unreadable" because of the camera's empty second track are now readable (`mp4fix`):
/// forget those rows so the next run of the motion stage takes them again. A clip that is really broken
/// fails again and gets its row back.
const SCHEMA_V12: &str = "
DELETE FROM motion WHERE state=2 AND err LIKE '%Invalid data found%';
";

/// An epoch started inside an older one (a suggested boundary, a split) takes over the older one's name, role,
/// zones and settings, so a recalculation of the boundaries does not throw the user's work away.
/// `inherited = 1` marks content that was only copied and not yet looked at on this epoch's own frames
/// (the screens ask to check the zones; a re-suggestion may still replace such an unconfirmed epoch).
const SCHEMA_V13: &str = "
ALTER TABLE epochs ADD COLUMN inherited INTEGER NOT NULL DEFAULT 0;
";

/// Collaboration with Claude Code on the epochs: the shift between neighbouring frames (cached pairs) and the
/// drafts of boundary decisions. A draft changes nothing by itself: the user accepts it, and only then the
/// existing merge / move actions run.
const SCHEMA_V14: &str = "
CREATE TABLE IF NOT EXISTS epoch_shift (
  camera_id INTEGER NOT NULL,
  day_a INTEGER NOT NULL,                 -- the earlier frame (days since 1970-01-01)
  day_b INTEGER NOT NULL,                 -- the later frame
  dx REAL NOT NULL, dy REAL NOT NULL,     -- how far the content moved, percent of the frame width
  rot REAL NOT NULL,                      -- turn of the content, degrees (positive = clockwise)
  score REAL NOT NULL,                    -- correlation of the gradient maps at the best place
  peak REAL NOT NULL,                     -- best peak / best other place
  overlap REAL NOT NULL,                  -- shared share of the frame area
  kind TEXT NOT NULL,                     -- same | nudge | moved | unmatched
  at INTEGER NOT NULL,
  PRIMARY KEY (camera_id, day_a, day_b)
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS boundary_drafts (
  camera_id INTEGER NOT NULL,
  boundary_day INTEGER NOT NULL,          -- first day of the epoch that starts at this boundary
  action TEXT NOT NULL,                   -- keep | merge | move
  move_to INTEGER,                        -- the new first day for `move`
  cause TEXT NOT NULL,
  confidence REAL NOT NULL DEFAULT 0,
  note TEXT NOT NULL DEFAULT '',
  source TEXT NOT NULL DEFAULT 'claude',
  created INTEGER NOT NULL,
  PRIMARY KEY (camera_id, boundary_day)
) WITHOUT ROWID;
";

/// Zone scouting ("Разведка зон") and the share of alarms: what the stage found in sampled daytime clips of an
/// epoch. `scout_clips` keeps one row per clip (the 32x18 map of where it moved, and the bit-packed 320x180 masks
/// the evidence is rebuilt from, so a stopped run continues and the maps can be redone without the video);
/// `zone_evidence` keeps the result per epoch. Additive only.
const SCHEMA_V15: &str = "
CREATE TABLE IF NOT EXISTS scout_clips (
  epoch_id INTEGER NOT NULL,
  path TEXT NOT NULL,                     -- as in files.path
  ts INTEGER NOT NULL,
  state INTEGER NOT NULL,                 -- 1 = ok, 2 = unreadable (not retried)
  pairs INTEGER NOT NULL DEFAULT 0,       -- frame pairs that counted (flashes left out)
  map BLOB,                               -- 32x18 u8: share of the pairs in which the cell moved, 0..255
  pc BLOB,                                -- 320x180 bits: the pixel moved in >= 15 % of the pairs
  bb BLOB,                                -- 320x180 bits: the pixel lay in a moving block at some moment
  at INTEGER NOT NULL,
  PRIMARY KEY (epoch_id, path)
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS zone_evidence (
  epoch_id INTEGER NOT NULL,
  window TEXT NOT NULL,                   -- the span of days the evidence is about: '<first>..<last>'
  noise BLOB NOT NULL,                    -- 160x90 u8, 255 = permanent noise (leaves, glare, time stamp)
  walk BLOB NOT NULL,                     -- 160x90 u8, 255 = people / animals walk here
  clips_used INTEGER NOT NULL,
  yolo_points INTEGER NOT NULL,           -- footprints of moving people / animals the detector found in the span
  at INTEGER NOT NULL,
  PRIMARY KEY (epoch_id, window)
) WITHOUT ROWID;
ALTER TABLE epoch_drafts ADD COLUMN expected_alarm REAL;   -- the share of alarms the AI expects with its zones
";

pub(crate) const SCHEMA_V16: &str = "
-- The local \"no people in the frame\" check for rooms and the nursery (emptygate.rs). The verdict belongs to the bytes
-- that were checked (hash) and to the model and thresholds that checked them (fp): change either and it is asked again.
CREATE TABLE IF NOT EXISTS empty_frames (
  camera_id INTEGER NOT NULL,
  day INTEGER NOT NULL,
  kind TEXT NOT NULL,                     -- 'small' (the 480 px cache frame) or 'big' (full size, the one that may go out)
  fp TEXT NOT NULL,                       -- model + person threshold + passes + rules version
  hash TEXT NOT NULL,                     -- fingerprint of the file bytes that were checked
  empty INTEGER NOT NULL,                 -- 1 = nobody found; 0 = a person, or any doubt
  reason TEXT NOT NULL DEFAULT '',
  at INTEGER NOT NULL,
  PRIMARY KEY (camera_id, day, kind, fp)
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS empty_runs (
  epoch_id INTEGER NOT NULL,
  fp TEXT NOT NULL,
  checked INTEGER NOT NULL,               -- days looked at
  passed INTEGER NOT NULL,                -- full-size frames that passed
  at INTEGER NOT NULL,
  PRIMARY KEY (epoch_id, fp)
) WITHOUT ROWID;
-- The user's decision on the sheet \"these frames go to the cloud\": which frames (day + hash of the bytes), when.
CREATE TABLE IF NOT EXISTS empty_approvals (
  id INTEGER PRIMARY KEY,
  epoch_id INTEGER NOT NULL,
  frames TEXT NOT NULL,                   -- JSON [{\"c\": camera id, \"d\": day, \"h\": hash}]
  at INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS empty_approvals_epoch ON empty_approvals(epoch_id, at);
";

/// Applying Claude Code's answers in one batch (`applybatch.rs`): what a batch did (with the name of the copy made before it,
/// the way back), and one row per proposal the user answered (accepted, changed, rejected, skipped): the statistics that
/// will show whether Claude's confident answers deserve trust. Additive only.
pub(crate) const SCHEMA_V17: &str = "
CREATE TABLE IF NOT EXISTS apply_batches (
  id INTEGER PRIMARY KEY,
  at INTEGER NOT NULL,
  backup TEXT NOT NULL,                   -- file name of the 'pre-apply' copy in the backups folder
  state TEXT NOT NULL DEFAULT 'applied',  -- applied | rolled_back
  summary TEXT NOT NULL,                  -- JSON: counters (merged, moved, zones, roles, kept, rejected, skipped, refused, errors)
  items TEXT NOT NULL,                    -- JSON: what changed (epochs removed and moved, runs made): needed to take it back
  stats_before TEXT NOT NULL,             -- JSON: epochs, zones, confirmed, roles before the batch
  stats_after TEXT NOT NULL,
  after_fp TEXT NOT NULL DEFAULT '',      -- fingerprint of the hand-made data right after the batch (has anything changed since?)
  rolled_at INTEGER
);
CREATE TABLE IF NOT EXISTS claude_decisions (
  id INTEGER PRIMARY KEY,
  at INTEGER NOT NULL,
  batch_id INTEGER,
  package TEXT NOT NULL,
  kind TEXT NOT NULL,                     -- boundary | epoch
  item INTEGER NOT NULL,                  -- the epoch id of the proposal
  proposed TEXT NOT NULL,                 -- keep | merge | move | answer (role, name, zones)
  outcome TEXT NOT NULL,                  -- accepted | changed | rejected | skipped
  cause TEXT NOT NULL DEFAULT '',
  confidence REAL
);
CREATE INDEX IF NOT EXISTS claude_decisions_item ON claude_decisions(package, kind, item, id);
";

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
    if version(conn)? >= SCHEMA_VERSION {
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
        }
        if v < 10 {
            conn.execute_batch(SCHEMA_V10)?;
        }
        if v < 11 {
            conn.execute_batch(SCHEMA_V11)?;
        }
        if v < 12 {
            conn.execute_batch(SCHEMA_V12)?;
        }
        if v < 13 {
            conn.execute_batch(SCHEMA_V13)?;
        }
        if v < 14 {
            conn.execute_batch(SCHEMA_V14)?;
        }
        if v < 15 {
            conn.execute_batch(SCHEMA_V15)?;
        }
        if v < 16 {
            conn.execute_batch(SCHEMA_V16)?;
        }
        if v < 17 {
            conn.execute_batch(SCHEMA_V17)?;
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
