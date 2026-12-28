//! Checkpoint writes and reads for undo, preview, commands and edits. An undo includes the point
//! itself, later positions in its run, and each later lead run. Versions and commands belong to
//! the turn's latest checkpoint, regardless of when the prompt was sent.
//!
//! [`kept`] excludes points an undo already cut, [`shadows`] tracks large files, [`uncovered`]
//! names missing captures and [`relocation`] moves checkpoints with their project.

use std::borrow::Cow;
use std::collections::HashSet;
use std::sync::LazyLock;

use rusqlite::types::Value as SqlValue;
use rusqlite::{Connection, OptionalExtension as _, Row, ToSql, named_params};
use sidekicks_contracts::event::envelope::{SourceEpoch, SourcePosition};
use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::provider::tool_call::ToolCallId;
use sidekicks_contracts::release_manifest::Sha256Hex;
use sidekicks_contracts::repo::git_reads::GitObjectId;
use sidekicks_contracts::repo::mount::RepoMountId;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::queue::QueueItemId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::restore::SnapshotId;
use sidekicks_contracts::transcript::turn_attribution::EpochPosition;
use sidekicks_contracts::wire::id::{IdError, UuidText, UuidTextForm, mint_uuid_v7};
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_store::database::statement::{
    DATABASE_NOW_SQL, StatementBindings, WriteStatement, nullable_text_binding, text_binding,
};
use sidekicks_store::database::stored_column::{
    closed_word, optional_text_column, safe_int_column, text_column, unsigned_integer_column,
};

use crate::checkpoints::schema::{
    CheckpointVersionContent, CheckpointVersionKind, CheckpointVersionLeg, NotKeptReason,
};
use crate::checkpoints::store::shadows::ShadowId;
use crate::run::checkout::RunCheckout;

// A prompt already kept keeps its first checkpoint: a steer that lands again writes nothing.
static INSERT_CHECKPOINT_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "INSERT INTO session_checkpoints
  (checkpoint_id, session_id, message_sequence, run_id, turn_number, epoch, position, created_at,
   turn_opening_id)
  VALUES (@checkpointId, @sessionId, @messageSequence, @runId, @turnNumber, @epoch, @position,
          {DATABASE_NOW_SQL}, @turnOpeningId)
  ON CONFLICT (session_id, message_sequence) DO NOTHING"
    )
});

// A turn start's one checkpoint, chosen in the write: before its opening prompt at
// `@openingSequence` where no checkpoint holds that prompt yet, else at the sequence the session's
// log gives its next event, which is the turn start whose append's prelude this statement rides
// (that append writes no event before the start), naming the opening queue item.
static INSERT_TURN_START_CHECKPOINT_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "INSERT INTO session_checkpoints
  (checkpoint_id, session_id, message_sequence, run_id, turn_number, turn_opening_id, epoch,
   position, created_at)
  SELECT @checkpointId, @sessionId,
         CASE WHEN prompt.is_new THEN @openingSequence
              ELSE COALESCE((SELECT MAX(sequence) FROM session_events
                              WHERE session_id = @sessionId) + 1, 0) END,
         @runId, @turnNumber,
         CASE WHEN prompt.is_new THEN NULL ELSE @turnOpeningId END,
         @epoch, @position, {DATABASE_NOW_SQL}
    FROM (SELECT @openingSequence IS NOT NULL
                 AND NOT EXISTS (SELECT 1 FROM session_checkpoints
                                  WHERE session_id = @sessionId
                                    AND message_sequence = @openingSequence) AS is_new) AS prompt"
    )
});

// The version takes the checkpoint's next sequence, so the order recorded is the order kept.
const INSERT_VERSION_SQL: &str = "INSERT INTO checkpoint_versions
  (checkpoint_id, sequence, path, leg, kind, copy_hash, permissions,
   not_kept_reason, parent_real_path, window_id, shadow_id, tool_call_id, line_count, after_image,
   executing_run_id)
  VALUES (@checkpointId,
          (SELECT COALESCE(MAX(sequence) + 1, 0) FROM checkpoint_versions
            WHERE checkpoint_id = @checkpointId),
          @path, @leg, @kind, @copyHash, @permissions, @notKeptReason,
          @parentRealPath, @windowId, @shadowId, @toolCallId, @lineCount, @image, @executingRun)";

static OPEN_WINDOW_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "INSERT INTO checkpoint_commands
  (window_id, checkpoint_id, tree_before, head_before, commit_before, git_common_dir,
   ignored_folders, repo_mount_id, command, tool_call_id, apart_run_id, executing_run_id,
   started_at)
  VALUES (@windowId, @checkpointId, @treeBefore, @headBefore, @commitBefore, @gitCommonDir,
          @ignoredFolders, @repoMountId, @command, @toolCallId, @apartRunId, @executingRunId,
          {DATABASE_NOW_SQL})"
    )
});

// Closes an open window; refused for a window unknown or already closed.
static CLOSE_WINDOW_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "UPDATE checkpoint_commands
  SET tree_after = @treeAfter, head_after = @headAfter, commit_after = @commitAfter,
      covered = @covered, comparison = @comparison,
      ended_at = {DATABASE_NOW_SQL}
  WHERE window_id = @windowId AND ended_at IS NULL"
    )
});

/// A select of the checkpoint columns [`stored_checkpoint_of`] reads, in its order, with `$tail`.
macro_rules! select_checkpoints {
    ($tail:literal) => {
        concat!(
            "SELECT checkpoint_id, session_id, message_sequence, run_id, turn_number, epoch, ",
            "position,
       created_at, turn_opening_id
  FROM session_checkpoints ",
            $tail
        )
    };
}

// The checkpoint of the turn running now: a run id is a UUIDv7, so the ids' order is the order the
// runs were made, and in a run the latest run position is the latest place in its turns. Only a
// lead run opens or steers a turn, so only a lead run keeps a checkpoint. Read on the checkpoints'
// run position index, from its end.
const NEWEST_CHECKPOINT_SQL: &str = select_checkpoints!(
    "WHERE session_id = @sessionId AND run_id <> checkpoint_id
     ORDER BY run_id DESC, epoch DESC, position DESC LIMIT 1"
);

#[macro_use]
mod selection;

// Per path, the earliest version of the checkpoints after the point: the earliest checkpoint, then
// the earliest sequence in it. Every kind is kept, so a path with no copy is still named.
const VERSIONS_AFTER_SQL: &str = concat!(
    "SELECT checkpoint_id, sequence, path, leg, kind, copy_hash,
       not_kept_reason, parent_real_path, window_id, shadow_id, permissions,
       tool_call_id, line_count
  FROM (SELECT versions.*,
               ROW_NUMBER() OVER (PARTITION BY versions.path
                                  ORDER BY ",
    reached_order!(),
    ", versions.sequence)
                 AS earliest
          FROM checkpoint_versions AS versions
          JOIN session_checkpoints AS checkpoints
            ON checkpoints.checkpoint_id = versions.checkpoint_id
         WHERE ",
    selected_versions!(),
    ")
 WHERE earliest = 1
 ORDER BY path"
);

const COPY_HASHES_SQL: &str = "SELECT DISTINCT versions.copy_hash
  FROM checkpoint_versions AS versions
  JOIN session_checkpoints AS checkpoints ON checkpoints.checkpoint_id = versions.checkpoint_id
 WHERE checkpoints.session_id = @sessionId AND versions.copy_hash IS NOT NULL
 UNION
 SELECT json_extract(saved.value, '$.version.content.Copy.hash')
   FROM session_restores AS pending, json_each(pending.files_plan, '$.plan.versions') AS saved
  WHERE pending.session_id = @sessionId AND pending.files_plan IS NOT NULL
    AND json_extract(saved.value, '$.version.content.Copy.hash') IS NOT NULL";

// The edits whose copy failed, including calls the provider did not name.
static FAILED_EDITS_SQL: LazyLock<String> = LazyLock::new(|| {
    let edit = <&'static str>::from(CheckpointVersionLeg::Edit);
    let not_kept = <&'static str>::from(CheckpointVersionKind::NotKept);
    let failed = <&'static str>::from(NotKeptReason::Failed);
    format!(
        "SELECT versions.path, versions.tool_call_id
  FROM checkpoint_versions AS versions
  JOIN session_checkpoints AS checkpoints ON checkpoints.checkpoint_id = versions.checkpoint_id
 WHERE {}
   AND versions.leg = '{edit}' AND versions.kind = '{not_kept}'
   AND versions.not_kept_reason = '{failed}'
 ORDER BY {}, versions.sequence",
        selected_versions!(),
        reached_order!(),
    )
});

const OPEN_WINDOWS_SQL: &str = "SELECT commands.window_id, checkpoints.session_id
  FROM checkpoint_commands AS commands
  JOIN session_checkpoints AS checkpoints ON checkpoints.checkpoint_id = commands.checkpoint_id
 WHERE commands.ended_at IS NULL
 ORDER BY commands.rowid";

pub(crate) mod files;
pub mod kept;
mod predecessor;
pub mod relocation;
pub mod restores;
pub mod shadows;
pub mod uncovered;

/// The daemon-minted id of one command window, which its open and its close name.
#[derive(serde::Serialize, serde::Deserialize, Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct CommandWindowId(UuidTextForm);

impl CommandWindowId {
    /// A fresh window id.
    pub fn mint() -> Self {
        Self(UuidTextForm::from(mint_uuid_v7()))
    }

    /// Its lowercase UUID text, as the rows keep it.
    pub fn text(&self) -> UuidText {
        self.0.text()
    }

    /// Reads a stored window id back; refuses anything but the UUID text form.
    pub fn parse(text: &str) -> Result<Self, IdError> {
        UuidTextForm::new(text).map(Self)
    }
}

/// The part of the session a restore keeps.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum CheckpointBoundary {
    /// Only named calls on this helper run, including when they were captured
    /// under another run's prompt. This never selects a session turn.
    Helper {
        /// The provider's unambiguous tool calls after agreement.
        calls: Vec<ToolCallId>,
    },
    /// Before a local turn or steer.
    BeforeMessage,
    /// At a turn end for which the daemon has no next turn's opening.
    AfterTurn {
        /// Last position kept, including any steers in this turn.
        last_position: SourcePosition,
        /// The turn end's sequence.
        end: SafeInt<0>,
    },
    /// Before any local turn was recorded.
    Start,
    /// Before applying a cloud task's changes.
    BringBack,
}

/// A stable point in the session log and the corresponding position in its run.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Checkpoint {
    /// The point's relation to the named prompt.
    pub boundary: CheckpointBoundary,
    /// The checkpoint, by the snapshot id a client names it with.
    pub checkpoint_id: SnapshotId,
    /// Its session.
    pub session_id: SessionId,
    /// The prompt's sequence in the session's log, or the turn start's own for a turn no new
    /// message of the person's opened.
    pub message_sequence: SafeInt<0>,
    /// The run the prompt opened or steered a turn of.
    pub run_id: RunId,
    /// That turn's number on the run, which never repeats.
    pub turn_number: SafeInt<1>,
    /// The run's execution epoch and the prompt's run position in it.
    pub turn: EpochPosition,
}

impl Checkpoint {
    /// A native helper owns calls rather than the surrounding lead turn.
    pub fn is_helper(&self) -> bool {
        matches!(self.boundary, CheckpointBoundary::Helper { .. })
    }

    fn helper_calls_json(&self) -> Option<String> {
        let CheckpointBoundary::Helper { calls } = &self.boundary else {
            return None;
        };
        Some(serde_json::to_string(calls).expect("call ids serialize"))
    }

    /// A cloud application uses its own snapshot id in place of a local run. Undoing it
    /// reaches only those paths, even after another local turn ran.
    pub fn is_bring_back(&self) -> bool {
        self.boundary == CheckpointBoundary::BringBack
    }

    /// The last event kept for the stops and the turn end on a provider-only recovery.
    pub fn stop_sequence(&self) -> i64 {
        match self.boundary {
            CheckpointBoundary::AfterTurn { end, .. } => i64::from(end),
            CheckpointBoundary::Start => 0,
            CheckpointBoundary::BeforeMessage
            | CheckpointBoundary::BringBack
            | CheckpointBoundary::Helper { .. } => i64::from(self.message_sequence),
        }
    }

    /// A local turn's later lead runs, or no other run for a cloud task.
    pub fn later_runs(&self, reader: &Connection) -> rusqlite::Result<Vec<RunId>> {
        if self.is_bring_back() || self.is_helper() {
            return Ok(Vec::new());
        }
        kept::read_later_run_ids(reader, self.session_id, self.run_id)
    }
}

/// A checkpoint as its row holds it, with when it was recorded.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StoredCheckpoint {
    /// The checkpoint.
    pub checkpoint: Checkpoint,
    /// When it was recorded.
    pub created_at: WireInstant,
    /// The queue item the start of a turn no new message of the person's opened was opened with:
    /// a review, or a message an earlier turn already sent. `None` on a prompt's checkpoint, whose
    /// own sent message names its queue item, and on a turn no queue item opened.
    pub turn_opening_id: Option<QueueItemId>,
}

/// One change a turn recorded to a path: which leg saw it and what was kept of the path before.
#[derive(serde::Serialize, serde::Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct CheckpointVersion {
    /// The path changed.
    pub path: FilesystemPath,
    /// The leg that recorded it.
    pub leg: CheckpointVersionLeg,
    /// What was kept of the path before the change.
    pub content: CheckpointVersionContent,
    /// The real path of the folder holding it when recorded, which an undo compares.
    pub parent_real_path: FilesystemPath,
    /// The command window it fell in, `None` on an edit.
    pub window_id: Option<CommandWindowId>,
    /// The provider's tool call that made an edit version, `None` on a command's, whose window
    /// names its tool call; SQLite refuses one beside a window.
    pub tool_call_id: Option<ToolCallId>,
}

/// A version as its row holds it, with the checkpoint it belongs to and its order there.
#[derive(serde::Serialize, serde::Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct StoredCheckpointVersion {
    /// The checkpoint it belongs to.
    pub checkpoint_id: SnapshotId,
    /// Its order in the checkpoint, from 0.
    pub sequence: SafeInt<0>,
    /// The version.
    pub version: CheckpointVersion,
    /// The write authorizing publication and any earlier writes the helper must retire.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(in crate::checkpoints) history: Option<Box<WriteHistory>>,
}

/// Only helper Undo retires writes before the last after-image, which can be another session's.
#[derive(serde::Serialize, serde::Deserialize, Clone, Debug, PartialEq, Eq)]
pub(in crate::checkpoints) struct WriteHistory {
    latest: CheckpointWrite,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    earlier_helper_writes: Vec<CheckpointWrite>,
    #[serde(skip_serializing_if = "Option::is_none")]
    predecessor: Option<Box<predecessor::Predecessor>>,
}

#[derive(serde::Serialize, serde::Deserialize, Clone, Debug, PartialEq, Eq)]
struct CheckpointWrite {
    session_id: SessionId,
    checkpoint_id: SnapshotId,
    sequence: SafeInt<0>,
    recorded_at: WireInstant,
    window_id: Option<CommandWindowId>,
    tool_call_id: Option<ToolCallId>,
    executing_run_id: Option<RunId>,
}

impl CheckpointWrite {
    /// Read the authorizing row projected by WRITES, excluding unselected siblings.
    fn read(row: &Row<'_>, session_id: SessionId) -> rusqlite::Result<Option<Self>> {
        let Some(checkpoint_id) = optional_text_column(row, 9, snapshot_id)? else {
            return Ok(None);
        };
        Ok(Some(Self {
            session_id,
            checkpoint_id,
            sequence: safe_int_column(row, 10)?,
            recorded_at: text_column(row, 11, WireInstant::try_from)?,
            window_id: optional_text_column(row, 12, |text| CommandWindowId::parse(&text))?,
            tool_call_id: optional_text_column(row, 13, ToolCallId::new)?,
            executing_run_id: optional_text_column(row, 14, |text| RunId::new(&text))?,
        }))
    }
}

/// A command window as it opens, before the command runs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommandWindowOpening {
    /// The window.
    pub window_id: CommandWindowId,
    /// The session's newest checkpoint when the command runs: its turn's opening or a later steer.
    pub checkpoint_id: SnapshotId,
    /// A separate run whose checkout the command used instead of the checkpoint's run.
    pub apart_run: Option<RunId>,
    /// The caller, independently of the checkpoint and process that own its images.
    pub executing_run_id: Option<RunId>,
    /// The before-capture's tree, `None` when it failed.
    pub tree_before: Option<GitObjectId>,
    /// The checkout's HEAD before, `None` when it had none.
    pub head_before: Option<GitObjectId>,
    /// The before-capture's commit, `None` when it failed.
    pub commit_before: Option<GitObjectId>,
    /// The repository's common git folder the before-capture went into, `None` when it failed.
    pub git_common_dir: Option<FilesystemPath>,
    /// The folders the project ignored at the before-capture, each an absolute path; kept only
    /// when the before-capture's tree is.
    pub ignored_folders: Vec<FilesystemPath>,
    /// The mount the checkout was on, whose lineage names the capture folder; `None` when the
    /// before-capture failed.
    pub repo_mount_id: Option<RepoMountId>,
    /// The command's text.
    pub command: String,
    /// The provider's tool call that ran it, `None` when no tool call did.
    pub tool_call_id: Option<ToolCallId>,
}

/// A command window as it closes, after the command ended.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommandWindowClosing {
    /// The window.
    pub window_id: CommandWindowId,
    /// The after-capture's tree, `None` when it failed.
    pub tree_after: Option<GitObjectId>,
    /// The checkout's HEAD after, `None` when it had none.
    pub head_after: Option<GitObjectId>,
    /// The after-capture's commit, `None` when it failed.
    pub commit_after: Option<GitObjectId>,
    /// Whether the before-capture was taken before the command ran.
    pub is_covered: bool,
    /// Only present when the whole command can be compared on recovery.
    pub comparison: Option<CommandComparison>,
}

/// A command's immutable recovery evidence, independent of relocatable undo images.
#[derive(serde::Serialize, serde::Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct CommandComparison {
    /// Where the command actually ran, including a managed checkout's initial binding.
    pub checkout: RunCheckout,
    /// The same complete worktree, permissions and HEAD at both ends of the command.
    pub digest: Sha256Hex,
}

/// An edit whose copy failed before its write, named in the dry run by path.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FailedEdit {
    /// The file the edit wrote.
    pub path: FilesystemPath,
    /// The provider's tool call, when it was supplied.
    pub tool_call_id: Option<ToolCallId>,
}

/// A stored checkpoint member that does not read as its type; it names the member only.
#[derive(Debug, thiserror::Error)]
#[error("the stored checkpoint's {0} does not read")]
struct StoredCheckpointMemberInvalid(&'static str);

/// The checkpoint row `checkpoint` writes at its turn's start or its steer's landing. A prompt
/// already kept writes nothing; an id already kept is refused by SQLite.
pub fn insert_checkpoint_statement(
    checkpoint: &Checkpoint,
    opening: Option<QueueItemId>,
) -> WriteStatement {
    let mut bindings = checkpoint_bindings(
        &checkpoint.checkpoint_id,
        checkpoint.session_id,
        checkpoint.run_id,
        checkpoint.turn_number,
        checkpoint.turn,
    );
    bindings.push(nullable_text_binding(
        "@turnOpeningId",
        opening.map(|item| item.to_string()).as_deref(),
    ));
    bindings.push(integer_binding(
        "@messageSequence",
        checkpoint.message_sequence,
    ));
    WriteStatement {
        sql: Cow::Borrowed(INSERT_CHECKPOINT_SQL.as_str()),
        bindings: StatementBindings::Named(bindings),
        expected_row_count: None,
    }
}

/// Binds the checkpoint to a turn's opening prompt if it has none yet, otherwise to the next
/// appended event. A cloud application supplies no prompt and appends its own anchor first.
pub fn insert_anchor_checkpoint_statement(
    checkpoint_id: &SnapshotId,
    session_id: SessionId,
    run_id: RunId,
    turn_number: SafeInt<1>,
    turn: EpochPosition,
    opening: Option<QueueItemId>,
    opening_sequence: Option<SafeInt<0>>,
) -> WriteStatement {
    let mut bindings = checkpoint_bindings(checkpoint_id, session_id, run_id, turn_number, turn);
    bindings.push(nullable_text_binding(
        "@turnOpeningId",
        opening.map(|opening| opening.to_string()).as_deref(),
    ));
    bindings.push((
        Cow::Borrowed("@openingSequence"),
        opening_sequence.map_or(SqlValue::Null, |sequence| {
            SqlValue::Integer(i64::from(sequence))
        }),
    ));
    WriteStatement {
        sql: Cow::Borrowed(INSERT_TURN_START_CHECKPOINT_SQL.as_str()),
        bindings: StatementBindings::Named(bindings),
        expected_row_count: Some(1),
    }
}

// The bindings every checkpoint row's insert takes but its prompt's sequence.
fn checkpoint_bindings(
    checkpoint_id: &SnapshotId,
    session_id: SessionId,
    run_id: RunId,
    turn_number: SafeInt<1>,
    turn: EpochPosition,
) -> Vec<(Cow<'static, str>, SqlValue)> {
    vec![
        text_binding("@checkpointId", checkpoint_id.as_str()),
        text_binding("@sessionId", session_id.text().as_str()),
        text_binding("@runId", run_id.text().as_str()),
        integer_binding("@turnNumber", turn_number),
        integer_binding("@epoch", turn.epoch.0),
        integer_binding("@position", turn.position.0),
    ]
}

/// The row of `version`, recorded in `checkpoint_id` after every version it already holds.
/// Refused by SQLite when the checkpoint, the window or the shadow has no row, or when a version
/// names both a window and a tool call.
pub fn insert_version_statement(
    checkpoint_id: &SnapshotId,
    version: &CheckpointVersion,
) -> WriteStatement {
    insert_version_with_image(checkpoint_id, version, None, None)
}

/// A historical version carries its result at birth. New writes record it at completion.
pub(super) fn insert_version_with_image(
    checkpoint_id: &SnapshotId,
    version: &CheckpointVersion,
    image: Option<&str>,
    caller: Option<RunId>,
) -> WriteStatement {
    let (copy, not_kept_reason, shadow_id, line_count) = match &version.content {
        CheckpointVersionContent::Copy {
            hash,
            mode,
            line_count,
        } => (Some((hash.as_str(), *mode)), None, None, Some(*line_count)),
        CheckpointVersionContent::Created => (None, None, None, None),
        CheckpointVersionContent::NotKept { reason } => {
            (None, Some(<&'static str>::from(*reason)), None, None)
        }
        CheckpointVersionContent::Shadow {
            shadow_id,
            line_count,
        } => (None, None, Some(shadow_id.text()), *line_count),
    };
    let kind = CheckpointVersionKind::from(&version.content);
    let window_id = version.window_id.as_ref().map(CommandWindowId::text);
    let permissions = copy.map(|(_, mode)| i64::from(mode));
    WriteStatement {
        sql: Cow::Borrowed(INSERT_VERSION_SQL),
        bindings: StatementBindings::Named(vec![
            text_binding("@checkpointId", checkpoint_id.as_str()),
            text_binding("@path", version.path.as_str()),
            text_binding("@leg", version.leg.into()),
            nullable_text_binding("@image", image),
            nullable_text_binding(
                "@executingRun",
                caller
                    .as_ref()
                    .map(RunId::text)
                    .as_ref()
                    .map(UuidText::as_str),
            ),
            text_binding("@kind", kind.into()),
            nullable_text_binding("@copyHash", copy.map(|(hash, _)| hash)),
            (
                Cow::Borrowed("@lineCount"),
                SqlValue::from(
                    line_count.map(|lines| i64::try_from(lines).expect("a file fits on disk")),
                ),
            ),
            (Cow::Borrowed("@permissions"), SqlValue::from(permissions)),
            nullable_text_binding("@notKeptReason", not_kept_reason),
            text_binding("@parentRealPath", version.parent_real_path.as_str()),
            nullable_text_binding("@windowId", window_id.as_ref().map(UuidText::as_str)),
            nullable_text_binding("@shadowId", shadow_id.as_ref().map(UuidText::as_str)),
            nullable_text_binding(
                "@toolCallId",
                version.tool_call_id.as_ref().map(ToolCallId::as_str),
            ),
        ]),
        expected_row_count: Some(1),
    }
}

/// The open of a command window, before its command runs, its ignored folders kept as a JSON array
/// beside the before-capture's tree. Refused by SQLite when the window is already kept, its
/// checkpoint has no row, or the before-capture's tree, commit, common git folder and mount are not
/// all present or all absent.
pub fn open_command_window_statement(opening: &CommandWindowOpening) -> WriteStatement {
    let ignored_folders = opening.tree_before.is_some().then(|| {
        serde_json::to_string(&opening.ignored_folders).expect("a list of paths writes as JSON")
    });
    let repo_mount_id = opening
        .repo_mount_id
        .map(|repo_mount_id| repo_mount_id.text());
    let apart_run = opening.apart_run.as_ref().map(RunId::text);
    let executing_run_id = opening.executing_run_id.as_ref().map(RunId::text);
    WriteStatement {
        sql: Cow::Borrowed(OPEN_WINDOW_SQL.as_str()),
        bindings: StatementBindings::Named(vec![
            text_binding("@windowId", opening.window_id.text().as_str()),
            text_binding("@checkpointId", opening.checkpoint_id.as_str()),
            nullable_text_binding("@apartRunId", apart_run.as_ref().map(UuidText::as_str)),
            nullable_text_binding(
                "@executingRunId",
                executing_run_id.as_ref().map(UuidText::as_str),
            ),
            nullable_text_binding(
                "@treeBefore",
                opening.tree_before.as_ref().map(GitObjectId::as_str),
            ),
            nullable_text_binding(
                "@headBefore",
                opening.head_before.as_ref().map(GitObjectId::as_str),
            ),
            nullable_text_binding(
                "@commitBefore",
                opening.commit_before.as_ref().map(GitObjectId::as_str),
            ),
            nullable_text_binding(
                "@gitCommonDir",
                opening.git_common_dir.as_ref().map(FilesystemPath::as_str),
            ),
            nullable_text_binding("@ignoredFolders", ignored_folders.as_deref()),
            nullable_text_binding("@repoMountId", repo_mount_id.as_ref().map(UuidText::as_str)),
            text_binding("@command", &opening.command),
            nullable_text_binding(
                "@toolCallId",
                opening.tool_call_id.as_ref().map(ToolCallId::as_str),
            ),
        ]),
        expected_row_count: Some(1),
    }
}

/// The close of an open command window, with its after-capture and whether it was covered;
/// refused when the window is unknown or already closed.
pub fn close_command_window_statement(closing: &CommandWindowClosing) -> WriteStatement {
    // An unrepresentable checkout disables automatic recovery without losing its undo images.
    let comparison = closing
        .comparison
        .as_ref()
        .and_then(|proof| serde_json::to_string(proof).ok());
    WriteStatement {
        sql: Cow::Borrowed(CLOSE_WINDOW_SQL.as_str()),
        bindings: StatementBindings::Named(vec![
            text_binding("@windowId", closing.window_id.text().as_str()),
            nullable_text_binding("@comparison", comparison.as_deref()),
            nullable_text_binding(
                "@treeAfter",
                closing.tree_after.as_ref().map(GitObjectId::as_str),
            ),
            nullable_text_binding(
                "@headAfter",
                closing.head_after.as_ref().map(GitObjectId::as_str),
            ),
            nullable_text_binding(
                "@commitAfter",
                closing.commit_after.as_ref().map(GitObjectId::as_str),
            ),
            (
                Cow::Borrowed("@covered"),
                SqlValue::Integer(i64::from(closing.is_covered)),
            ),
        ]),
        expected_row_count: Some(1),
    }
}

// What `reached_checkpoints!` binds for an undo of a session to a point that also cuts the later
// lead runs it lists.
struct ReachedBindings {
    session_id: String,
    run_id: String,
    epoch: i64,
    position: i64,
    // The later lead runs' ids, as one JSON array.
    later_run_ids: String,
    only_turn: Option<i64>,
    helper_calls: Option<String>,
}

impl ReachedBindings {
    fn new(session_id: SessionId, point: &Checkpoint, later_run_ids: &[RunId]) -> Self {
        let later_run_ids: Vec<String> = later_run_ids
            .iter()
            .map(|run_id| run_id.text().as_str().to_owned())
            .collect();
        Self {
            session_id: session_id.text().as_str().to_owned(),
            run_id: point.run_id.text().as_str().to_owned(),
            epoch: i64::from(point.turn.epoch.0),
            position: i64::from(point.turn.position.0),
            only_turn: None,
            helper_calls: point.helper_calls_json(),
            later_run_ids: serde_json::to_string(&later_run_ids)
                .expect("a list of run ids writes as JSON"),
        }
    }

    fn params(&self) -> [(&'static str, &dyn ToSql); 7] {
        [
            ("@sessionId", &self.session_id),
            ("@runId", &self.run_id),
            ("@epoch", &self.epoch),
            ("@position", &self.position),
            ("@laterRunIds", &self.later_run_ids),
            ("@onlyTurn", &self.only_turn),
            ("@helperCalls", &self.helper_calls),
        ]
    }
}

/// Per path, the version an undo of `session_id` to `point` puts back: the earliest of the
/// checkpoints its rollback cuts, the point's run from its run position on and each of the later
/// lead runs `later_run_ids` whole, a version that kept no copy returned as such so the undo names
/// its skip. Ordered by path. Fails as SQLite does, or when a stored column does not read.
pub fn versions_after(
    connection: &Connection,
    session_id: SessionId,
    point: &Checkpoint,
    later_run_ids: &[RunId],
) -> rusqlite::Result<Vec<StoredCheckpointVersion>> {
    ReachedBindings::new(session_id, point, later_run_ids).versions(connection)
}

impl ReachedBindings {
    fn versions(&self, connection: &Connection) -> rusqlite::Result<Vec<StoredCheckpointVersion>> {
        connection
            .prepare_cached(VERSIONS_AFTER_SQL)?
            .query_map(self.params().as_slice(), stored_version_of)?
            .collect()
    }
}

/// The edits of `session_id` in the checkpoints an undo to `point` that also cuts the later lead
/// runs `later_run_ids` cuts whose copy failed, in the order they ran. Fails
/// as SQLite does, or when a stored column does not read.
pub fn failed_edits(
    connection: &Connection,
    session_id: SessionId,
    point: &Checkpoint,
    later_run_ids: &[RunId],
) -> rusqlite::Result<Vec<FailedEdit>> {
    let bindings = ReachedBindings::new(session_id, point, later_run_ids);
    connection
        .prepare_cached(FAILED_EDITS_SQL.as_str())?
        .query_map(bindings.params().as_slice(), |row| {
            Ok(FailedEdit {
                path: text_column(row, 0, FilesystemPath::new)?,
                tool_call_id: optional_text_column(row, 1, ToolCallId::new)?,
            })
        })?
        .collect()
}

/// `session_id`'s checkpoint of the turn running now, which an edit or a command is kept under: its
/// newest run's at the latest run position, `None` when it holds none. Fails as SQLite does, or
/// when a stored column does not read.
pub fn newest_checkpoint(
    connection: &Connection,
    session_id: SessionId,
) -> rusqlite::Result<Option<StoredCheckpoint>> {
    connection
        .prepare_cached(NEWEST_CHECKPOINT_SQL)?
        .query_row(
            named_params! { "@sessionId": session_id.text().as_str() },
            stored_checkpoint_of,
        )
        .optional()
}

/// The hash of every copy a version of `session_id` names, as each copy's file is named. Fails as
/// SQLite does.
pub fn copy_hashes(
    connection: &Connection,
    session_id: SessionId,
) -> rusqlite::Result<HashSet<String>> {
    connection
        .prepare_cached(COPY_HASHES_SQL)?
        .query_map(
            named_params! { "@sessionId": session_id.text().as_str() },
            |row| row.get(0),
        )?
        .collect()
}

/// Every command window still open, with its checkpoint's session: the windows a stop left open,
/// which the next start settles. Fails as SQLite does, or when a stored column does not read.
pub fn open_windows(
    connection: &Connection,
) -> rusqlite::Result<Vec<(CommandWindowId, SessionId)>> {
    connection
        .prepare_cached(OPEN_WINDOWS_SQL)?
        .query_map([], |row| {
            Ok((
                text_column(row, 0, |text| CommandWindowId::parse(&text))?,
                text_column(row, 1, |text| SessionId::new(&text))?,
            ))
        })?
        .collect()
}

fn integer_binding<const MIN: u64>(
    name: &'static str,
    value: SafeInt<MIN>,
) -> (Cow<'static, str>, SqlValue) {
    (Cow::Borrowed(name), SqlValue::Integer(i64::from(value)))
}

fn snapshot_id(text: String) -> Result<SnapshotId, StoredCheckpointMemberInvalid> {
    SnapshotId::new(text).ok_or(StoredCheckpointMemberInvalid("checkpoint id"))
}

// Reads the columns `select_checkpoints!` takes, in its order.
fn stored_checkpoint_of(row: &Row<'_>) -> rusqlite::Result<StoredCheckpoint> {
    let checkpoint_id = text_column(row, 0, snapshot_id)?;
    let run_id = text_column(row, 3, |text| RunId::new(&text))?;
    Ok(StoredCheckpoint {
        checkpoint: Checkpoint {
            boundary: if checkpoint_id.as_str() == run_id.text().as_str() {
                CheckpointBoundary::BringBack
            } else {
                CheckpointBoundary::BeforeMessage
            },
            checkpoint_id,
            session_id: text_column(row, 1, |text| SessionId::new(&text))?,
            message_sequence: safe_int_column(row, 2)?,
            run_id,
            turn_number: safe_int_column(row, 4)?,
            turn: EpochPosition {
                epoch: SourceEpoch(safe_int_column(row, 5)?),
                position: SourcePosition(safe_int_column(row, 6)?),
            },
        },
        created_at: text_column(row, 7, WireInstant::try_from)?,
        turn_opening_id: optional_text_column(row, 8, |text| QueueItemId::new(&text))?,
    })
}

/// Reads the columns `VERSIONS_AFTER_SQL` selects, in its order.
pub(super) fn stored_version_of(row: &Row<'_>) -> rusqlite::Result<StoredCheckpointVersion> {
    let content = match text_column(row, 4, closed_word::<CheckpointVersionKind>)? {
        CheckpointVersionKind::Copy => CheckpointVersionContent::Copy {
            hash: text_column(row, 5, |text| {
                Sha256Hex::new(text).ok_or(StoredCheckpointMemberInvalid("copy hash"))
            })?,
            line_count: unsigned_integer_column(row, 12)?,
            mode: row.get(10)?,
        },
        CheckpointVersionKind::Created => CheckpointVersionContent::Created,
        CheckpointVersionKind::NotKept => CheckpointVersionContent::NotKept {
            reason: text_column(row, 6, closed_word)?,
        },
        CheckpointVersionKind::Shadow => CheckpointVersionContent::Shadow {
            line_count: row
                .get::<_, Option<i64>>(12)?
                .map(|_| unsigned_integer_column(row, 12))
                .transpose()?,
            shadow_id: text_column(row, 9, |text| ShadowId::parse(&text))?,
        },
    };
    Ok(StoredCheckpointVersion {
        checkpoint_id: text_column(row, 0, snapshot_id)?,
        sequence: safe_int_column(row, 1)?,
        history: None,
        version: CheckpointVersion {
            path: text_column(row, 2, FilesystemPath::new)?,
            leg: text_column(row, 3, closed_word)?,
            content,
            parent_real_path: text_column(row, 7, FilesystemPath::new)?,
            window_id: optional_text_column(row, 8, |text| CommandWindowId::parse(&text))?,
            tool_call_id: optional_text_column(row, 11, ToolCallId::new)?,
        },
    })
}
#[cfg(test)]
pub(crate) mod tests;
