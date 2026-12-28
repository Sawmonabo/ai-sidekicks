//! The lead runs of one session whose provider refused a turn as too long for the context window
//! since its last completed lead turn, and whether a rollback follows a run's failure, read on the
//! log's index of one session's events by type: a completed lead turn shows the conversation works
//! again, so no earlier refused turn is read past it. A run refused is one whose failure names the
//! refusal, or one whose refusal, written before the driver's cut, no such failure follows: a run
//! a restart, a Stop's own end or a lost process settled another way, whose cut is not known.

use std::sync::LazyLock;

use rusqlite::{Connection, named_params};
use sidekicks_contracts::event::registry::SessionEventType;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_session::run::transitions::RUN_TERMINAL_STATES_SQL;
use sidekicks_store::database::stored_column::text_column;
use sidekicks_store::events::session::read::{
    DamagedFromSequenceReader, readable_event_sql, session_read_bound,
};
use sidekicks_store::events::session::skipped_ranges::DAMAGED_EVENTS_SKIPPED_TYPE;

// Each session holding a failed run or a refused turn, and whether its newest of those follows its
// newest completed lead turn or the session skipped a damaged range, each probe a seek on the
// log's index of one session's events by type. Damage is not read here: a session whose damage
// hides a later completed turn reads its refused runs whole.
static FAILED_SESSIONS_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT newest.id, newest.failed > ifnull(newest.completed, -1) OR EXISTS (
    SELECT 1 FROM session_events AS skip
    WHERE skip.session_id = newest.id AND skip.type = '{skipped}')
  FROM (SELECT sessions.id,
      (SELECT max(failed.sequence) FROM session_events AS failed
        WHERE failed.session_id = sessions.id AND failed.type IN ('{failed}', '{exceeded}'))
        AS failed,
      (SELECT turn.sequence FROM session_events AS turn
        JOIN runs AS turn_run ON turn_run.run_id = turn.run_id
        WHERE turn.session_id = sessions.id AND turn.type = '{completed}'
          AND turn_run.parent_run_id IS NULL
        ORDER BY turn.sequence DESC LIMIT 1) AS completed
    FROM sessions) AS newest
  WHERE newest.failed IS NOT NULL AND {writable}",
        writable = sidekicks_store::events::session::ownership::writable_sql("newest.id"),
        skipped = DAMAGED_EVENTS_SKIPPED_TYPE.as_str(),
        failed = SessionEventType::AgentRunFailed.as_str(),
        exceeded = SessionEventType::AgentRunContextWindowExceeded.as_str(),
        completed = SessionEventType::AgentTurnCompleted.as_str(),
    )
});

// Each lead run of `@session_id` refused as too long for the context window after the session's
// last readable completed lead turn, oldest first, and `@run_id` alone where it is not NULL:
// whether the provider's cut landed, and whether a rollback of the run follows the refusal. A
// refusal no too-long failure follows counts once its run has ended with no rollback after it,
// since an undo that cut the turn rolls the run back and owns its messages; its cut is not known.
static REFUSED_RUNS_SQL: LazyLock<String> = LazyLock::new(|| {
    let last_completed = format!(
        "ifnull((SELECT turn.sequence FROM session_events AS turn
      JOIN runs AS turn_run ON turn_run.run_id = turn.run_id
      WHERE turn.session_id = @session_id AND turn.type = '{completed}'
        AND turn_run.parent_run_id IS NULL AND {readable_turn}
      ORDER BY turn.sequence DESC LIMIT 1), -1)",
        completed = SessionEventType::AgentTurnCompleted.as_str(),
        readable_turn = readable_event_sql("turn"),
    );
    let is_too_long = |alias: &str| {
        format!("json_extract({alias}.payload, '$.failureCause.cause') = 'contextWindowExceeded'")
    };
    format!(
        "SELECT run_id, is_cut, is_rolled_back FROM (
  SELECT failed.run_id, failed.sequence,
      json_extract(failed.payload, '$.failureCause.cutFailure') IS NULL AS is_cut,
      EXISTS (SELECT 1 FROM session_events AS rolled
        WHERE rolled.session_id = @session_id AND rolled.type = '{rolled_back}'
          AND rolled.sequence > failed.sequence AND rolled.run_id = failed.run_id
          AND {readable_rolled}) AS is_rolled_back
    FROM session_events AS failed JOIN runs ON runs.run_id = failed.run_id
    WHERE failed.session_id = @session_id AND failed.type = '{failed}'
      AND (@run_id IS NULL OR failed.run_id = @run_id)
      AND failed.sequence > {last_completed}
      AND runs.parent_run_id IS NULL AND {readable_failed} AND {failed_is_too_long}
  UNION ALL
  SELECT refused.run_id, refused.sequence, 0, 0
    FROM session_events AS refused JOIN runs ON runs.run_id = refused.run_id
    WHERE refused.session_id = @session_id AND refused.type = '{exceeded}'
      AND (@run_id IS NULL OR refused.run_id = @run_id)
      AND refused.sequence > {last_completed}
      AND runs.parent_run_id IS NULL AND runs.state IN ({terminal_states})
      AND {readable_refused}
      AND NOT EXISTS (SELECT 1 FROM session_events AS later
        WHERE later.session_id = @session_id AND later.run_id = refused.run_id
          AND later.sequence > refused.sequence AND {readable_later}
          AND (later.type IN ('{exceeded}', '{rolled_back}')
            OR (later.type = '{failed}' AND {later_is_too_long}))))
  ORDER BY sequence",
        rolled_back = SessionEventType::AgentRunRolledBack.as_str(),
        failed = SessionEventType::AgentRunFailed.as_str(),
        exceeded = SessionEventType::AgentRunContextWindowExceeded.as_str(),
        terminal_states = *RUN_TERMINAL_STATES_SQL,
        readable_rolled = readable_event_sql("rolled"),
        readable_failed = readable_event_sql("failed"),
        readable_refused = readable_event_sql("refused"),
        readable_later = readable_event_sql("later"),
        failed_is_too_long = is_too_long("failed"),
        later_is_too_long = is_too_long("later"),
    )
});

/// A lead run whose provider refused a turn as too long for the context window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct RefusedRun {
    /// The run.
    pub(crate) run_id: RunId,
    /// Whether the provider's cut of the turn landed, its failure carrying no cut failure; never
    /// on a refusal no such failure follows.
    pub(crate) is_cut: bool,
    /// Whether a rollback of the run follows its failure.
    pub(crate) is_rolled_back: bool,
}

/// The sessions whose refused runs may hold a turn too long for the context window after their
/// last completed lead turn: each whose newest failed run or refused turn follows that turn, and
/// each whose log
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

/// The lead runs of `session_id` refused as too long for the context window after its last
/// completed lead turn, oldest first, read as far as `read_damaged` lets its log read. Fails as
/// SQLite does, or when a stored run id does not read.
pub(crate) fn read_refused_runs(
    reader: &Connection,
    read_damaged: &DamagedFromSequenceReader,
    session_id: SessionId,
) -> rusqlite::Result<Vec<RefusedRun>> {
    query_refused_runs(reader, read_damaged, session_id, None)
}

/// `run_id` as [`read_refused_runs`] reads it, `None` where it is not one of them. Fails as SQLite
/// does, or when a stored run id does not read.
pub(crate) fn read_refused_run(
    reader: &Connection,
    read_damaged: &DamagedFromSequenceReader,
    session_id: SessionId,
    run_id: RunId,
) -> rusqlite::Result<Option<RefusedRun>> {
    Ok(query_refused_runs(reader, read_damaged, session_id, Some(run_id))?.pop())
}

// The refused runs of `session_id`, of `run_id` alone where one is named.
fn query_refused_runs(
    reader: &Connection,
    read_damaged: &DamagedFromSequenceReader,
    session_id: SessionId,
    run_id: Option<RunId>,
) -> rusqlite::Result<Vec<RefusedRun>> {
    reader
        .prepare_cached(&REFUSED_RUNS_SQL)?
        .query_map(
            named_params! {
                "@session_id": session_id.text().as_str(),
                "@run_id": run_id.map(|run_id| run_id.text().as_str().to_owned()),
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
