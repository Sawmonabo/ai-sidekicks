//! A committed conversation cut keeps the checkpoint, draft and cursor evidence.
//! Its restore receipt owns the frozen selection, file progress and aggregate.

use std::borrow::Cow;
use std::sync::LazyLock;

use rusqlite::types::Type;
use rusqlite::{Connection, OptionalExtension as _, named_params};
use serde::{Deserialize, Serialize};
use sidekicks_contracts::event::registry::SessionEventType;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::restore::{
    SessionRestoreCompletedPayload, SessionRestoreFailure, SessionRestoreFileOutcome,
    SessionRestoreResend, SnapshotId,
};
use sidekicks_contracts::wire::id::ClientUuid;
use sidekicks_provider::cloud::projection::restored_bring_back;
use sidekicks_store::database::statement::{
    DATABASE_NOW_SQL, StatementBindings, WriteStatement, json_list_binding, nullable_text_binding,
    text_binding,
};

use super::schema::CheckpointVersionLeg;
use super::store::Checkpoint;

static RECORD_CUT_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "INSERT INTO session_restore_cuts
    (session_id, client_idempotency_key, checkpoint, draft, resend, cut_sequence, created_at)
  VALUES (@sessionId, @key, @checkpoint, @draft, @resend,
    (SELECT COALESCE(MAX(sequence), 0) FROM session_events WHERE session_id = @sessionId),
    {DATABASE_NOW_SQL})"
    )
});

// A turn of a lead run that started after the cut's write; a child run's turn leaves the files.
static RECORDED_CUT_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT checkpoint, resend, draft, cursor_result,
    EXISTS (SELECT 1 FROM session_events AS started JOIN runs ON runs.run_id = started.run_id
      WHERE started.session_id = cut.session_id AND started.sequence > cut.cut_sequence
        AND started.type = '{turn_started}' AND runs.parent_run_id IS NULL)
  FROM session_restore_cuts AS cut
  WHERE session_id = @sessionId AND client_idempotency_key = @key",
        turn_started = SessionEventType::AgentTurnStarted.as_str(),
    )
});

/// What the put-back of an undo's files did.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub enum FilesPutBack {
    /// Every file went back, or was skipped with its reason.
    Restored(SessionRestoreFileOutcome),
    /// Some files went back and the rest failed, with the daemon's reason for those.
    Partial {
        /// What went back.
        outcome: SessionRestoreFileOutcome,
        /// Why the rest did not.
        failure: SessionRestoreFailure,
    },
    /// No file went back.
    Failed(SessionRestoreFailure),
}

/// What an undo's key recorded of its conversation cut.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecordedCut {
    /// The checkpoint the undo's files go back to, as the cut read it.
    pub checkpoint: Checkpoint,
    /// The original messages returned to the draft, even after a crash between cut and put-back.
    pub draft: Vec<SessionRestoreResend>,
    /// The message the undo resends once its cut applied, `None` for an undo with no resend.
    pub resend: Option<SessionRestoreResend>,
    /// Absent until the provider cursor is confirmed or refused after recording the cut.
    pub cursor_result: Option<Result<(), SessionRestoreFailure>>,
    /// Whether a lead turn started after the cut was recorded, so the files a retry would finish
    /// may hold that turn's work.
    pub is_lead_turn_started_since: bool,
}

/// The statement that records the conversation cut of `session_id`'s undo `undo_key`, whose files
/// go back to `checkpoint` and which resends `resend`; a second one under the same key is
/// refused, so a write holding it fails whole.
pub fn record_cut_statement(
    session_id: SessionId,
    undo_key: &ClientUuid,
    checkpoint: &Checkpoint,
    draft: &[SessionRestoreResend],
    resend: Option<&SessionRestoreResend>,
) -> WriteStatement {
    let resend = resend.map(|resend| serde_json::to_string(resend).expect("a resend is JSON"));
    WriteStatement {
        sql: Cow::Borrowed(RECORD_CUT_SQL.as_str()),
        bindings: StatementBindings::Named(vec![
            text_binding("@sessionId", session_id.text().as_str()),
            text_binding("@key", undo_key.as_str()),
            text_binding(
                "@checkpoint",
                &serde_json::to_string(checkpoint).expect("a point is JSON"),
            ),
            text_binding(
                "@draft",
                &serde_json::to_string(draft).expect("a draft is JSON"),
            ),
            nullable_text_binding("@resend", resend.as_deref()),
        ]),
        expected_row_count: Some(1),
    }
}

/// Only the operation that fenced this cut may authorize its edited send.
pub fn record_cursor_statement(
    session_id: SessionId,
    key: &ClientUuid,
    result: &Result<(), SessionRestoreFailure>,
) -> WriteStatement {
    WriteStatement {
        sql: Cow::Borrowed(
            "UPDATE session_restore_cuts SET cursor_result = @result
             WHERE session_id = @session AND client_idempotency_key = @key
               AND resend IS NOT NULL AND cursor_result IS NULL",
        ),
        bindings: StatementBindings::Named(vec![
            text_binding("@session", session_id.text().as_str()),
            text_binding("@key", key.as_str()),
            text_binding(
                "@result",
                &serde_json::to_string(result).expect("a cursor result is JSON"),
            ),
        ]),
        expected_row_count: Some(1),
    }
}

/// What `session_id`'s undo `undo_key` recorded of its conversation cut, `None` where it recorded
/// none. Fails as SQLite does, and as a conversion failure where the stored cut
/// does not read or the checkpoint the cut named is gone.
pub fn read_recorded_cut(
    connection: &Connection,
    session_id: SessionId,
    undo_key: &ClientUuid,
) -> rusqlite::Result<Option<RecordedCut>> {
    let Some((checkpoint, resend, draft, cursor, is_lead_turn_started_since)) = connection
        .prepare_cached(RECORDED_CUT_SQL.as_str())?
        .query_row(
            named_params! {
                "@sessionId": session_id.text().as_str(),
                "@key": undo_key.as_str(),
            },
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, Option<String>>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, Option<String>>(3)?,
                    row.get::<_, bool>(4)?,
                ))
            },
        )
        .optional()?
    else {
        return Ok(None);
    };
    let conversion = |column: usize, error: Box<dyn std::error::Error + Send + Sync>| {
        rusqlite::Error::FromSqlConversionFailure(column, Type::Text, error)
    };
    let checkpoint =
        serde_json::from_str(&checkpoint).map_err(|error| conversion(0, error.into()))?;
    let resend = resend
        .map(|resend| serde_json::from_str(&resend))
        .transpose()
        .map_err(|error| conversion(1, error.into()))?;
    Ok(Some(RecordedCut {
        checkpoint,
        draft: serde_json::from_str(&draft).map_err(|error| conversion(2, error.into()))?,
        resend,
        cursor_result: cursor
            .map(|cursor| serde_json::from_str(&cursor))
            .transpose()
            .map_err(|error| conversion(3, error.into()))?,
        is_lead_turn_started_since,
    }))
}

/// Consume the cloud versions with the receipt. Both the versions here and the task's
/// saved count in the projection must match or the entire append rolls back. The checkpoint
/// still identifies the event and the orphan sweep can reclaim any unused copies.
pub fn retire_bring_back_statement(
    receipt: &SessionRestoreCompletedPayload,
) -> Option<WriteStatement> {
    let (snapshot, count) = restored_bring_back(receipt)?;
    Some(WriteStatement {
        sql: Cow::Borrowed(
            "DELETE FROM checkpoint_versions WHERE checkpoint_id = @id AND leg = @leg
               AND EXISTS (SELECT 1 FROM session_checkpoints WHERE checkpoint_id = @id
                            AND session_id = @sessionId AND run_id = checkpoint_id)",
        ),
        bindings: StatementBindings::Named(vec![
            text_binding("@id", snapshot.as_str()),
            text_binding("@leg", CheckpointVersionLeg::BringBack.into()),
            text_binding("@sessionId", receipt.session_id.text().as_str()),
        ]),
        expected_row_count: Some(count),
    })
}

// The cut's own reach, bounded by the log at the rollback so a turn opened by the release cannot
// lose its captures. Frozen plans pin their own copies and shadows independently.
// Keeping a retired version here would authorize its stale after-image for an earlier Undo.
const RETIRED_CHECKPOINTS: &str = "SELECT checkpoints.checkpoint_id
    FROM session_restore_cuts AS cut
    JOIN session_checkpoints AS point ON point.session_id = cut.session_id
      AND point.checkpoint_id = json_extract(cut.checkpoint, '$.checkpoint_id')
      AND json_extract(cut.checkpoint, '$.boundary') = 'BeforeMessage'
    JOIN session_checkpoints AS checkpoints ON checkpoints.session_id = cut.session_id
    WHERE cut.session_id = @sessionId AND cut.client_idempotency_key = @key
      AND (checkpoints.run_id, checkpoints.epoch, checkpoints.position)
        >= (point.run_id, point.epoch, point.position)
      AND checkpoints.run_id <> checkpoints.checkpoint_id
      AND checkpoints.message_sequence <= cut.cut_sequence";

fn retirement_sql(selection: &str) -> [String; 4] {
    let closed = format!(
        "{selection}
      AND NOT EXISTS (SELECT 1 FROM checkpoint_commands AS running
        WHERE running.checkpoint_id = checkpoints.checkpoint_id AND running.ended_at IS NULL)"
    );
    [
        format!(
            "UPDATE session_checkpoints SET transferred_work=NULL, fork_snapshot_root=NULL
               WHERE checkpoint_id IN ({closed})"
        ),
        format!("DELETE FROM checkpoint_versions WHERE checkpoint_id IN ({closed})"),
        format!("DELETE FROM checkpoint_commands WHERE checkpoint_id IN ({closed})"),
        format!("DELETE FROM checkpoint_uncaptured_turns WHERE checkpoint_id IN ({closed})"),
    ]
}

fn retire(
    sql: &'static [String; 4],
    bindings: &StatementBindings,
    expected_points: Option<usize>,
) -> Vec<WriteStatement> {
    sql.iter()
        .enumerate()
        .map(|(index, statement)| WriteStatement {
            sql: Cow::Borrowed(statement.as_str()),
            bindings: bindings.clone(),
            expected_row_count: if index == 0 { expected_points } else { None },
        })
        .collect()
}

/// Drops the cut's before-images and transferred warnings with its saved result. Prompt rows
/// still identify superseded targets, and the orphan sweep owns unused copies and shadows.
pub fn retire_cut_statements(session_id: SessionId, key: &ClientUuid) -> Vec<WriteStatement> {
    static RETIRE: LazyLock<[String; 4]> = LazyLock::new(|| retirement_sql(RETIRED_CHECKPOINTS));
    let bindings = StatementBindings::Named(vec![
        text_binding("@sessionId", session_id.text().as_str()),
        text_binding("@key", key.as_str()),
    ]);
    let mut statements = retire(&RETIRE, &bindings, None);
    statements.push(WriteStatement {
        sql: Cow::Borrowed(
            "DELETE FROM session_restore_cuts
            WHERE session_id = @sessionId AND client_idempotency_key = @key",
        ),
        bindings,
        expected_row_count: None,
    });
    statements
}

/// The returning owner's accepted rollbacks cut these local points while the retained
/// prefix was frozen. Require every selected point to still belong here and be closed.
pub(crate) fn retire_returned_points(
    session: SessionId,
    points: &[SnapshotId],
) -> Vec<WriteStatement> {
    static RETIRE: LazyLock<[String; 4]> = LazyLock::new(|| {
        retirement_sql(
            "SELECT checkpoints.checkpoint_id FROM session_checkpoints AS checkpoints
          WHERE checkpoints.session_id = @sessionId
            AND checkpoints.run_id <> checkpoints.checkpoint_id
            AND checkpoints.checkpoint_id IN (SELECT value FROM json_each(@points))",
        )
    });
    let bindings = StatementBindings::Named(vec![
        text_binding("@sessionId", session.text().as_str()),
        json_list_binding("@points", &points),
    ]);
    retire(&RETIRE, &bindings, Some(points.len()))
}
