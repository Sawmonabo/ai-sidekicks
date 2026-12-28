//! A session's tree of provider-native helpers: one row per helper its provider named, keyed by a
//! handle the daemon mints, with its place under its parent and the newest run it carries, a
//! projection written in the run event's own write and rebuilt from the log. Over it sit the tree
//! as a client reads it, the sweep that stops every agent below a run or a session, the lookup the
//! drivers' hooks find a helper by, the read of the helpers a driver re-attaches after a restart,
//! and a person's controls on one child, its interrupt.

use std::sync::LazyLock;

use rusqlite::{Connection, OptionalExtension as _, named_params};
use sidekicks_contracts::agent::definition::AgentId;
use sidekicks_contracts::agent::tree::ChildHandle;
use sidekicks_contracts::event::registry::SessionEventType;
use sidekicks_contracts::run::control::StopTrigger;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::queue::QueueItemState;
use sidekicks_contracts::run::queued::ChildRunProvenance;
use sidekicks_contracts::run::state::RunState;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_store::database::sql_list::sql_list_of;
use sidekicks_store::database::stored_column::{closed_word, text_column};
use sidekicks_store::events::session::read::readable_event_sql;

use crate::run::agent::queued_run_agent_sql;
use crate::run::transitions::RUN_TERMINAL_STATES_SQL;

pub mod controls;
pub mod discussion;
pub mod lookup;
pub mod projection;
pub mod read;
pub mod reattach;
pub mod schema;
pub mod store;
pub mod sweep;

/// A standalone child's queue follows its agent through later turns. Provider helper handles
/// occupy a separate namespace.
pub fn agent_queue_handle(agent_id: AgentId) -> ChildHandle {
    ChildHandle::new(format!("agent:{agent_id}")).expect("a prefixed UUID fits a child handle")
}

/// Reads the agent named by a standalone child's handle.
pub fn child_queue_agent(handle: &ChildHandle) -> Option<AgentId> {
    AgentId::new(handle.as_str().strip_prefix("agent:")?).ok()
}

fn child_runs_sql(condition: &str) -> String {
    format!(
        "SELECT r.run_id, r.state, r.reached_by FROM session_events AS queued
        JOIN runs AS r ON r.run_id = queued.run_id AND r.session_id = queued.session_id
        WHERE queued.session_id = @session_id AND queued.type = '{}' AND {}
            AND {} = @agent_id AND r.parent_run_id IS NOT NULL AND {condition}",
        SessionEventType::AgentRunQueued.as_str(),
        readable_event_sql("queued"),
        queued_run_agent_sql("queued"),
    )
}

// A continue keeps its interrupted run until the driver takes the waiting opening.
// Account for that opening in the same snapshot as the run, including after recovery.
fn pending_bridge_opening_sql(run: &str) -> String {
    format!(
        "CASE WHEN {run}.reached_by = '{}' AND {run}.state = '{}' THEN EXISTS (
            SELECT 1 FROM queue_items AS waiting
             WHERE waiting.session_id = {run}.session_id AND waiting.target_run_id = {run}.run_id
               AND waiting.state = '{}') ELSE 0 END",
        <&'static str>::from(ChildRunProvenance::BridgeRun),
        <&'static str>::from(RunState::Interrupted),
        <&'static str>::from(QueueItemState::Queued),
    )
}

fn live_child_sql(run: &str) -> String {
    format!(
        "({run}.state NOT IN ({}) OR {})",
        *RUN_TERMINAL_STATES_SQL,
        pending_bridge_opening_sql(run),
    )
}

/// Child conversations a person can address again after their run finishes.
pub(crate) static STANDALONE_CHILD_SOURCES_SQL: LazyLock<String> = LazyLock::new(|| {
    sql_list_of([
        <&'static str>::from(ChildRunProvenance::BridgeRun),
        <&'static str>::from(ChildRunProvenance::WorkflowStep),
    ])
});

static LATEST_CHILD_RUN: LazyLock<String> = LazyLock::new(|| {
    child_runs_sql(&format!(
        "r.reached_by IN ({})
        ORDER BY {} DESC, queued.sequence DESC LIMIT 1",
        *STANDALONE_CHILD_SOURCES_SQL,
        live_child_sql("r"),
    ))
});

static LIVE_CHILD_RUNS: LazyLock<String> = LazyLock::new(|| {
    child_runs_sql(&format!(
        "(r.reached_by = '{}' OR (@include_workflow AND r.reached_by = '{}'))
          AND {}
         ORDER BY queued.sequence DESC",
        <&'static str>::from(ChildRunProvenance::BridgeRun),
        <&'static str>::from(ChildRunProvenance::WorkflowStep),
        live_child_sql("r"),
    ))
});

/// Which turns of a standalone agent participate in the operation.
#[derive(Clone, Copy, Debug)]
pub enum ChildRunScope {
    /// A bridge handle can stop only its bridge turns.
    Bridge,
    /// A new turn also waits for the workflow step that owns the same conversation.
    Conversation,
}

/// An agent's unfinished runs, including interrupted turns with a pending opening.
/// Newest first so a stop cancels each task before its predecessor.
/// Fails if SQLite refuses the read or a stored run id cannot be decoded.
pub fn live_child_runs(
    reader: &Connection,
    session_id: SessionId,
    agent_id: AgentId,
    read_bound: i64,
    scope: ChildRunScope,
) -> rusqlite::Result<Vec<RunId>> {
    reader
        .prepare_cached(&LIVE_CHILD_RUNS)?
        .query_map(
            named_params! {
                "@session_id": session_id.text().as_str(),
                "@agent_id": agent_id.text().as_str(),
                "@read_bound": read_bound,
                "@include_workflow": matches!(scope, ChildRunScope::Conversation),
            },
            |row| text_column(row, 0, |text| RunId::new(&text)),
        )?
        .collect()
}

/// The newest live standalone run, falling back to the last result only once all work has ended.
/// A canceled follow-up cannot hide its predecessor from a steer or the next admission.
pub fn latest_child_run(
    reader: &Connection,
    session_id: SessionId,
    agent_id: AgentId,
    read_bound: i64,
) -> rusqlite::Result<Option<(RunId, RunState, ChildRunProvenance)>> {
    reader
        .prepare_cached(&LATEST_CHILD_RUN)?
        .query_row(
            named_params! {
                "@session_id":session_id.text().as_str(),
                "@agent_id":agent_id.text().as_str(),
                "@read_bound":read_bound,
            },
            |row| {
                Ok((
                    text_column(row, 0, |text| RunId::new(&text))?,
                    text_column(row, 1, closed_word)?,
                    text_column(row, 2, closed_word)?,
                ))
            },
        )
        .optional()
}

/// A stop at a limit can be continued. A provider stop for good takes the helper out of service.
pub fn can_steer_native(state: RunState, trigger: Option<StopTrigger>) -> bool {
    state != RunState::Stopped || trigger == Some(StopTrigger::TokenLimit)
}
