-- Test-only tables of the zone scouting (the same as the migration, without the foreign keys the tests do not need).
CREATE TABLE scout_clips (epoch_id INTEGER NOT NULL, path TEXT NOT NULL, ts INTEGER NOT NULL, state INTEGER NOT NULL, pairs INTEGER NOT NULL DEFAULT 0, map BLOB, pc BLOB, bb BLOB, at INTEGER NOT NULL, PRIMARY KEY (epoch_id, path)) WITHOUT ROWID;
CREATE TABLE zone_evidence (epoch_id INTEGER NOT NULL, window TEXT NOT NULL, noise BLOB, walk BLOB, clips_used INTEGER NOT NULL, yolo_points INTEGER NOT NULL, at INTEGER NOT NULL, PRIMARY KEY (epoch_id, window)) WITHOUT ROWID;
