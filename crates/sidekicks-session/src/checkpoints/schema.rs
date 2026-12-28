//! The checkpoint tables of the daemon's one schema: one checkpoint per prompt that opened or
//! steered a turn, the versions each path took in it, the command windows its commands ran in, the
//! turn ends no capture took and each run's mark of the turn ends settled, the shadows of files
//! over 10 MiB with the windows that stand on them and the session's folders on other volumes, the
//! folders a purge still owes on volumes that were absent, and each undo's saved outcome by its
//! request's key.
//!
//! These rows are their own truth, written as the turn runs and never rebuilt from the log. A
//! version names its copy by hash or its shadow by id; the bytes sit on disk, never in a row.

use serde::Deserialize;
use sidekicks_contracts::release_manifest::Sha256Hex;
use sidekicks_store::database::schema::{SchemaPart, SchemaParts};
use sidekicks_store::database::sql_list::sql_list_of_every;
use sidekicks_store::database::statement::DATABASE_NOW_SQL;
use sidekicks_workspace::git::turn_snapshot::diagnostics::CaptureStep;
use strum::{EnumDiscriminants, IntoStaticStr, VariantArray};

use crate::checkpoints::store::shadows::ShadowId;

/// Which leg recorded a version, as the `checkpoint_versions.leg` column holds it: a file tool's
/// edit, a command's change or a cloud task's changes applied locally.
#[derive(
    serde::Serialize, Clone, Copy, Debug, PartialEq, Eq, Deserialize, VariantArray, IntoStaticStr,
)]
#[serde(rename_all = "camelCase")]
#[strum(serialize_all = "camelCase")]
pub enum CheckpointVersionLeg {
    /// A file tool's edit.
    Edit,
    /// A command's change.
    Command,
    /// A file changed by a cloud task being brought back.
    BringBack,
}

/// Why no copy of a path's content was kept, as the `not_kept_reason` columns hold it: a file over
/// 10 MiB no clone could hold, a path that was no regular file before the change, or a failed read
/// or clone.
#[derive(
    serde::Serialize, Clone, Copy, Debug, PartialEq, Eq, Deserialize, VariantArray, IntoStaticStr,
)]
#[serde(rename_all = "camelCase")]
#[strum(serialize_all = "camelCase")]
pub enum NotKeptReason {
    /// A file over 10 MiB on a disk that cannot clone it.
    TooLarge,
    /// A file over 10 MiB whose checkout is its volume's top, so no place on that volume could hold
    /// its clone.
    NoPlaceOnVolume,
    /// The path was a symbolic link before the change.
    SymbolicLink,
    /// The path was a pipe, a socket, a device or a folder before the change.
    NotARegularFile,
    /// The file's read or clone failed for another reason.
    Failed,
}

/// Why a turn end's checkout was not captured, as the `checkpoint_uncaptured_turns.cause` column
/// holds it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, VariantArray, IntoStaticStr)]
#[serde(rename_all = "camelCase")]
#[strum(serialize_all = "camelCase")]
pub enum UncapturedTurnCause {
    /// The run's checkout or the turn's start could not be read.
    CheckoutUnread,
    /// A capture step failed. The row records the step.
    StepFailed,
    /// The service ended before it captured the turn end, a crash or a kill among the causes, as
    /// a later start found it: past its run's mark, with neither a snapshot nor a row.
    ServiceStopped,
    /// A start could not tell whether the turn end was captured: the run's capture folder, its
    /// refs or, for a cause that can pass, its checkout did not read. The one cause a later start
    /// reads again: it deletes the row once the ref is there, records the turn end stopped once
    /// the folder reads without it, and its checkout unread once that fails for a lasting cause.
    CaptureUnchecked,
    /// The project moved without these captures. The row names its old folder.
    LeftBehind,
}

/// What a version kept of its path's content before the change: a copy by its hash, the fact the
/// path was absent, a large file's shadow, or no copy and why. Its kind is the word the
/// `checkpoint_versions.kind` column holds.
#[derive(serde::Serialize, serde::Deserialize, Clone, Debug, PartialEq, Eq, EnumDiscriminants)]
#[strum_discriminants(
    name(CheckpointVersionKind),
    doc = "Which content a version kept, as the `checkpoint_versions.kind` column holds it.",
    derive(Deserialize, IntoStaticStr, VariantArray),
    serde(rename_all = "camelCase"),
    strum(serialize_all = "camelCase")
)]
pub enum CheckpointVersionContent {
    /// The content before the change, copied under its SHA-256.
    Copy {
        /// The copy's SHA-256, which names its file under the capture folder.
        hash: Sha256Hex,
        /// The mode an undo puts back with the bytes: copies of one content are shared, so the
        /// copy's own mode is the first copier's.
        mode: u32,
        /// Lines in the saved image, counted while copying so a preview reads only rows.
        line_count: u64,
    },
    /// The path was absent before the change, so an undo deletes it.
    Created,
    /// No copy was kept, for `reason`.
    NotKept {
        /// Why no copy was kept.
        reason: NotKeptReason,
    },
    /// The content before the change, kept as the clone its shadow names, for a file over 10 MiB,
    /// which is never hashed.
    Shadow {
        /// The shadow whose clone holds the content.
        shadow_id: ShadowId,
        /// The clone's lines when the closing window could still read it.
        line_count: Option<u64>,
    },
}

/// The runs' list and the checkpoint tables' own part.
pub fn schema_parts() -> SchemaParts {
    crate::run::schema::schema_parts()
        .with_part(SchemaPart::new("checkpoints", checkpoint_schema_sql()))
}

fn checkpoint_schema_sql() -> String {
    let legs = sql_list_of_every::<CheckpointVersionLeg>();
    let kinds = sql_list_of_every::<CheckpointVersionKind>();
    let copy = <&'static str>::from(CheckpointVersionKind::Copy);
    let not_kept = <&'static str>::from(CheckpointVersionKind::NotKept);
    let shadow = <&'static str>::from(CheckpointVersionKind::Shadow);
    let not_kept_reasons = sql_list_of_every::<NotKeptReason>();
    let uncaptured_causes = sql_list_of_every::<UncapturedTurnCause>();
    let step_failed = <&'static str>::from(UncapturedTurnCause::StepFailed);
    let left_behind = <&'static str>::from(UncapturedTurnCause::LeftBehind);
    let capture_steps = sql_list_of_every::<CaptureStep>();
    format!(
        "
-- One row per prompt that opened or steered a turn, and per turn start no new prompt opened: the
-- point an undo goes back to, before that message or that turn.
CREATE TABLE session_checkpoints (
  checkpoint_id     TEXT PRIMARY KEY,           -- the snapshot id a client names it by
  session_id        TEXT NOT NULL,
  message_sequence  INTEGER NOT NULL CHECK(message_sequence >= 0), -- the prompt's place in the log
  run_id            TEXT NOT NULL,
  turn_number       INTEGER NOT NULL CHECK(turn_number >= 1),  -- the turn it opened or steered
  -- The queue item a turn's start was opened with where no message of its own stands at the row:
  -- a review, or a message an earlier turn sent; NULL on a prompt's row and a provider's turn.
  turn_opening_id   TEXT,
  epoch             INTEGER NOT NULL CHECK(epoch >= 0),     -- the run's execution epoch
  position          INTEGER NOT NULL CHECK(position >= 0),  -- the prompt's run position
  -- Display-only Undo evidence from computers whose files and capture refs are not here.
  transferred_work  TEXT CHECK(transferred_work IS NULL OR json_valid(transferred_work)),
  -- Set on a fork's turn opening only after its private Git ref was copied and verified.
  -- A later transfer can name the checkout left behind. This grants no file access.
  fork_snapshot_root TEXT,
  created_at        TEXT NOT NULL,
  UNIQUE (session_id, message_sequence)
) STRICT;

-- A turn's checkpoints, its start's first, which an undo to a steer reads its turn's start by.
CREATE INDEX idx_session_checkpoints_turn ON session_checkpoints(run_id, turn_number, position);

-- A session's checkpoints in the order their runs ran them, which the newest checkpoint and an
-- undo's reach are read by.
CREATE INDEX idx_session_checkpoints_run_position
  ON session_checkpoints(session_id, run_id, epoch, position);

-- One row per command window: the captures before and after a command the agent ran, and
-- whether its before-capture was taken before it ran.
CREATE TABLE checkpoint_commands (
  window_id        TEXT PRIMARY KEY,
  checkpoint_id    TEXT NOT NULL REFERENCES session_checkpoints(checkpoint_id),
  -- The before-capture's tree, its commit, the repository's common git folder it went into, a
  -- JSON array of the folders the project ignored then, each an absolute path, and the mount the
  -- checkout was on, whose lineage names its capture folder: all five NULL exactly when the
  -- before-capture failed.
  tree_before      TEXT,
  head_before      TEXT,
  -- The captures' commits, whose trailers name the paths each left out; the after's is NULL until
  -- the window closes, or when that capture failed.
  commit_before    TEXT,
  git_common_dir   TEXT,
  ignored_folders  TEXT,
  repo_mount_id    TEXT REFERENCES repo_mounts(id),
  tree_after       TEXT,                        -- NULL until it closes, or when that capture failed
  head_after       TEXT,
  commit_after     TEXT,
  -- Set as it closes; false names it in the dry run's uncovered commands.
  covered          INTEGER CHECK(covered IN (0, 1)),
  command          TEXT NOT NULL,
  tool_call_id     TEXT,                        -- the provider's tool call, NULL when none ran it
  apart_run_id     TEXT,                        -- NULL on the session's shared checkout
  executing_run_id TEXT,                        -- the calling run, NULL when not established
  -- Original checkout and digest in JSON. Only an exited tool call whose complete
  -- captures agree can authorize automatic recovery.
  comparison       TEXT,
  started_at       TEXT NOT NULL,
  ended_at         TEXT,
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

-- One row per turn end without a usable capture, under the checkpoint the turn's work is
-- kept under: why, and the capture step that failed where one did. A row a start wrote because it
-- could not tell whether the turn end was captured is read again at each later start, which
-- deletes it, records the turn end stopped or keeps it; every other row is final.
CREATE TABLE checkpoint_uncaptured_turns (
  run_id         TEXT NOT NULL,
  turn_number    INTEGER NOT NULL CHECK(turn_number >= 1),
  checkpoint_id  TEXT NOT NULL REFERENCES session_checkpoints(checkpoint_id),
  cause          TEXT NOT NULL CHECK(cause IN ({uncaptured_causes})),
  failed_step    TEXT CHECK(failed_step IN ({capture_steps})), -- exactly on a failed step
  left_in        TEXT,                           -- the former project root after a move
  ended_at       TEXT NOT NULL,                 -- when the turn ended or the project moved
  PRIMARY KEY (run_id, turn_number),
  CHECK((cause = '{step_failed}') = (failed_step IS NOT NULL)),
  CHECK((cause = '{left_behind}') = (left_in IS NOT NULL))
) STRICT;

CREATE INDEX idx_checkpoint_uncaptured_turns_checkpoint
  ON checkpoint_uncaptured_turns(checkpoint_id);

-- One row per run: the sequence in its session's log every turn end of the run at or before which
-- was captured, owed no capture or recorded above for good, so the start reads only the run's turn
-- ends past it; a row read again keeps it below its turn end. Written at the end of the start's
-- pass, at each hourly sweep and at a stop; one never written, or cut short, leaves more for the
-- next start.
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
  not_kept_reason  TEXT CHECK(not_kept_reason IN ({not_kept_reasons})),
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
  leg               TEXT NOT NULL CHECK(leg IN ({legs})),
  kind              TEXT NOT NULL CHECK(kind IN ({kinds})),
  recorded_at       TEXT NOT NULL DEFAULT ({DATABASE_NOW_SQL}),
  after_image       TEXT, -- original run checkout and outcome in JSON, NULL until confirmed
  line_count        INTEGER CHECK(line_count >= 0),
  copy_hash         TEXT,                       -- the copy's SHA-256, present exactly on a copy
  permissions       INTEGER CHECK(permissions BETWEEN 0 AND 4095),
  not_kept_reason   TEXT CHECK(not_kept_reason IN ({not_kept_reasons})),
  parent_real_path  TEXT NOT NULL,              -- the parent folder's real path when recorded
  window_id         TEXT REFERENCES checkpoint_commands(window_id), -- NULL on an edit
  shadow_id         TEXT REFERENCES checkpoint_shadows(shadow_id), -- present exactly on a shadow
  executing_run_id TEXT,                        -- exact edit caller, when established
  tool_call_id      TEXT,                       -- the edit's tool call, when supplied
  PRIMARY KEY (checkpoint_id, sequence),
  CHECK((kind = '{copy}') = (copy_hash IS NOT NULL)),
  CHECK(kind = '{shadow}' OR (kind = '{copy}') = (line_count IS NOT NULL)),
  CHECK((kind = '{copy}') = (permissions IS NOT NULL)),
  CHECK(window_id IS NULL OR tool_call_id IS NULL),
  CHECK((kind = '{not_kept}') = (not_kept_reason IS NOT NULL)),
  CHECK((kind = '{shadow}') = (shadow_id IS NOT NULL))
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
  accepted                TEXT,                 -- typed request, writer and any consent while pending
  files_checkpoint        TEXT,                 -- selected point, even for a files-only restore
  files_plan              TEXT,                 -- prepared sources, eligibility and verified progress
  files_sequence          INTEGER,              -- last event before accepting the plan
  files_result            TEXT,                 -- verified results retained while work remains
  outcome                 TEXT,                 -- final result only
  created_at              TEXT NOT NULL,
  PRIMARY KEY (session_id, client_idempotency_key)
) STRICT;

-- An undo's conversation cut, recorded once the cut applied, so a retry under the same key never
-- cuts again, finishes the files to the checkpoint the cut read and sends the resend the cut was
-- made for.
CREATE TABLE session_restore_cuts (
  session_id              TEXT NOT NULL,
  client_idempotency_key  TEXT COLLATE NOCASE NOT NULL,
  checkpoint              TEXT NOT NULL,        -- JSON: the exact point and turn boundary
  draft                   TEXT NOT NULL,        -- JSON: the pressed message and its group
  resend                  TEXT,                 -- JSON: the message the undo resends
  cursor_result           TEXT,                 -- positive fence or refusal for the edited send
  cut_sequence            INTEGER NOT NULL,     -- the session's last log sequence at the cut
  created_at              TEXT NOT NULL,
  PRIMARY KEY (session_id, client_idempotency_key)
) STRICT;

-- The undo intent owns its resend from before the first stop until completion. A row a stop left
-- goes back into the session's draft at the next start and stays, marked returned, so no retry
-- under its key sends the words the draft now holds.
CREATE TABLE session_restore_resends (
  session_id              TEXT NOT NULL,
  client_idempotency_key  TEXT COLLATE NOCASE NOT NULL,
  resend                  TEXT NOT NULL,        -- JSON: the edited message as the wire carries it
  target                  TEXT NOT NULL,        -- original target even before the rollback
  restore_digest          TEXT NOT NULL,        -- original restore, edit, target and device
  device_id               TEXT NOT NULL,        -- writer that reserved the edit before the first stop
  request_digest          TEXT,                 -- the actual composed undo send, including its origin
  refusal                 TEXT,                 -- why the release could not send the edit
  created_at              TEXT NOT NULL,
  returned_at             TEXT,                 -- when a start put it back into the draft
  PRIMARY KEY (session_id, client_idempotency_key)
) STRICT;
"
    )
}
