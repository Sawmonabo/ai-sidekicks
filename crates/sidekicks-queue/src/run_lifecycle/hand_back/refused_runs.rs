//! The lead runs of one session that failed on a turn too long for the context window since its
//! last completed lead turn, and whether a rollback follows a run's failure, read on the log's
//! index of one session's events by type: a completed lead turn shows the conversation works
//! again, so no earlier refused turn is read past it.

use std::sync::LazyLock;

use rusqlite::{Connection, named_params};
use sidekicks_contracts::event::registry::SessionEventType;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_store::database::stored_column::text_column;
use sidekicks_store::events::session::read::{
    DamagedFromSequenceReader, readable_event_sql, session_read_bound,
};
use sidekicks_store::events::session::skipped_ranges::DAMAGED_EVENTS_SKIPPED_TYPE;

// Each session holding a failed run, and whether its newest failure follows its newest completed
// lead turn or the session skipped a damaged range, each probe a seek on the log's index of one
// session's events by type. Damage is not read here: a session whose damage hides a later
// completed turn reads its refused runs whole.
static FAILED_SESSIONS_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT newest.id, newest.failed > ifnull(newest.completed, -1) OR EXISTS (
    SELECT 1 FROM session_events AS skip
    WHERE skip.session_id = newest.id AND skip.type = '{skipped}')
  FROM (SELECT sessions.id,
      (SELECT max(failed.sequence) FROM session_events AS failed
        WHERE failed.session_id = sessions.id AND failed.type = '{failed}') AS failed,
      (SELECT turn.sequence FROM session_events AS turn
        JOIN runs AS turn_run ON turn_run.run_id = turn.run_id
        WHERE turn.session_id = sessions.id AND turn.type = '{completed}'
          AND turn_run.parent_run_id IS NULL
        ORDER BY turn.sequence DESC LIMIT 1) AS completed
    FROM sessions) AS newest
  WHERE newest.failed IS NOT NULL",
        skipped = DAMAGED_EVENTS_SKIPPED_TYPE.as_str(),
        failed = SessionEventType::AgentRunFailed.as_str(),
        completed = SessionEventType::AgentTurnCompleted.as_str(),
    )
});

// Each lead run of `@session_id` whose readable `agent.run.failed` after the session's last
// completed lead turn names a turn too long for the context window, oldest first: whether the
// provider's cut landed, and whether a rollback of the run follows the failure.
static REFUSED_RUNS_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT failed.run_id,
    json_extract(failed.payload, '$.failureCause.conversationFailure') IS NULL,
    EXISTS (SELECT 1 FROM session_events AS rolled
      WHERE rolled.session_id = @session_id AND rolled.type = '{rolled_back}'
        AND rolled.sequence > failed.sequence AND rolled.run_id = failed.run_id
        AND {readable_rolled})
  FROM session_events AS failed JOIN runs ON runs.run_id = failed.run_id
  WHERE failed.session_id = @session_id AND failed.type = '{failed}'
    AND failed.sequence > ifnull((SELECT turn.sequence FROM session_events AS turn
      JOIN runs AS turn_run ON turn_run.run_id = turn.run_id
      WHERE turn.session_id = @session_id AND turn.type = '{completed}'
        AND turn_run.parent_run_id IS NULL AND {readable_turn}
      ORDER BY turn.sequence DESC LIMIT 1), -1)
    AND runs.parent_run_id IS NULL AND {readable_failed}
    AND json_extract(failed.payload, '$.failureCause.cause') = 'contextWindowExceeded'
  ORDER BY failed.sequence",
        rolled_back = SessionEventType::AgentRunRolledBack.as_str(),
        failed = SessionEventType::AgentRunFailed.as_str(),
        completed = SessionEventType::AgentTurnCompleted.as_str(),
        readable_rolled = readable_event_sql("rolled"),
        readable_turn = readable_event_sql("turn"),
        readable_failed = readable_event_sql("failed"),
    )
});

// Whether a readable rollback of `@run_id` follows its newest readable `agent.run.failed`.
static ROLLED_BACK_AFTER_FAILURE_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT EXISTS (SELECT 1 FROM session_events AS rolled
    WHERE rolled.session_id = @session_id AND rolled.type = '{rolled_back}'
      AND rolled.run_id = @run_id AND {readable_rolled}
      AND rolled.sequence > (SELECT max(failed.sequence) FROM session_events AS failed
        WHERE failed.session_id = @session_id AND failed.type = '{failed}'
          AND failed.run_id = @run_id AND {readable_failed}))",
        rolled_back = SessionEventType::AgentRunRolledBack.as_str(),
        failed = SessionEventType::AgentRunFailed.as_str(),
        readable_rolled = readable_event_sql("rolled"),
        readable_failed = readable_event_sql("failed"),
    )
});

/// A lead run that failed on a turn too long for the context window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct RefusedRun {
    /// The run.
    pub(crate) run_id: RunId,
    /// Whether the provider's cut of the turn landed, its failure carrying no conversation failure.
    pub(crate) is_cut: bool,
    /// Whether a rollback of the run follows its failure.
    pub(crate) is_rolled_back: bool,
}

/// The sessions whose refused runs may hold a turn too long for the context window after their
/// last completed lead turn: each whose newest failed run follows that turn, and each whose log
/// is damaged, which [`read_refused_runs`] reads as far as its log reads. Fails as SQLite does, or
/// when a stored id does not read.
pub(crate) fn read_refused_session_ids(
    reader: &Connection,
    read_damaged: &DamagedFromSequenceReader,
) -> rusqlite::Result<Vec<SessionId>> {
    let mut session_ids = Vec::new();
    for row in reader
        .prepare_cached(&FAILED_SESSIONS_SQL)?
        .query_map([], |row| {
            Ok((
                text_column(row, 0, |text| SessionId::new(&text))?,
                row.get::<_, bool>(1)?,
            ))
        })?
    {
        let (session_id, is_failure_newest) = row?;
        if is_failure_newest || read_damaged(&session_id).is_some() {
            session_ids.push(session_id);
        }
    }
    Ok(session_ids)
}

/// The lead runs of `session_id` that failed on a turn too long for the context window after its
/// last completed lead turn, oldest first, read as far as `read_damaged` lets its log read. Fails
/// as SQLite does, or when a stored run id does not read.
pub(crate) fn read_refused_runs(
    reader: &Connection,
    read_damaged: &DamagedFromSequenceReader,
    session_id: SessionId,
) -> rusqlite::Result<Vec<RefusedRun>> {
    reader
        .prepare_cached(&REFUSED_RUNS_SQL)?
        .query_map(
            named_params! {
                "@session_id": session_id.text().as_str(),
                "@read_bound": session_read_bound(read_damaged, &session_id, None),
            },
            |row| {
                Ok(RefusedRun {
                    run_id: text_column(row, 0, |text| RunId::new(&text))?,
                    is_cut: row.get(1)?,
                    is_rolled_back: row.get(2)?,
                })
            },
        )?
        .collect()
}

/// Whether a rollback of `run_id` in `session_id` follows its newest failure, read as far as
/// `read_damaged` lets its log read. Fails as SQLite does.
pub(crate) fn is_rolled_back_after_failure(
    reader: &Connection,
    read_damaged: &DamagedFromSequenceReader,
    session_id: SessionId,
    run_id: RunId,
) -> rusqlite::Result<bool> {
    reader
        .prepare_cached(&ROLLED_BACK_AFTER_FAILURE_SQL)?
        .query_row(
            named_params! {
                "@session_id": session_id.text().as_str(),
                "@run_id": run_id.text().as_str(),
                "@read_bound": session_read_bound(read_damaged, &session_id, None),
            },
            |row| row.get(0),
        )
}
