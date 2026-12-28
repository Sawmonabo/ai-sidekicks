//! The session's lead run and the messages its interrupted run passes on.

use std::borrow::Cow;
use std::sync::LazyLock;

use rusqlite::OptionalExtension as _;
use sidekicks_contracts::event::registry::SessionEventType;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::queue::summary::LeadTurnRetry;
use sidekicks_contracts::run::queue::{QueueItemId, QueueItemState};
use sidekicks_contracts::run::state::RunState;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_store::database::sql_list::sql_list_of;
use sidekicks_store::database::statement::{StatementBindings, WriteStatement, text_binding};
use sidekicks_store::database::stored_column::{closed_word, text_column};

use super::{CurrentLeadRun, QueueItemReader, session_statement};
use crate::run::agent::queued_run_agent_sql;
use crate::run::transitions::RUN_TERMINAL_STATES_SQL;

// Matches the session's lead runs that have not ended, queued ones among them; a send that starts
// one expects none.
static LIVE_LEAD_RUNS_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT 1 FROM runs
  WHERE session_id = @session_id AND {}
    AND state NOT IN ({})",
        compose_lead_run_predicate("runs"),
        *RUN_TERMINAL_STATES_SQL
    )
});

// Matches the session's lead runs that hold its turn: any state but ended, queued, starting (the
// driver orders its start) and held on the person (the provider's own turn may take that lead).
static TURN_HOLDING_LEAD_RUNS_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT 1 FROM runs
  WHERE session_id = @session_id AND {}
    AND state NOT IN ({}, {})",
        compose_lead_run_predicate("runs"),
        *RUN_TERMINAL_STATES_SQL,
        sql_list_of(
            [
                RunState::Queued,
                RunState::Starting,
                RunState::WaitingForApproval,
                RunState::WaitingForInput,
            ]
            .map(<&'static str>::from)
        )
    )
});

// The session's current lead run, whatever its state: its newest but those whose start failed. A
// lead run never reaches the provider after a newer lead run of its session exists, so id order is
// start order.
static CURRENT_LEAD_RUN_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT run_id, state FROM runs
  WHERE session_id = ? AND {} AND {}
  ORDER BY run_id DESC LIMIT 1",
        compose_lead_run_predicate("runs"),
        compose_current_lead_run_predicate("runs")
    )
});

/// No lead run of the session of the `runs` row is newer and counts as current.
pub(crate) static NO_NEWER_CURRENT_LEAD_RUN_SQL: LazyLock<String> =
    LazyLock::new(|| no_newer_lead_run_sql(&compose_current_lead_run_predicate("newer")));

fn no_newer_lead_run_sql(counts: &str) -> String {
    format!(
        "NOT EXISTS (SELECT 1 FROM runs AS newer
      WHERE newer.session_id = runs.session_id AND {}
        AND newer.run_id > runs.run_id AND {counts})",
        compose_lead_run_predicate("newer"),
    )
}

// Canceling the app's sole opening before dispatch leaves the original turn retryable.
// The stopped run remains current for all other purposes, including retiring the automatic wait.
fn no_successor_to_failed_turn_sql() -> String {
    no_newer_lead_run_sql(&format!(
        "{} AND NOT EXISTS (
            SELECT 1 FROM session_events stopped
            JOIN queue_items item ON item.target_run_id = stopped.run_id
                AND item.session_id = stopped.session_id
            WHERE {} AND newer.state = '{}' AND stopped.session_id = newer.session_id
                AND stopped.run_id = newer.run_id AND stopped.run_version = newer.run_version
                AND stopped.type = '{}' AND json_extract(stopped.payload, '$.trigger') = 'messagesRemoved'
                AND json_extract(stopped.payload, '$.previousState') IN ('{}', '{}')
                AND item.state = '{}' AND item.device_id IS NULL AND item.child_handle IS NULL
                AND json_extract(item.payload, '$.quota') = runs.run_id
                AND NOT EXISTS (SELECT 1 FROM queue_items other
                    WHERE other.target_run_id = newer.run_id AND other.id <> item.id))",
        compose_current_lead_run_predicate("newer"),
        compose_current_lead_run_predicate("runs"),
        <&'static str>::from(RunState::Stopped),
        SessionEventType::AgentRunStopped.as_str(),
        <&'static str>::from(RunState::Queued),
        <&'static str>::from(RunState::Starting),
        <&'static str>::from(QueueItemState::Canceled),
    ))
}

// Matches the lead run bound at the one `?` while a newer lead run of its session counts as
// current.
static NEWER_CURRENT_LEAD_RUN_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT 1 FROM runs WHERE run_id = ? AND {} AND NOT ({})",
        compose_lead_run_predicate("runs"),
        *NO_NEWER_CURRENT_LEAD_RUN_SQL
    )
});

// The interrupted lead run a send continues, while it is its session's current lead run.
static CURRENT_INTERRUPTED_LEAD_RUN_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT 1 FROM runs
  WHERE run_id = @run_id AND state = '{}' AND {}
    AND {}",
        <&'static str>::from(RunState::Interrupted),
        compose_lead_run_predicate("runs"),
        *NO_NEWER_CURRENT_LEAD_RUN_SQL
    )
});

// A lead message waiting for the session's current lead run while it rests interrupted, which the
// run's continue takes as the session's next turn.
static CONTINUE_WAITING_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT 1 FROM queue_items JOIN runs ON runs.run_id = queue_items.target_run_id
  WHERE queue_items.session_id = @session_id AND queue_items.child_handle IS NULL
    AND queue_items.state = '{}' AND runs.state = '{}'
    AND {}
    AND {}
  LIMIT 1",
        <&'static str>::from(QueueItemState::Queued),
        <&'static str>::from(RunState::Interrupted),
        compose_lead_run_predicate("runs"),
        *NO_NEWER_CURRENT_LEAD_RUN_SQL
    )
});

// Points the lead messages waiting for the session's interrupted lead runs at the run that takes
// over from them; their places, and so their order, stay as they are.
static TAKE_OVER_INTERRUPTED_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "UPDATE queue_items
    SET target_run_id = @run_id, updated_at = @now, continue_at_version = NULL
  WHERE session_id = @session_id AND child_handle IS NULL AND state = '{}'
    AND target_run_id IN (SELECT run_id FROM runs
      WHERE session_id = @session_id AND {}
        AND state = '{}')",
        <&'static str>::from(QueueItemState::Queued),
        compose_lead_run_predicate("runs"),
        <&'static str>::from(RunState::Interrupted)
    )
});

// The session's newest lead run that has not ended.
static LIVE_LEAD_RUN_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT run_id FROM runs
  WHERE session_id = ? AND {}
    AND state NOT IN ({})
  ORDER BY run_id DESC LIMIT 1",
        compose_lead_run_predicate("runs"),
        *RUN_TERMINAL_STATES_SQL
    )
});

/// Holds only while the session has no lead run that has not ended, queued or live.
pub fn no_live_lead_run_statement(session_id: &SessionId) -> WriteStatement {
    session_statement(&LIVE_LEAD_RUNS_SQL, session_id, 0)
}

/// No new lead has taken this failed turn's place or changed the conversation since the press.
pub fn current_failed_lead_statement(
    session_id: &SessionId,
    turn: LeadTurnRetry,
) -> WriteStatement {
    static CURRENT: LazyLock<String> = LazyLock::new(|| {
        format!(
            "SELECT 1 FROM runs WHERE session_id = @session_id AND run_id = @run_id
            AND run_version = @version AND state = '{}' AND {} AND {}
            AND NOT EXISTS ({}) AND EXISTS (SELECT 1 FROM session_events AS failed
                WHERE failed.session_id = runs.session_id AND failed.run_id = runs.run_id
                    AND failed.type = '{}' AND failed.run_version = runs.run_version)
            AND EXISTS (SELECT 1 FROM session_events AS queued
                JOIN agents ON agents.id = {}
                WHERE queued.session_id = runs.session_id AND queued.run_id = runs.run_id
                    AND queued.type = '{}' AND agents.pending_switch IS NULL
                    AND agents.provider_name = (SELECT provider_name FROM runtime_bindings
                        WHERE runtime_bindings.run_id = runs.run_id ORDER BY id DESC LIMIT 1))",
            <&'static str>::from(RunState::Failed),
            compose_lead_run_predicate("runs"),
            no_successor_to_failed_turn_sql(),
            *LIVE_LEAD_RUNS_SQL,
            SessionEventType::AgentRunFailed.as_str(),
            queued_run_agent_sql("queued"),
            SessionEventType::AgentRunQueued.as_str(),
        )
    });
    WriteStatement {
        sql: Cow::Borrowed(CURRENT.as_str()),
        bindings: StatementBindings::Named(vec![
            text_binding("@session_id", session_id.text().as_str()),
            text_binding("@run_id", turn.run_id.text().as_str()),
            (
                Cow::Borrowed("@version"),
                i64::from(turn.expected_run_version).into(),
            ),
        ]),
        expected_row_count: Some(1),
    }
}

/// Holds only while no lead run of the session runs, pauses or rests paused; a queued or starting
/// lead run, and one waiting on the person, whose turn a provider's own turn takes, do not count.
pub(crate) fn no_turn_holding_lead_run_statement(session_id: &SessionId) -> WriteStatement {
    session_statement(&TURN_HOLDING_LEAD_RUNS_SQL, session_id, 0)
}

/// Holds only while `run_id` reads interrupted and is its session's current lead run.
pub fn current_interrupted_lead_run_statement(run_id: &RunId) -> WriteStatement {
    WriteStatement {
        sql: Cow::Borrowed(CURRENT_INTERRUPTED_LEAD_RUN_SQL.as_str()),
        bindings: StatementBindings::Named(vec![text_binding("@run_id", run_id.text().as_str())]),
        expected_row_count: Some(1),
    }
}

/// Retain the continue asked for with this message until its wait or the interruption ends.
/// The same write guards the current interrupted lead and, for a limit, its exact version.
pub fn continue_waiting_statement(run_id: RunId, item_id: QueueItemId) -> WriteStatement {
    static GRANT: LazyLock<String> = LazyLock::new(|| {
        format!(
            "UPDATE queue_items
         SET continue_at_version = (SELECT run_version FROM runs WHERE run_id = @run_id)
         WHERE target_run_id = @run_id AND id = @item AND state = '{}'",
            <&'static str>::from(QueueItemState::Queued),
        )
    });
    WriteStatement {
        sql: Cow::Borrowed(GRANT.as_str()),
        bindings: StatementBindings::Named(vec![
            text_binding("@run_id", run_id.text().as_str()),
            text_binding("@item", item_id.text().as_str()),
        ]),
        expected_row_count: Some(1),
    }
}

/// Holds only while no lead message waits for the session's current lead run as it rests
/// interrupted, so no continue of that run holds the session's next turn.
pub(crate) fn no_continue_waiting_statement(session_id: &SessionId) -> WriteStatement {
    session_statement(&CONTINUE_WAITING_SQL, session_id, 0)
}

/// The statement that moves the lead messages waiting for the session's interrupted lead runs to
/// `run_id`, a newer lead run that takes over from them, in their order. Written with that run's
/// `running`, so a run that never runs leaves them for the interrupted run's continue.
pub(crate) fn take_over_interrupted_statement(
    session_id: &SessionId,
    run_id: &RunId,
    now: &WireInstant,
) -> WriteStatement {
    WriteStatement {
        sql: Cow::Borrowed(TAKE_OVER_INTERRUPTED_SQL.as_str()),
        bindings: StatementBindings::Named(vec![
            text_binding("@session_id", session_id.text().as_str()),
            text_binding("@run_id", run_id.text().as_str()),
            text_binding("@now", now.as_str()),
        ]),
        expected_row_count: None,
    }
}

impl QueueItemReader<'_> {
    /// The session's newest lead run that has not ended, or `None` while none is live.
    pub fn read_live_lead_run(&self, session_id: &SessionId) -> rusqlite::Result<Option<RunId>> {
        self.reader
            .prepare_cached(&LIVE_LEAD_RUN_SQL)?
            .query_row([session_id.text().as_str()], |row| {
                text_column(row, 0, |text| RunId::new(&text))
            })
            .optional()
    }

    /// An event arriving from outside may only open a fresh daemon turn. The
    /// same checks run atomically when that turn is queued.
    pub fn can_start_daemon_turn(&self, session_id: &SessionId) -> rusqlite::Result<bool> {
        Ok(self.read_live_lead_run(session_id)?.is_none()
            && !self
                .reader
                .prepare(&CONTINUE_WAITING_SQL)?
                .exists([session_id.text().as_str()])?)
    }

    /// The session's current lead run and its state: its newest, but one whose start failed before
    /// it ran leaves the run before it current; `None` before its first run.
    pub fn read_current_lead_run(
        &self,
        session_id: &SessionId,
    ) -> rusqlite::Result<Option<CurrentLeadRun>> {
        self.reader
            .prepare_cached(&CURRENT_LEAD_RUN_SQL)?
            .query_row([session_id.text().as_str()], |row| {
                Ok(CurrentLeadRun {
                    run_id: text_column(row, 0, |text| RunId::new(&text))?,
                    state: text_column(row, 1, closed_word)?,
                })
            })
            .optional()
    }

    /// Whether a message still waiting for this interruption carries an explicit continue.
    pub fn requests_continue(&self, run_id: RunId) -> rusqlite::Result<bool> {
        static ASKED: LazyLock<String> = LazyLock::new(|| {
            format!(
            "SELECT EXISTS(SELECT 1 FROM queue_items q JOIN runs r ON q.target_run_id = r.run_id
                WHERE r.run_id = ?1 AND r.state = '{}' AND q.state = '{}'
                AND q.continue_at_version = r.run_version)",
            <&'static str>::from(RunState::Interrupted),
            <&'static str>::from(QueueItemState::Queued),
        )
        });
        self.reader
            .prepare_cached(&ASKED)?
            .query_row([run_id.text().as_str()], |row| row.get(0))
    }

    /// Whether `run_id` is a lead run and a lead run of its session minted after it counts as
    /// current: a turn its provider started, which takes the session's turn from a queued,
    /// starting or resting run; `false` for a helper's run.
    pub fn has_newer_current_lead_run(&self, run_id: &RunId) -> rusqlite::Result<bool> {
        Ok(self
            .reader
            .prepare_cached(&NEWER_CURRENT_LEAD_RUN_SQL)?
            .query_row([run_id.text().as_str()], |_row| Ok(()))
            .optional()?
            .is_some())
    }
}

// The condition that the lead run `alias` names counts as its session's current one: any but one
// whose start failed before it ever ran, such as the run of a turn a provider started itself that
// failed to open, which never stood in for the run before it.
fn compose_current_lead_run_predicate(alias: &str) -> String {
    format!(
        "({alias}.state <> '{}'
    OR EXISTS (SELECT 1 FROM session_events
      WHERE session_events.session_id = {alias}.session_id AND session_events.type = '{}'
        AND session_events.run_id = {alias}.run_id))",
        <&'static str>::from(RunState::Failed),
        SessionEventType::AgentRunRunning.as_str()
    )
}

// The condition that the run `alias` names is a lead run: no run started it.
fn compose_lead_run_predicate(alias: &str) -> String {
    format!("{alias}.parent_run_id IS NULL")
}
