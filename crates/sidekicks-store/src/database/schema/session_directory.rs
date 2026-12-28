//! The session directory's part of the daemon's schema. `sessions` is a projection: its
//! event-derived columns are written in each event's own write and equal a rebuild from the log,
//! while its group, working-folder move and permission level are written by their services and
//! never rebuilt. The rest is row-canonical state no event history holds: the composer's draft,
//! staged files and review notes, each session's latest context reading, a project's groups, the
//! links, tags and computed related lists, the create and convert requests a retry resumes from,
//! and the console state the spawn path reads. A session's close deletes its kept context reading
//! in the close's own write, by a trigger on its state.

use std::borrow::Cow;

use rusqlite::{Connection, OptionalExtension, named_params};
use sidekicks_contracts::repo::mount::ExecutionMode;
use sidekicks_contracts::review_note::{ReviewNoteScope, ReviewNoteSide};
use sidekicks_contracts::session::controls::methods::{PermissionLevel, SessionMode};
use sidekicks_contracts::session::convert::SessionConvertSkipReason;
use sidekicks_contracts::session::directory::SessionActivity;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::links::SessionLinkKind;
use sidekicks_contracts::session::methods::{SessionShape, SessionState};
use strum::{IntoStaticStr, VariantArray};

use crate::database::connection::read_pool::{DatabaseReadError, DatabaseReadPool, ReadLength};
use crate::database::sql_list::{sql_list_of, sql_list_of_every};
use crate::database::statement::{StatementBindings, WriteStatement, text_binding};
use crate::database::stored_column::{closed_word, text_column};

/// A converted file's outcome once its copy lands, as the `session_convert_files.outcome` column
/// holds it; every other outcome the column holds is the [`SessionConvertSkipReason`] it was not
/// copied for.
#[derive(Clone, Copy, Debug, PartialEq, Eq, VariantArray, IntoStaticStr)]
#[strum(serialize_all = "camelCase")]
pub enum ConvertedFileOutcome {
    /// The file was copied into the repository.
    Copied,
}

/// The session directory's tables and indexes, in foreign-key order.
pub(super) fn session_directory_schema_sql() -> String {
    let review_note_scopes = sql_list_of_every::<ReviewNoteScope>();
    let changes = <&'static str>::from(ReviewNoteScope::Changes);
    let review_note_sides = sql_list_of_every::<ReviewNoteSide>();
    let shapes = sql_list_of_every::<SessionShape>();
    let states = sql_list_of_every::<SessionState>();
    let last_run_outcomes = sql_list_of(
        [
            SessionActivity::Done,
            SessionActivity::Failed,
            SessionActivity::Idle,
        ]
        .map(<&'static str>::from),
    );
    let idle = <&'static str>::from(SessionActivity::Idle);
    let permission_levels = sql_list_of_every::<PermissionLevel>();
    let reviewed = <&'static str>::from(PermissionLevel::Reviewed);
    let readonly = <&'static str>::from(PermissionLevel::Readonly);
    let ask = <&'static str>::from(PermissionLevel::Ask);
    let yolo = <&'static str>::from(PermissionLevel::Yolo);
    let execution_modes = sql_list_of_every::<ExecutionMode>();
    let convert_outcomes = format!(
        "{}, {}",
        sql_list_of_every::<ConvertedFileOutcome>(),
        sql_list_of_every::<SessionConvertSkipReason>()
    );
    let session_modes = sql_list_of_every::<SessionMode>();
    let build = <&'static str>::from(SessionMode::Build);
    let link_kinds = sql_list_of_every::<SessionLinkKind>();
    let closed = <&'static str>::from(SessionState::Closed);
    let purging = <&'static str>::from(SessionState::PurgeRequested);
    format!(
        "
-- ---------------------------------------------------------------------------
-- The composer's unsent draft and the review notes on a session's diff.
-- ---------------------------------------------------------------------------
-- One row per composer, so a half-typed message survives a restart and reaches
-- the person's other devices. Send clears it to no words and no extras, and the
-- row stays so its revision keeps counting. A lead message a Stop or an
-- interrupt returns joins it whole.
CREATE TABLE session_drafts (
  session_id  TEXT NOT NULL,
  child_handle TEXT NOT NULL DEFAULT '',        -- the lead has no child handle
  text        TEXT NOT NULL,
  extras      TEXT,                             -- JSON: files, skill picks, turn speed, repository
  revision    INTEGER NOT NULL CHECK (revision >= 1), -- one more at each save and return
  updated_at  TEXT NOT NULL,                    -- RFC 3339 UTC, ms precision
  return_base_revision INTEGER CHECK (return_base_revision BETWEEN 0 AND revision - 1),
  edited_queue_item_id TEXT,
  earlier_edited_queue_item_ids TEXT NOT NULL DEFAULT '[]',
  PRIMARY KEY (session_id, child_handle)
) STRICT;

-- One outcome per file or resource content. Until publication the refusal describes
-- an interrupted copy. A row with neither artifact nor refusal is a cancellation.
CREATE TABLE session_staged_attachments (
  session_id         TEXT NOT NULL,
  artifact_id        TEXT,                      -- by value: a higher crate's table
  client_staging_id  TEXT NOT NULL,
  position           INTEGER NOT NULL,          -- staging order within the session
  staged_at          TEXT NOT NULL,             -- RFC 3339 UTC, ms precision
  refusal            TEXT CHECK (refusal IS NULL OR (artifact_id IS NULL AND json_valid(refusal))),
  PRIMARY KEY (session_id, position),
  UNIQUE (session_id, artifact_id)
) STRICT, WITHOUT ROWID;

-- A retry finds the item already staged under its client staging id.
CREATE INDEX idx_session_staged_attachments_staging_id
  ON session_staged_attachments(session_id, client_staging_id);

-- One press is reserved before Git runs. Progress recovers a lost reply. Only the
-- session event log records the outcome for the conversation.
CREATE TABLE session_git_actions (
  session_id    TEXT NOT NULL,
  act_id        TEXT NOT NULL,
  preview_key   TEXT NOT NULL,
  expected_key  TEXT NOT NULL,
  progress      TEXT NOT NULL CHECK (json_valid(progress)),
  retried       INTEGER NOT NULL DEFAULT 0 CHECK (retried IN (0, 1)),
  PRIMARY KEY (session_id, act_id)
) STRICT, WITHOUT ROWID;

-- A pending receipt owns the selected note ids and the original request until settlement.
-- Only the request digest and response are retained for an idempotent replay.
CREATE TABLE session_review_submissions (
  session_id              TEXT NOT NULL,
  client_idempotency_key  TEXT NOT NULL,
  request_digest          TEXT NOT NULL,
  publication             TEXT,
  result                  TEXT,
  PRIMARY KEY (session_id, client_idempotency_key),
  CHECK ((publication IS NULL) <> (result IS NULL))
) STRICT, WITHOUT ROWID;

CREATE INDEX idx_session_review_pending ON session_review_submissions(session_id)
  WHERE publication IS NOT NULL;

-- Each note is held until it is sent as a steer, posted with a review or
-- discarded. The client mints its id, so a resent add is one note. Whether its
-- line is still in that side's file is read from git on each read, never stored.
CREATE TABLE session_review_notes (
  session_id            TEXT NOT NULL,
  note_id               TEXT NOT NULL,
  retired               INTEGER NOT NULL DEFAULT 0 CHECK (retired IN (0, 1)),
  scope                 TEXT CHECK (scope IN ({review_note_scopes})),
  base                  TEXT,
  head_commit_id        TEXT,
  working_tree_blob_id  TEXT,                   -- absent for a deletion or a committed pair
  request_number        INTEGER CHECK (request_number IS NULL OR request_number >= 1),
  request_url           TEXT,
  review_branch         TEXT,
  path                  TEXT,
  old_path              TEXT,
  side                  TEXT CHECK (side IN ({review_note_sides})),
  line                  INTEGER CHECK (line >= 1),
  start_line            INTEGER CHECK (start_line IS NULL OR start_line BETWEEN 1 AND line),
  quote                 TEXT,
  body                  TEXT,
  created_at            TEXT,                   -- RFC 3339 UTC, ms precision
  updated_at            TEXT,
  PRIMARY KEY (session_id, note_id),
  CHECK (
    (retired = 0 AND scope IS NOT NULL AND base IS NOT NULL AND path IS NOT NULL
     AND side IS NOT NULL AND line IS NOT NULL AND quote IS NOT NULL AND body IS NOT NULL
     AND created_at IS NOT NULL AND updated_at IS NOT NULL
     AND ((scope = '{changes}' AND head_commit_id IS NULL)
       OR (scope <> '{changes}' AND head_commit_id IS NOT NULL AND working_tree_blob_id IS NULL)))
    OR
    (retired = 1 AND scope IS NULL AND base IS NULL AND head_commit_id IS NULL
     AND working_tree_blob_id IS NULL AND request_number IS NULL AND request_url IS NULL AND review_branch IS NULL
     AND path IS NULL AND old_path IS NULL AND side IS NULL AND line IS NULL AND start_line IS NULL
     AND quote IS NULL AND body IS NULL AND created_at IS NULL AND updated_at IS NULL)
  )
) STRICT, WITHOUT ROWID;

-- ---------------------------------------------------------------------------
-- The latest context reading of each session.
-- ---------------------------------------------------------------------------
-- Position zero is the latest reading. A driver that cannot reread a cut also keeps the last
-- report of each retained turn. The session's close deletes both. Compaction state is live only.
CREATE TABLE session_context_readings (
  session_id           TEXT NOT NULL,
  turn_position        INTEGER NOT NULL CHECK (turn_position >= 0),
  provider_name        TEXT NOT NULL,
  window_tokens        INTEGER CHECK (window_tokens >= 1),
  -- A provider can report usage and window size without disclosing its compaction limit.
  model_window_tokens  INTEGER CHECK (model_window_tokens >= 1),
  bound_percent        REAL CHECK (bound_percent BETWEEN 0 AND 100),
  top_stop_percent     REAL CHECK (top_stop_percent BETWEEN 0 AND 100),
  -- NULL until the provider reports what the session loads.
  bottom_stop_percent  REAL
                       CHECK (bottom_stop_percent IS NULL OR bottom_stop_percent BETWEEN 0 AND 100),
  session_override     INTEGER CHECK (session_override IN (0, 1)),
  usage                TEXT,                    -- JSON: measured usage or an exceeded window
  CHECK (window_tokens IS NOT NULL OR (turn_position = 0 AND model_window_tokens IS NULL
    AND usage IS NOT NULL AND json_valid(usage) AND json_type(usage, '$.exceeded') IS 'true')),
  CHECK (
    (model_window_tokens IS NULL AND bound_percent IS NULL AND top_stop_percent IS NULL
      AND bottom_stop_percent IS NULL AND session_override IS NULL)
    OR (model_window_tokens IS NOT NULL AND bound_percent IS NOT NULL
      AND top_stop_percent IS NOT NULL AND session_override IS NOT NULL)
  ),
  PRIMARY KEY (session_id, turn_position)
) STRICT, WITHOUT ROWID;

-- ---------------------------------------------------------------------------
-- The session directory: one row per session this daemon hosts, its groups,
-- links, tags and related lists.
-- ---------------------------------------------------------------------------
-- A project's named groups. A chat has none.
CREATE TABLE session_groups (
  -- The rowid, declared so a VACUUM keeps it: the search index keys its rows on it.
  rowid        INTEGER PRIMARY KEY,
  id           TEXT NOT NULL UNIQUE,
  project_id   TEXT NOT NULL,                   -- the project record the group belongs to
  name         TEXT NOT NULL,                   -- the person's own casing, for display
  -- The full-Unicode case fold of name, written by the store on every insert and rename.
  name_folded  TEXT NOT NULL,
  created_at   TEXT NOT NULL
) STRICT;

-- A group's name is unique in its project ignoring case, compared on its fold.
CREATE UNIQUE INDEX idx_session_groups_name_folded ON session_groups(project_id, name_folded);

CREATE TABLE sessions (
  -- The rowid, declared so a VACUUM keeps it: the search index keys its rows on it.
  rowid                      INTEGER PRIMARY KEY,
  id                         TEXT NOT NULL UNIQUE,
  -- Set at creation; changes only when a chat is converted to a project.
  shape                      TEXT NOT NULL CHECK(shape IN ({shapes})),
  state                      TEXT NOT NULL CHECK(state IN ({states})),
  name                       TEXT,              -- NULL while unnamed
  -- The first user message's opening, cut to the session name's bound.
  first_message_preview      TEXT,
  branch                     TEXT,
  pinned_at                  TEXT,              -- NULL while not pinned; pinned rows sort by it
  muted_at                   TEXT,              -- NULL while not muted
  workflow_definition_id     TEXT,              -- workflow holding unattended runs here
  scratch_for_definition_id  TEXT,              -- the definition a scratch session tries
  parent_session_id          TEXT,              -- the session a fork was taken from
  -- Where the session runs on a Windows computer, as the place's wire JSON; NULL elsewhere.
  -- Written at creation and never changed.
  place                      TEXT,
  -- How the session's most recent run to end its working time left it. The session reads waiting
  -- while any of its runs waits, else running while any works, else this.
  last_run_outcome           TEXT NOT NULL DEFAULT '{idle}'
                             CHECK(last_run_outcome IN ({last_run_outcomes})),
  created_at                 TEXT NOT NULL,     -- RFC 3339 UTC, ms precision
  updated_at                 TEXT NOT NULL,
  last_activity_at           TEXT NOT NULL,
  -- When the session's current work started: set by the run state change that first finds a run
  -- of the session working, kept while any run works or waits, NULL once none does. A rebuild of
  -- the row keeps it, as it keeps the columns services write.
  work_started_at            TEXT,
  -- The one group of its project the session sits in; NULL for none and for every chat.
  group_id                   TEXT REFERENCES session_groups(id),
  -- The folder a requested working-folder move goes to, applied at the active run's next
  -- boundary; NULL while no move waits.
  pending_working_folder     TEXT,
  -- The workspace the waiting move was asked for, set and cleared with the folder; a move whose
  -- session works in another workspace by then is dropped.
  pending_working_folder_workspace_id TEXT
                             CHECK((pending_working_folder IS NULL)
                                   = (pending_working_folder_workspace_id IS NULL)),
  -- The registered worktree the request named. A reused path cannot inherit
  -- a pending move. A personal checkout carries no daemon worktree id.
  pending_worktree_id        TEXT CHECK(pending_worktree_id IS NULL
                                        OR pending_working_folder IS NOT NULL),
  -- The level every process the session opens or resumes starts at, which the run queue's
  -- admission reads.
  permission_level           TEXT NOT NULL DEFAULT '{yolo}'
                             CHECK(permission_level IN ({permission_levels})),
  -- Only a temporary fall from Reviewed to Ask or Read-only keeps a separate choice.
  requested_permission_level TEXT CHECK(requested_permission_level IS NULL OR
                               (requested_permission_level = '{reviewed}'
                                AND permission_level IN ('{ask}', '{readonly}'))),
  -- The changes to the session's level and rules its provider process has not taken, the wire's
  -- JSON list, empty while none waits; every start clears it, since no process outlives the daemon.
  waiting_changes            TEXT NOT NULL DEFAULT '[]',
  -- The folders outside the session's worktree that the person's own provider settings let it
  -- write, the wire's JSON list as its driver last reported them, empty while none is.
  added_folders              TEXT NOT NULL DEFAULT '[]'
) STRICT;

CREATE INDEX idx_sessions_group ON sessions(group_id);
CREATE UNIQUE INDEX idx_sessions_scratch ON sessions(scratch_for_definition_id)
  WHERE scratch_for_definition_id IS NOT NULL AND state NOT IN ('{closed}', '{purging}');
-- The list's shape grouping and the chats count.
CREATE INDEX idx_sessions_shape_state ON sessions(shape, state);
-- A purge's unlinking of the purged session's forks.
CREATE INDEX idx_sessions_parent ON sessions(parent_session_id) WHERE parent_session_id IS NOT NULL;
-- A search by tag and words reads each tagged session's rowid and last activity from here alone.
CREATE INDEX idx_sessions_activity ON sessions(id, last_activity_at);

-- A session's close deletes its kept context reading in the close's own write.
CREATE TRIGGER trg_session_context_reading_close AFTER UPDATE OF state ON sessions
WHEN NEW.state = '{closed}'
BEGIN
  DELETE FROM session_context_readings WHERE session_id = NEW.id;
END;

-- Each session.create's idempotency key, the session it made and where that session works: its
-- project (NULL for a chat), its execution mode, the group it asked for (NULL for none, and for
-- every chat), the account its lead was born on, the current one that write's guard held, and
-- where in the mount the session works, NULL at the mount's root. Written in the session.created
-- write, so a retry with the key, or the daemon's start, finishes a session left provisioning.
CREATE TABLE session_create_requests (
  client_idempotency_key  TEXT NOT NULL PRIMARY KEY,
  session_id              TEXT NOT NULL UNIQUE,
  project_id              TEXT,
  execution_mode          TEXT NOT NULL CHECK(execution_mode IN ({execution_modes})),
  group_id                TEXT,
  provider_account_id     TEXT NOT NULL,
  fork_result             TEXT CHECK(fork_result IS NULL OR json_valid(fork_result)),
  request_head            TEXT CHECK(request_head IS NULL OR
                                    (project_id IS NOT NULL AND json_valid(request_head))),
  directory               TEXT,
  -- A repair must never silently bind a different checkout when this directory disappears.
  directory_required      INTEGER NOT NULL DEFAULT 0 CHECK(directory_required IN (0, 1)),
  -- NULL for a chosen model. A provider choice is pending until the first opening
  -- records its answer. Zero keeps a resolved choice recognizable on a create retry.
  provider_model_pending  INTEGER CHECK(provider_model_pending IN (0, 1)),
  -- Only opening values not already recorded in the request or session.created.
  opening_level           TEXT CHECK(opening_level IN ({permission_levels})),
  opening_controls        TEXT CHECK(opening_controls IS NULL OR json_valid(opening_controls)),
  permission_level        TEXT CHECK(permission_level IN ({permission_levels})),
  session_mode            TEXT CHECK(session_mode IN ({session_modes}))
) STRICT;

-- A project's sessions, which its rules reach, found by the project they were made in.
CREATE INDEX idx_session_create_requests_project ON session_create_requests(project_id);

-- Each request to try an open sidekick can be replayed even after its chat is closed.
CREATE TABLE scratch_session_keys (
  client_idempotency_key TEXT PRIMARY KEY,
  session_id TEXT NOT NULL REFERENCES session_create_requests(session_id) ON DELETE CASCADE
) STRICT;
CREATE INDEX idx_scratch_session_keys_session ON scratch_session_keys(session_id);

-- Each native source stays claimed until purge, including earlier placements of a
-- returning session. Native place is empty on systems without a Windows place.
CREATE TABLE session_imports (
  provider_name           TEXT NOT NULL,
  provider_session_id     TEXT NOT NULL,
  place                   TEXT NOT NULL,
  conversation_home       TEXT NOT NULL,
  session_id              TEXT NOT NULL REFERENCES session_create_requests(session_id)
                          ON DELETE CASCADE,
  PRIMARY KEY(provider_name, provider_session_id, place, conversation_home)
) STRICT;
CREATE INDEX idx_session_imports_session ON session_imports(session_id);

-- The last progress line for each provider. An interrupted import settles as stopped on reopen.
CREATE TABLE provider_import_progress (
  provider_name           TEXT NOT NULL PRIMARY KEY,
  progress                TEXT NOT NULL
) STRICT;

-- A plan handed to a fresh session: what its verdict fixed for the session it births, under the
-- fresh session's id as that create's idempotency key. The lead records the inherited model
-- or the default model and its catalog account as JSON. The first heading names the session.
CREATE TABLE session_hand_offs (
  session_id              TEXT NOT NULL PRIMARY KEY,
  client_idempotency_key  TEXT NOT NULL UNIQUE,
  plan_id                 TEXT NOT NULL UNIQUE,
  planning_session_id     TEXT NOT NULL,
  lead                    TEXT NOT NULL,
  permission_level        TEXT NOT NULL CHECK(permission_level IN ({permission_levels})),
  title                   TEXT NOT NULL,
  device_id               TEXT NOT NULL,
  seed_queued             INTEGER NOT NULL DEFAULT 0 CHECK(seed_queued IN (0, 1)),
  end_requested           INTEGER NOT NULL DEFAULT 0 CHECK(end_requested IN (0, 1))
) STRICT;

-- The purge mark's refusal finds a planning session's hand-offs by it.
CREATE INDEX idx_session_hand_offs_planning ON session_hand_offs(planning_session_id);
CREATE INDEX idx_session_hand_offs_pending ON session_hand_offs(session_id)
 WHERE seed_queued = 0 OR end_requested = 1;

-- History only. This receipt cannot start a new hand-off or retry an old send.
CREATE TABLE session_admitted_seeds (
  session_id           TEXT PRIMARY KEY REFERENCES session_create_requests(session_id)
                       ON DELETE CASCADE,
  artifact_id          TEXT NOT NULL UNIQUE,
  plan_id              TEXT NOT NULL,
  planning_session_id  TEXT NOT NULL,
  queue_item_id        TEXT NOT NULL UNIQUE,
  title                TEXT NOT NULL,
  provider_name        TEXT NOT NULL,
  prompt_digest        BLOB NOT NULL CHECK(length(prompt_digest) = 32),
  transcript_size      INTEGER NOT NULL CHECK(transcript_size >= 0),
  transcript_digest    TEXT NOT NULL
) STRICT;

-- Reserve a private transcript before its first write. The session publication
-- removes the reservation in the same transaction. A local fork has no transfer.
-- Retain a removal proof until a later process observes the file absent when
-- flushing the directory cannot commit a removal. A superseded ticket keeps
-- only its private temporary namespace and leaves the active slot available.
CREATE TABLE session_pending_transcripts (
  session_id           TEXT NOT NULL,
  transfer_id          TEXT,
  ticket               TEXT PRIMARY KEY,
  proof                TEXT NOT NULL CHECK(json_valid(proof)),
  retired_by           TEXT,
  stage_only           INTEGER NOT NULL DEFAULT 0 CHECK(stage_only IN (0,1))
) STRICT;
CREATE UNIQUE INDEX idx_pending_transcript_session
  ON session_pending_transcripts(session_id) WHERE stage_only=0;
CREATE UNIQUE INDEX idx_pending_transcript_transfer
  ON session_pending_transcripts(transfer_id) WHERE stage_only=0;

-- A chat's conversion: the session.convert key it runs under, the project mount it attached and
-- the working tree it copies into, written as soon as the mount is, so a retry resumes there. One
-- per chat. Keep both folder identities and the current batch of unpublished copies.
CREATE TABLE session_convert_requests (
  client_idempotency_key  TEXT NOT NULL PRIMARY KEY,
  session_id              TEXT NOT NULL UNIQUE,
  repo_mount_id           TEXT NOT NULL,
  working_tree            TEXT NOT NULL,
  folders                 TEXT NOT NULL CHECK(json_valid(folders)),
  pending_copies          TEXT CHECK(pending_copies IS NULL OR json_valid(pending_copies))
) STRICT;

-- Each workspace file a conversion has dealt with, recorded as its copy lands: copied, or not
-- copied with the reason. A file is keyed by its path's stable bytes, the system's own form of each
-- name, and shown by its path as text, a name that is not Unicode written lossily. A resumed
-- conversion skips every key here and counts from these rows.
CREATE TABLE session_convert_files (
  session_id  TEXT NOT NULL,
  path_key    BLOB NOT NULL,
  path        TEXT NOT NULL,
  outcome     TEXT NOT NULL CHECK(outcome IN ({convert_outcomes})),
  PRIMARY KEY (session_id, path_key)
) STRICT, WITHOUT ROWID;

-- What a session holds outside its event log that the spawn path reads: configuration the person
-- set, never rebuilt from events.
CREATE TABLE session_console_state (
  session_id          TEXT NOT NULL PRIMARY KEY,
  -- This session's own bound on the steps of one turn; NULL falls back to the machine's value.
  -- Zero would forbid the turn it bounds.
  max_steps_per_turn  INTEGER
                      CHECK (max_steps_per_turn IS NULL OR max_steps_per_turn >= 1),
  advisor_model       TEXT,                     -- the session's own advisor model; NULL when off
  -- Whether the session's advisor was ever set, so a row another column made reads as unset.
  advisor_set         INTEGER NOT NULL DEFAULT 0 CHECK (advisor_set IN (0, 1)),
  -- The session's own Auto memory switch, 1 on and 0 off; NULL until the person first sets it,
  -- while the provider's own settings decide.
  auto_memory         INTEGER CHECK (auto_memory IS NULL OR auto_memory IN (0, 1)),
  -- A local speaking voice override. NULL follows the app-wide preference.
  call_voice          TEXT,
  -- The session's compaction threshold. NULL follows the provider's setting.
  auto_compact_percent REAL CHECK (auto_compact_percent > 0 AND auto_compact_percent <= 100),
  -- The composer's mode the provider last took; a restart resumes in it.
  session_mode        TEXT NOT NULL DEFAULT '{build}'
                      CHECK (session_mode IN ({session_modes})),
  updated_at          TEXT NOT NULL
) STRICT;

-- One row per pair of sessions and kind, written or bumped when the event that makes it is
-- recorded. Only a related row is ever deleted.
CREATE TABLE session_links (
  source_session_id  TEXT NOT NULL,
  target_session_id  TEXT NOT NULL,
  kind               TEXT NOT NULL CHECK (kind IN ({link_kinds})),
  use_count          INTEGER NOT NULL DEFAULT 1 CHECK (use_count >= 1),
  first_at           TEXT NOT NULL,
  last_at            TEXT NOT NULL,             -- a link's weight halves every 30 days from here
  PRIMARY KEY (source_session_id, target_session_id, kind)
) STRICT;

CREATE INDEX idx_session_links_target ON session_links(target_session_id, source_session_id);

-- Any number of tags per session, nested with '/'; a prefix match on the fold finds a parent's
-- children.
CREATE TABLE session_tags (
  -- The rowid, declared so a VACUUM keeps it: the search index keys its rows on it.
  rowid       INTEGER PRIMARY KEY,
  session_id  TEXT NOT NULL,
  tag         TEXT NOT NULL,                    -- as written, for display
  tag_folded  TEXT NOT NULL,
  UNIQUE (session_id, tag_folded)
) STRICT;

-- Covers the tags-in-use read, which takes one spelling per fold from the index alone.
CREATE INDEX idx_session_tags_tag ON session_tags(tag_folded, tag);

-- Each session's ranked related list, computed ahead so a read is one lookup.
CREATE TABLE session_related (
  session_id          TEXT NOT NULL,
  related_session_id  TEXT NOT NULL,
  score               REAL NOT NULL,
  PRIMARY KEY (session_id, related_session_id)
) STRICT;

CREATE INDEX idx_session_related_score ON session_related(session_id, score DESC);
-- A purge deletes the entries naming the purged session from every other session's list.
CREATE INDEX idx_session_related_related ON session_related(related_session_id);
"
    )
}

/// When every test session was made and last active.
#[cfg(any(test, feature = "test-support"))]
const TEST_SESSION_ROW_AT: &str = "2026-10-18T09:00:00.000Z";

/// Stores the session `session_id`, an active chat named `name` running in `place` (the place's
/// wire JSON), each `None` left unset, as the directory stores one, for other tables' tests.
#[cfg(any(test, feature = "test-support"))]
pub fn insert_session_row(
    connection: &rusqlite::Connection,
    session_id: &str,
    name: Option<&str>,
    place: Option<&str>,
) {
    // Cached, so a test storing many sessions compiles the statement and its triggers once.
    connection
        .prepare_cached(
            "INSERT INTO sessions (id, shape, state, name, place, created_at, updated_at, \
             last_activity_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?6, ?6)",
        )
        .expect("the test's insert prepares")
        .execute(rusqlite::params![
            session_id,
            <&'static str>::from(SessionShape::Chat),
            <&'static str>::from(SessionState::Active),
            name,
            place,
            TEST_SESSION_ROW_AT
        ])
        .expect("the test stores a session");
}

// Reads a row only while the session the `@sessionId` parameter names has a directory row.
const SESSION_EXISTS_SQL: &str = "SELECT 1 FROM sessions WHERE id = @sessionId";

/// Whether the session has a directory row, read on `reader`. Fails when SQLite refuses the read.
pub fn session_exists(reader: &Connection, session_id: &SessionId) -> rusqlite::Result<bool> {
    reader
        .prepare_cached(SESSION_EXISTS_SQL)?
        .exists(named_params! { "@sessionId": session_id.text().as_str() })
}

/// Holds only while the session has a directory row: the write refuses and rolls back otherwise.
pub fn session_exists_statement(session_id: &SessionId) -> WriteStatement {
    WriteStatement {
        sql: Cow::Borrowed(SESSION_EXISTS_SQL),
        bindings: StatementBindings::Named(vec![text_binding(
            "@sessionId",
            session_id.text().as_str(),
        )]),
        expected_row_count: Some(1),
    }
}

const SESSION_STATE_SQL: &str = "SELECT state FROM sessions WHERE id = ?";

/// A session's state from its directory row, or `None` for a session with no row.
pub fn read_session_state(
    reader: &Connection,
    session_id: &SessionId,
) -> rusqlite::Result<Option<SessionState>> {
    reader
        .prepare_cached(SESSION_STATE_SQL)?
        .query_row([session_id.text().as_str()], |row| {
            text_column(row, 0, closed_word)
        })
        .optional()
}

/// [`read_session_state`] as one short read on `pool`.
pub async fn read_session_state_through<Failure>(
    pool: &DatabaseReadPool,
    session_id: SessionId,
) -> Result<Option<SessionState>, Failure>
where
    Failure: From<DatabaseReadError> + From<rusqlite::Error> + Send + 'static,
{
    pool.read(ReadLength::Short, move |reader| -> Result<_, Failure> {
        Ok(read_session_state(reader, &session_id)?)
    })
    .await
}
