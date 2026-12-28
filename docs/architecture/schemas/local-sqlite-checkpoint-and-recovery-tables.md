# Checkpoint and Recovery Tables (Plan-012)

The checkpoint and recovery tables of the daemon's one SQLite schema. The [Local SQLite Schema](local-sqlite-schema.md) holds its pragmas, its conventions and every other area.

## Checkpoints

The checkpoint tables hold one checkpoint per turn-starting prompt, the versions each path took in it, the command windows its commands ran in, the turn ends no capture took and each run's mark of the turn ends settled, the shadows of files over 10 MiB with the windows that stand on them and the session's folders on other volumes, and each undo's saved outcome by its request's key. These rows are their own truth, written as the turn runs and never rebuilt from the log. A version names its copy by hash or its shadow by id; the bytes sit on disk, never in a row.

```sql
-- Owner: Plan-012
-- One row per prompt that opened or steered a turn: the point an undo goes back to, before that
-- message.
CREATE TABLE session_checkpoints (
  checkpoint_id     TEXT PRIMARY KEY,           -- the snapshot id a client names it by
  session_id        TEXT NOT NULL,
  message_sequence  INTEGER NOT NULL CHECK(message_sequence >= 0), -- the prompt's place in the log
  run_id            TEXT NOT NULL,
  turn_number       INTEGER NOT NULL CHECK(turn_number >= 1),
  turn_opening_id   TEXT,                      -- queue item when no prompt opened the turn
  epoch             INTEGER NOT NULL CHECK(epoch >= 0),     -- the run's execution epoch
  position          INTEGER NOT NULL CHECK(position >= 0),  -- the prompt's run position
  -- Undo reports missing command, edit and turn captures after a transfer.
  -- These records never authorize restoring a file.
  transferred_work  TEXT CHECK(transferred_work IS NULL OR json_valid(transferred_work)),
  -- Set on a fork's turn opening only after its private Git ref was copied and verified.
  -- A later transfer can name the checkout left behind. This grants no file access.
  fork_snapshot_root TEXT,
  created_at        TEXT NOT NULL,
  UNIQUE (session_id, message_sequence)
) STRICT;

CREATE INDEX idx_session_checkpoints_turn ON session_checkpoints(run_id, turn_number, position);
CREATE INDEX idx_session_checkpoints_run_position
  ON session_checkpoints(session_id, run_id, epoch, position);

-- One row per command window: the captures before and after a command the agent ran, and
-- whether its before-capture was taken before it ran.
CREATE TABLE checkpoint_commands (
  window_id      TEXT PRIMARY KEY,
  checkpoint_id  TEXT NOT NULL REFERENCES session_checkpoints(checkpoint_id),
  tree_before    TEXT,                          -- NULL when the before-capture failed
  head_before    TEXT,
  -- The captures' commits, whose trailers name the paths each left out; NULL when it failed, and
  -- the after's until the window closes.
  commit_before  TEXT,
  -- The repository's common git folder the before-capture went into, a JSON array of the folders
  -- the project ignored then, and the mount the checkout was on, whose lineage names the capture
  -- folder: all NULL exactly when the before-capture failed. A purge deletes a session's windows
  -- before the managed mount it frees, so no window outlives its mount.
  git_common_dir TEXT,
  ignored_folders TEXT,
  repo_mount_id  TEXT REFERENCES repo_mounts(id),
  tree_after     TEXT,                          -- NULL until it closes, or when that capture failed
  head_after     TEXT,
  commit_after   TEXT,
  -- Set as it closes; false names it in the dry run's uncovered commands.
  covered        INTEGER CHECK(covered IN (0, 1)),
  command        TEXT NOT NULL,
  tool_call_id   TEXT,                          -- the provider's tool call, NULL when none ran it
  apart_run_id   TEXT,                          -- NULL on the session's shared checkout
  executing_run_id TEXT,                        -- the calling run, NULL when not established
  -- Original checkout and digest in JSON. Only an exited tool call whose complete
  -- captures agree can authorize automatic recovery.
  comparison     TEXT,
  started_at     TEXT NOT NULL,
  ended_at       TEXT,
  CHECK((ended_at IS NULL) = (covered IS NULL)),
  CHECK(comparison IS NULL OR (covered IS 1 AND tool_call_id IS NOT NULL
        AND executing_run_id IS NOT NULL
        AND tree_before IS NOT NULL AND tree_after IS NOT NULL AND commit_after IS NOT NULL
        AND tree_before = tree_after AND head_before IS head_after)),
  CHECK((tree_before IS NULL) = (commit_before IS NULL)
        AND (commit_before IS NULL) = (git_common_dir IS NULL)
        AND (git_common_dir IS NULL) = (ignored_folders IS NULL)
        AND (ignored_folders IS NULL) = (repo_mount_id IS NULL))
) STRICT;

CREATE INDEX idx_checkpoint_commands_checkpoint ON checkpoint_commands(checkpoint_id);
CREATE INDEX idx_checkpoint_commands_call ON checkpoint_commands(tool_call_id)
  WHERE tool_call_id IS NOT NULL;
-- The windows a stop left open, which the next start settles.
CREATE INDEX idx_checkpoint_commands_open ON checkpoint_commands(checkpoint_id)
  WHERE ended_at IS NULL;
-- The windows on a mount, which a managed mount's deletion checks for and a carry rewrites.
CREATE INDEX idx_checkpoint_commands_mount ON checkpoint_commands(repo_mount_id);

-- One row per turn end whose checkout no capture took, under the checkpoint the turn's work is
-- kept under: why, and the capture step that failed where one did. A failed read or step is
-- recorded as the capture fails; a turn end the service ended before it captured, by a stop, a
-- crash or a kill, is recorded `serviceStopped` by the next start's pass when it finds neither the
-- turn's snapshot ref nor a row. One whose capture the pass cannot check, its capture folder or
-- refs not reading or its checkout not reading for a cause that can pass, is recorded
-- `captureUnchecked`, and each later start checks it again: the row goes once the ref is found,
-- becomes `serviceStopped` once the folder reads without it, becomes `checkoutUnread` once the
-- checkout fails to read for a lasting cause, and stays otherwise. Every other row is final. The
-- dry run reads these with the uncovered commands, in the order they ran.
CREATE TABLE checkpoint_uncaptured_turns (
  run_id         TEXT NOT NULL,
  turn_number    INTEGER NOT NULL CHECK(turn_number >= 1),
  checkpoint_id  TEXT NOT NULL REFERENCES session_checkpoints(checkpoint_id),
  cause          TEXT NOT NULL CHECK(cause IN ('checkoutUnread', 'stepFailed', 'serviceStopped',
                   'captureUnchecked', 'leftBehind')),
  failed_step    TEXT CHECK(failed_step IN ('gitFloor', 'verifyCheckoutRoot', 'openCaptureFolder',
                   'prepareScratchIndex', 'openKeptIndex', 'resolveBase', 'detectSparseRoot',
                   'seedIndex', 'listPaths', 'listIgnoredPaths', 'checkSparseRules',
                   'readPathSizes', 'stagePaths', 'normalizeEmbeddedRepositories',
                   'removeLargePaths', 'writeTree', 'commitTree', 'writeRef', 'diffTrees')),
                                                -- exactly on a failed step
  left_in        TEXT,                          -- former project root after a move
  ended_at       TEXT NOT NULL,                 -- when the turn ended or the project moved
  PRIMARY KEY (run_id, turn_number),
  CHECK((cause = 'stepFailed') = (failed_step IS NOT NULL)),
  CHECK((cause = 'leftBehind') = (left_in IS NOT NULL))
) STRICT;

CREATE INDEX idx_checkpoint_uncaptured_turns_checkpoint
  ON checkpoint_uncaptured_turns(checkpoint_id);

-- One row per run: the sequence in its session's log every turn end of the run at or before which
-- was captured, owed no capture or recorded above for good, so the start's pass reads only the
-- run's turn ends past it; a `captureUnchecked` row keeps it below its turn end. Written at the end
-- of the start's pass, at each hourly sweep and at a stop; one never written, or cut short, leaves
-- more for the next start.
CREATE TABLE checkpoint_turn_end_marks (
  run_id           TEXT PRIMARY KEY,
  settled_through  INTEGER NOT NULL CHECK(settled_through >= 0)
) STRICT;

-- One row per shadow of a file over 10 MiB, which is never hashed: its clone, or why none was
-- kept, and the facts a later capture compares to tell whether the file changed. A path holds one
-- current shadow per session; a retired one stays while a window or a version names it.
CREATE TABLE checkpoint_shadows (
  shadow_id        TEXT PRIMARY KEY,            -- also the clone's file name
  session_id       TEXT NOT NULL,
  path             TEXT NOT NULL,               -- the listed path under the checkout's real path
  clone_path       TEXT,                        -- NULL when no clone was kept
  volume_id        TEXT,                        -- set only for a clone outside the capture folder
  not_kept_reason  TEXT CHECK(not_kept_reason IN ('tooLarge', 'noPlaceOnVolume',
                   'symbolicLink', 'notARegularFile', 'failed')),
  -- The file's facts, all NULL together when the read failed; times in nanoseconds since the epoch.
  identity         TEXT,
  size             INTEGER CHECK(size >= 0),
  link_count       INTEGER CHECK(link_count >= 0),
  modified         INTEGER,
  changed          INTEGER,
  taken_at         INTEGER NOT NULL,            -- the capture's clock, nanoseconds since the epoch
  time_precision   INTEGER NOT NULL CHECK(time_precision > 0), -- the folder's, in nanoseconds
  is_current       INTEGER NOT NULL CHECK(is_current IN (0, 1)),
  CHECK((clone_path IS NULL) = (not_kept_reason IS NOT NULL)),
  CHECK(volume_id IS NULL OR clone_path IS NOT NULL),
  CHECK((identity IS NULL) = (size IS NULL) AND (size IS NULL) = (link_count IS NULL)
        AND (link_count IS NULL) = (modified IS NULL) AND (modified IS NULL) = (changed IS NULL)),
  CHECK(clone_path IS NULL OR size IS NOT NULL)
) STRICT;

CREATE UNIQUE INDEX idx_checkpoint_shadows_current ON checkpoint_shadows(session_id, path)
  WHERE is_current = 1;
CREATE INDEX idx_checkpoint_shadows_session ON checkpoint_shadows(session_id);

-- An open window retains its before-images. A close exchanges those links for the
-- clones needed to verify large files before undo. Retiring the window
-- releases those links so the shadow sweep can reclaim unused clones.
CREATE TABLE checkpoint_window_shadows (
  window_id  TEXT NOT NULL REFERENCES checkpoint_commands(window_id) ON DELETE CASCADE,
  shadow_id  TEXT NOT NULL REFERENCES checkpoint_shadows(shadow_id),
  PRIMARY KEY (window_id, shadow_id)
) STRICT;

CREATE INDEX idx_checkpoint_window_shadows_shadow ON checkpoint_window_shadows(shadow_id);

-- Register `<user folder>/<session id>` before the first clone attempt on another volume.
CREATE TABLE checkpoint_volume_folders (
  session_id  TEXT NOT NULL,
  folder_id   TEXT NOT NULL COLLATE NOCASE UNIQUE, -- stable across home changes on restore
  folder      TEXT NOT NULL,
  volume_id   TEXT NOT NULL,
  PRIMARY KEY (session_id, folder)
) STRICT;

-- A purge can leave an offline volume. A fork registers its private capture
-- tree and any external clones before use, then takes ownership at birth in
-- the same transaction as the checkpoints. Only this computer's outstanding
-- removals survive restore, and only for sessions absent in both generations.
CREATE TABLE checkpoint_owed_folders (
  session_id       TEXT NOT NULL,
  folder_id        TEXT NOT NULL COLLATE NOCASE PRIMARY KEY,
  folder           TEXT UNIQUE, -- original session folder on another volume
  volume_id        TEXT,
  place            TEXT,
  capture_identity TEXT, -- data root, ancestors and private captures directory
  CHECK((capture_identity IS NULL AND folder IS NOT NULL AND volume_id IS NOT NULL)
     OR (capture_identity IS NOT NULL AND json_valid(capture_identity)
         AND folder IS NULL AND volume_id IS NULL AND place IS NULL))
) STRICT;

CREATE UNIQUE INDEX idx_checkpoint_owed_capture ON checkpoint_owed_folders(session_id)
  WHERE capture_identity IS NOT NULL;

-- Keep one row per write, even for repeated edits in the same checkpoint. Undo reads
-- the first original and checks continuity through every subsequent result.
CREATE TABLE checkpoint_versions (
  checkpoint_id     TEXT NOT NULL REFERENCES session_checkpoints(checkpoint_id),
  sequence          INTEGER NOT NULL CHECK(sequence >= 0), -- its order in the checkpoint
  path              TEXT NOT NULL,
  -- Original lineage, path and parent until the project's capture move settles.
  move_origin       TEXT CHECK(move_origin IS NULL OR json_valid(move_origin)),
  leg               TEXT NOT NULL CHECK(leg IN ('edit', 'command', 'bringBack')),
  kind              TEXT NOT NULL CHECK(kind IN ('copy', 'created', 'notKept', 'shadow')),
  recorded_at       TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
  after_image       TEXT, -- original run checkout and outcome in JSON, NULL until confirmed
  line_count        INTEGER CHECK(line_count >= 0),
  copy_hash         TEXT, -- the copy's SHA-256
  permissions       INTEGER CHECK(permissions BETWEEN 0 AND 4095),
  not_kept_reason   TEXT CHECK(not_kept_reason IN ('tooLarge', 'noPlaceOnVolume',
                    'symbolicLink', 'notARegularFile', 'failed')),
  parent_real_path  TEXT NOT NULL,
  window_id         TEXT REFERENCES checkpoint_commands(window_id),
  shadow_id         TEXT REFERENCES checkpoint_shadows(shadow_id),
  tool_call_id      TEXT, -- the edit's tool call, when supplied
  PRIMARY KEY (checkpoint_id, sequence),
  CHECK((kind = 'copy') = (copy_hash IS NOT NULL)),
  CHECK(kind = 'shadow' OR (kind = 'copy') = (line_count IS NOT NULL)),
  CHECK((kind = 'copy') = (permissions IS NOT NULL)),
  CHECK(window_id IS NULL OR tool_call_id IS NULL),
  CHECK((kind = 'notKept') = (not_kept_reason IS NOT NULL)),
  CHECK((kind = 'shadow') = (shadow_id IS NOT NULL))
) STRICT;

CREATE INDEX idx_checkpoint_versions_path ON checkpoint_versions(checkpoint_id, path, sequence);
CREATE INDEX idx_checkpoint_versions_changed ON checkpoint_versions(path, recorded_at);
CREATE INDEX idx_checkpoint_versions_shadow ON checkpoint_versions(shadow_id);
CREATE INDEX idx_checkpoint_versions_moving ON checkpoint_versions(checkpoint_id)
  WHERE move_origin IS NOT NULL;

-- The accepted request and device own the session's key from the rollback write onward.
-- The result can also be recorded directly when no conversation cut applied.
CREATE TABLE session_restores (
  session_id              TEXT NOT NULL,
  client_idempotency_key  TEXT COLLATE NOCASE NOT NULL,
  request_digest          TEXT NOT NULL,        -- request, device and any recovery run and consent
  recovery_request        TEXT,                 -- reviewed inputs on a committed recovery cut only
  outcome                 TEXT,                 -- JSON result, NULL while the cut awaits completion
  created_at              TEXT NOT NULL,
  PRIMARY KEY (session_id, client_idempotency_key)
) STRICT;

-- A retry resumes the file restore and resend at the same conversation cut.
CREATE TABLE session_restore_cuts (
  session_id              TEXT NOT NULL,
  client_idempotency_key  TEXT COLLATE NOCASE NOT NULL,
  checkpoint              TEXT NOT NULL,        -- saved point including its turn boundary
  draft                   TEXT NOT NULL,
  resend                  TEXT,
  files_outcome           TEXT,
  cut_sequence            INTEGER NOT NULL,
  created_at              TEXT NOT NULL,
  PRIMARY KEY (session_id, client_idempotency_key)
) STRICT;

-- Startup returns an interrupted resend to the draft and records the return
-- so a later retry cannot send the same words again.
CREATE TABLE session_restore_resends (
  session_id              TEXT NOT NULL,
  client_idempotency_key  TEXT COLLATE NOCASE NOT NULL,
  resend                  TEXT NOT NULL,
  restore_digest          TEXT NOT NULL,        -- original restore, edit, target and device
  device_id               TEXT NOT NULL,        -- writer that reserved the edit before the first stop
  request_digest          TEXT,                 -- the actual composed undo send, including its origin
  created_at              TEXT NOT NULL,
  returned_at             TEXT,
  PRIMARY KEY (session_id, client_idempotency_key)
) STRICT;
```

## Recovery

```sql
-- Owner: Plan-012
CREATE TABLE projection_cursors (
  id              TEXT PRIMARY KEY,
  session_id      TEXT NOT NULL UNIQUE,
  last_sequence   INTEGER NOT NULL,           -- last applied event sequence
  state           TEXT NOT NULL DEFAULT 'current'
                  CHECK(state IN ('current', 'rebuilding', 'stale')),
  updated_at      TEXT NOT NULL
) STRICT;

-- Owner: Plan-012. The sessions a restart rebuilds: every session with events
-- has a cursor, written with each event, so only one not current needs a rebuild.
CREATE INDEX idx_projection_cursors_not_current ON projection_cursors(session_id)
  WHERE state <> 'current';

-- Owner: Plan-012
CREATE TABLE recovery_checkpoints (
  id              TEXT PRIMARY KEY,
  session_id      TEXT NOT NULL,
  checkpoint_type TEXT NOT NULL,              -- e.g. 'full', 'incremental'
  as_of_sequence  INTEGER NOT NULL,
  state_blob      BLOB NOT NULL,
  created_at      TEXT NOT NULL
) STRICT;

CREATE INDEX idx_recovery_checkpoints_session ON recovery_checkpoints(session_id);
```
