//! What the dry run names as not covered: the commands no before-capture covered and the turn ends
//! no capture took. A command is recorded on its window's row; a turn end on a row of its own,
//! under the checkpoint its turn's work is kept under. The dry run reads both in one read, in the
//! order they ran.

use std::borrow::Cow;
use std::sync::LazyLock;

use rusqlite::types::Value as SqlValue;
use rusqlite::{Connection, OptionalExtension as _, named_params};
use sidekicks_contracts::event::registry::SessionEventType;
use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::provider::tool_call::ToolCallId;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_store::database::statement::{
    StatementBindings, WriteStatement, nullable_text_binding, text_binding,
};
use sidekicks_store::database::stored_column::{
    closed_word, optional_text_column, safe_int_column, text_column,
};
use sidekicks_store::events::session::read::readable_event_sql;
use sidekicks_workspace::git::turn_snapshot::diagnostics::CaptureStep;

use super::{Checkpoint, CommandWindowId, ReachedBindings};
use crate::checkpoints::schema::UncapturedTurnCause;
use crate::run::turn_capture::LastRunSettled;

pub(crate) mod transferred;

static OPENING_WORDS: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT json_extract(event.payload, '$.firstWords')
         FROM session_checkpoints AS point
         JOIN session_events AS event
           ON event.session_id = point.session_id AND event.sequence = point.message_sequence
         WHERE point.run_id = @run AND point.turn_number <= @turn AND event.type = '{}'
           AND {} AND point.position = (SELECT min(position) FROM session_checkpoints
                WHERE run_id = point.run_id AND turn_number = point.turn_number)
         ORDER BY point.turn_number DESC LIMIT 1",
        SessionEventType::UserMessageSent.as_str(),
        readable_event_sql("event")
    )
});

/// Read the nearest opening in the same readable prefix as the preview.
pub(super) fn opening_words(
    reader: &Connection,
    run_id: RunId,
    turn_number: SafeInt<1>,
    bound: i64,
) -> rusqlite::Result<String> {
    Ok(reader
        .prepare_cached(&OPENING_WORDS)?
        .query_row(
            named_params! {
                "@run": run_id.text().as_str(),
                "@turn": i64::from(turn_number),
                "@read_bound": bound,
            },
            |row| row.get::<_, String>(0),
        )
        .optional()?
        .unwrap_or_else(|| format!("Turn {}", i64::from(turn_number))))
}

// The turn end's row, under its checkpoint chosen in the write: the turn's latest, its start's or a
// later steer's, where its edits and commands are kept, since no steer lands after the end. Only a
// lead run opens a turn, and every turn start keeps a checkpoint, so a turn end finds one; one
// whose start the log lacks goes under the run's latest checkpoint before it, which every undo
// that reaches the turn's work reaches. A run with no execution context, as a chat's own folder
// runs, matches none; a write that matches none is refused but for a stopped capture's, an unread
// checkout's and an unchecked capture's, which read nothing of the run. Read on the turns index,
// from the turn's last position, then the run's checkpoints from the turn end back.
const INSERT_UNCAPTURED_TURN_SQL: &str = "INSERT INTO checkpoint_uncaptured_turns
  (run_id, turn_number, checkpoint_id, cause, failed_step, ended_at)
  SELECT @runId, @turnNumber, checkpoint_id, @cause, @failedStep, @endedAt
    FROM (SELECT COALESCE(
            (SELECT checkpoint_id FROM session_checkpoints
              WHERE run_id = @runId AND turn_number = @turnNumber
              ORDER BY position DESC
              LIMIT 1),
            (SELECT checkpoint_id FROM session_checkpoints
              WHERE run_id = @runId AND message_sequence < @endSequence
              ORDER BY message_sequence DESC
              LIMIT 1)) AS checkpoint_id)
   WHERE checkpoint_id IS NOT NULL
     AND EXISTS (SELECT 1 FROM run_execution_contexts WHERE run_id = @runId)";

// The row of a turn end a start could not check, recorded with the cause a later start found.
const CONFIRM_UNCHECKED_TURN_SQL: &str = "UPDATE checkpoint_uncaptured_turns SET cause = @cause
 WHERE run_id = @runId AND turn_number = @turnNumber AND cause = @unchecked";

// The row of a turn end a start could not check, gone once a later start found it captured.
const DELETE_UNCHECKED_TURN_SQL: &str = "DELETE FROM checkpoint_uncaptured_turns
 WHERE run_id = @runId AND turn_number = @turnNumber AND cause = @unchecked";

// The ids of the checkpoints `reached_checkpoints!` names, as a subquery.
macro_rules! reached_checkpoint_ids {
    () => {
        concat!(
            "(SELECT checkpoints.checkpoint_id FROM session_checkpoints AS checkpoints
                  WHERE ",
            reached_checkpoints!(),
            ")"
        )
    };
}

// The uncovered commands and the uncaptured turn ends of the checkpoints `reached_checkpoints!`
// names, in the order the checkpoints ran, then by when each began, a command before a turn end
// at the same instant, then in the order written. Each arm reads its table on its checkpoint index.
const UNCOVERED_WORK_SQL: &str = concat!(
    "SELECT work.window_id, work.command, work.tool_call_id, work.run_id, work.turn_number,
       work.cause, work.failed_step, work.at, work.left_in, work.unfinished
  FROM session_checkpoints AS checkpoints
  JOIN (SELECT checkpoint_id, window_id, command, tool_call_id, NULL AS run_id,
               NULL AS turn_number, NULL AS cause, NULL AS failed_step, started_at AS at,
               rowid AS written, NULL AS left_in, ended_at IS NULL AS unfinished
          FROM checkpoint_commands AS commands
         WHERE covered IS NOT 1 AND ",
    selected_commands!(),
    " AND checkpoint_id IN ",
    reached_checkpoint_ids!(),
    "
        UNION ALL
        SELECT checkpoint_id, NULL, NULL, NULL, run_id, turn_number, cause, failed_step,
               ended_at, rowid, left_in, 0
          FROM checkpoint_uncaptured_turns
         WHERE @helperCalls IS NULL AND checkpoint_id IN ",
    reached_checkpoint_ids!(),
    ") AS work
    ON work.checkpoint_id = checkpoints.checkpoint_id
 ORDER BY ",
    reached_order!(),
    ", work.at, work.window_id IS NULL, work.written"
);

/// One thing the dry run names as not covered: a command no before-capture covered, or a turn end
/// no capture took.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UncoveredWork {
    /// A command no before-capture covered.
    Command(UncoveredCommand),
    /// A turn end no capture took.
    TurnEnd(UncapturedTurnEnd),
}

/// A command no before-capture covered.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UncoveredCommand {
    /// Its window.
    pub window_id: CommandWindowId,
    /// A live owner may still be completing this capture. Without one the
    /// close failed before it could even record the uncovered result.
    pub unfinished: bool,
    /// The command's text.
    pub command: String,
    /// The provider's tool call that ran it, `None` when no tool call did.
    pub tool_call_id: Option<ToolCallId>,
    /// When it started.
    pub started_at: WireInstant,
}

/// A turn end whose capture is unavailable to this undo.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UncapturedTurnEnd {
    /// The run whose turn ended.
    pub run_id: RunId,
    /// The turn's number on the run.
    pub turn_number: SafeInt<1>,
    /// Why it was not captured.
    pub cause: UncapturedTurnCause,
    /// The capture step that failed, exactly on a failed step.
    pub failed_step: Option<CaptureStep>,
    /// The project root where a move left the capture.
    pub left_in: Option<FilesystemPath>,
}

/// The row of `run_id`'s turn `turn_number`, ended at `ended_at` at `end_sequence` in its session's
/// log and not captured for `cause`, `failed_step` the step that failed exactly when `cause` is a
/// failed step. A stopped capture, an unread checkout and an unchecked capture read nothing of the
/// run, so for them a run with no execution context writes no row; for a failed step, read with
/// the run's checkout, no row is refused. Refused too when the turn end is already recorded, or
/// when the step does not match the cause.
pub fn insert_uncaptured_turn_statement(
    run_id: RunId,
    turn_number: SafeInt<1>,
    cause: UncapturedTurnCause,
    failed_step: Option<CaptureStep>,
    ended_at: &WireInstant,
    end_sequence: u64,
) -> WriteStatement {
    WriteStatement {
        sql: Cow::Borrowed(INSERT_UNCAPTURED_TURN_SQL),
        bindings: StatementBindings::Named(vec![
            text_binding("@runId", run_id.text().as_str()),
            (
                Cow::Borrowed("@turnNumber"),
                SqlValue::Integer(i64::from(turn_number)),
            ),
            (
                Cow::Borrowed("@endSequence"),
                SqlValue::Integer(
                    i64::try_from(end_sequence).expect("a log sequence is a safe integer"),
                ),
            ),
            text_binding("@cause", cause.into()),
            nullable_text_binding("@failedStep", failed_step.map(<&'static str>::from)),
            text_binding("@endedAt", ended_at.as_str()),
        ]),
        expected_row_count: match cause {
            UncapturedTurnCause::ServiceStopped
            | UncapturedTurnCause::CheckoutUnread
            | UncapturedTurnCause::CaptureUnchecked => None,
            UncapturedTurnCause::StepFailed | UncapturedTurnCause::LeftBehind => Some(1),
        },
    }
}

/// Settles the row of `run_id`'s turn `turn_number` a start could not check, as a later start
/// found it: recorded for `found`, a stopped service or an unread checkout, or deleted where
/// `found` is `None`, its snapshot ref being there. Writes nothing where no such row stands.
pub fn settle_unchecked_turn_statement(
    run_id: RunId,
    turn_number: SafeInt<1>,
    found: Option<UncapturedTurnCause>,
) -> WriteStatement {
    let mut bindings = vec![
        text_binding("@runId", run_id.text().as_str()),
        (
            Cow::Borrowed("@turnNumber"),
            SqlValue::Integer(i64::from(turn_number)),
        ),
        text_binding("@unchecked", UncapturedTurnCause::CaptureUnchecked.into()),
    ];
    let sql = match found {
        Some(cause) => {
            bindings.push(text_binding("@cause", cause.into()));
            CONFIRM_UNCHECKED_TURN_SQL
        }
        None => DELETE_UNCHECKED_TURN_SQL,
    };
    WriteStatement {
        sql: Cow::Borrowed(sql),
        bindings: StatementBindings::Named(bindings),
        expected_row_count: None,
    }
}

/// Every command without confirmed coverage and every turn end no capture took, of
/// `session_id` in the checkpoints an undo to `point` that also cuts the later lead runs
/// `later_run_ids` cuts, in the order they ran, read once the start's pass over the turn ends the
/// last run left was waited for, as `_last_run` proves. Fails as SQLite does, or when a stored
/// column does not read.
pub fn uncovered_work(
    connection: &Connection,
    _last_run: LastRunSettled,
    session_id: SessionId,
    point: &Checkpoint,
    later_run_ids: &[RunId],
) -> rusqlite::Result<Vec<UncoveredWork>> {
    let bindings = ReachedBindings::new(session_id, point, later_run_ids);
    connection
        .prepare_cached(UNCOVERED_WORK_SQL)?
        .query_map(bindings.params().as_slice(), |row| {
            let window_id = optional_text_column(row, 0, |text| CommandWindowId::parse(&text))?;
            Ok(match window_id {
                Some(window_id) => UncoveredWork::Command(UncoveredCommand {
                    window_id,
                    unfinished: row.get(9)?,
                    command: row.get(1)?,
                    tool_call_id: optional_text_column(row, 2, ToolCallId::new)?,
                    started_at: text_column(row, 7, WireInstant::try_from)?,
                }),
                None => UncoveredWork::TurnEnd(UncapturedTurnEnd {
                    run_id: text_column(row, 3, |text| RunId::new(&text))?,
                    turn_number: safe_int_column(row, 4)?,
                    cause: text_column(row, 5, closed_word)?,
                    failed_step: optional_text_column(row, 6, closed_word)?,
                    left_in: optional_text_column(row, 8, FilesystemPath::new)?,
                }),
            })
        })?
        .collect()
}
