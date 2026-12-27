//! The runs of one session, as its close and its purge find them, the runs of one agent in it, and
//! whether a run is one of them.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::sync::LazyLock;

use rusqlite::{Connection, named_params};
use sidekicks_contracts::agent::definition::{AgentDefinitionId, AgentId};
use sidekicks_contracts::event::registry::SessionEventType;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::queued::ChildRunProvenance;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_store::database::statement::{StatementBindings, WriteStatement, text_binding};
use sidekicks_store::database::stored_column::{closed_word, text_column};
use sidekicks_store::events::session::read::readable_event_sql;
use sidekicks_store::events::session::skipped_ranges::outside_skipped_ranges_sql;

use crate::run::agent::queued_run_agent_sql;

/// The ids, in one `runId` column, of the runs of the session the `@sessionId` parameter names:
/// the rows the rebuild wrote, every run its events name, so a run the rebuild never reached past
/// a damaged event is still found, and those that had an execution root.
pub const SESSION_RUN_IDS_SQL: &str = "
  SELECT run_id AS runId FROM runs WHERE session_id = @sessionId
  UNION
  SELECT run_id FROM session_events WHERE session_id = @sessionId AND run_id IS NOT NULL
  UNION
  SELECT run_id FROM run_execution_contexts WHERE session_id = @sessionId";

/// The ids of `session_id`'s runs, as [`SESSION_RUN_IDS_SQL`] finds them, read on `reader`, inside
/// the caller's snapshot where it holds one. Fails as SQLite fails or a stored id does not read.
pub(crate) fn read_session_run_ids(
    reader: &Connection,
    session_id: &SessionId,
) -> rusqlite::Result<Vec<RunId>> {
    reader
        .prepare_cached(SESSION_RUN_IDS_SQL)?
        .query_map(
            named_params! { "@sessionId": session_id.text().as_str() },
            |row| text_column(row, 0, |text| RunId::new(&text)),
        )?
        .collect()
}

// Each run of the session whose `agent.run.queued` row is for the agent.
pub(super) static SELECT_AGENT_RUN_IDS_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT queued.run_id FROM session_events AS queued
  WHERE queued.session_id = @sessionId
    AND queued.type = '{run_queued}'
    AND queued.run_id IS NOT NULL
    AND {readable}
    AND {agent} = @agentId",
        run_queued = SessionEventType::AgentRunQueued.as_str(),
        readable = readable_event_sql("queued"),
        agent = queued_run_agent_sql("queued"),
    )
});

/// Runs queued for `agent_id` in `session_id` before `read_bound`, outside skipped ranges,
/// inside the caller's snapshot where it holds one. Fails as SQLite fails or a stored id does not
/// read.
pub(crate) fn read_agent_run_ids(
    reader: &Connection,
    session_id: &SessionId,
    agent_id: &AgentId,
    read_bound: i64,
) -> rusqlite::Result<Vec<RunId>> {
    reader
        .prepare_cached(&SELECT_AGENT_RUN_IDS_SQL)?
        .query_map(
            named_params! {
                "@sessionId": session_id.text().as_str(),
                "@agentId": agent_id.text().as_str(),
                "@read_bound": read_bound,
            },
            |row| text_column(row, 0, |text| RunId::new(&text)),
        )?
        .collect()
}

/// A queued run can change the library only in a session with a saved agent.
/// Seek the changed sessions before reading the history of all saved agents.
pub fn has_saved_agent(
    reader: &Connection,
    sessions: impl IntoIterator<Item = SessionId>,
) -> rusqlite::Result<bool> {
    let mut query = reader.prepare(
        "SELECT 1 FROM agents WHERE session_id = ?1 AND resolved_from_definition_id IS NOT NULL",
    )?;
    for session in sessions {
        if query.exists([session.text().as_str()])? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Last queued run of each saved agent, including repeated lead runs and workflow steps.
/// A provider child names its parent's agent for routing and never counts as another use.
/// Seek each session's queue events once, only in sessions with a saved agent.
pub fn last_definition_uses(
    reader: &Connection,
) -> rusqlite::Result<BTreeMap<AgentDefinitionId, WireInstant>> {
    let child: &'static str = ChildRunProvenance::ProviderSubagent.into();
    let sql = format!(
        "SELECT agent.resolved_from_definition_id, MAX(queued.occurred_at)
           FROM (SELECT DISTINCT session_id FROM agents
                 WHERE resolved_from_definition_id IS NOT NULL) AS scope
           CROSS JOIN session_events AS queued
           JOIN runs AS run ON run.session_id = queued.session_id AND run.run_id = queued.run_id
           JOIN agents AS agent ON agent.session_id = queued.session_id AND agent.id = {agent}
          WHERE queued.session_id = scope.session_id AND queued.type = '{queued}'
            AND {readable} AND run.reached_by IS NOT '{child}'
            AND agent.resolved_from_definition_id IS NOT NULL
          GROUP BY agent.resolved_from_definition_id",
        queued = SessionEventType::AgentRunQueued.as_str(),
        readable = outside_skipped_ranges_sql("queued"),
        agent = queued_run_agent_sql("queued"),
    );
    reader
        .prepare(&sql)?
        .query_map([], |row| {
            Ok((
                text_column(row, 0, closed_word)?,
                text_column(row, 1, closed_word)?,
            ))
        })?
        .collect()
}

/// Reads a row only while the `@runId` parameter names a run of the `@sessionId` session.
pub const RUN_IN_SESSION_SQL: &str =
    "SELECT 1 FROM runs WHERE run_id = @runId AND session_id = @sessionId";

/// A statement that holds only while `run_id` names a run of `session_id`.
pub fn run_in_session_statement(session_id: &SessionId, run_id: &RunId) -> WriteStatement {
    WriteStatement {
        sql: Cow::Borrowed(RUN_IN_SESSION_SQL),
        bindings: StatementBindings::Named(vec![
            text_binding("@sessionId", session_id.text().as_str()),
            text_binding("@runId", run_id.text().as_str()),
        ]),
        expected_row_count: Some(1),
    }
}
