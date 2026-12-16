//! The runs of one session, as its close and its purge find them, the runs of one agent in it, and
//! whether a run is one of them.

use std::borrow::Cow;
use std::sync::LazyLock;

use rusqlite::{Connection, named_params};
use sidekicks_contracts::agent::definition::AgentId;
use sidekicks_contracts::event::registry::SessionEventType;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_store::database::statement::{StatementBindings, WriteStatement, text_binding};
use sidekicks_store::database::stored_column::text_column;
use sidekicks_store::events::session::read::readable_event_sql;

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

// The projection may stop at a damaged event. Fall back to the birth where it has no row.
static LEAD_RUN_IDS_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT ids.runId FROM ({SESSION_RUN_IDS_SQL}) AS ids
         LEFT JOIN runs ON runs.run_id = ids.runId
         WHERE runs.parent_run_id IS NULL AND (runs.run_id IS NOT NULL OR NOT EXISTS (
             SELECT 1 FROM session_events AS queued WHERE queued.run_id = ids.runId
               AND queued.session_id = @sessionId AND queued.type = '{}'
               AND CASE WHEN json_valid(queued.payload) THEN
                 json_extract(queued.payload, '$.parentRunId') IS NOT NULL ELSE 1 END))",
        SessionEventType::AgentRunQueued.as_str()
    )
});

/// The runs that can own the session's own conversation, including a lead the rebuild missed.
pub(crate) fn read_lead_run_ids(
    reader: &Connection,
    session_id: &SessionId,
) -> rusqlite::Result<Vec<RunId>> {
    read_run_ids(reader, session_id, &LEAD_RUN_IDS_SQL)
}

/// The ids of `session_id`'s runs, as [`SESSION_RUN_IDS_SQL`] finds them, read on `reader`, inside
/// the caller's snapshot where it holds one. Fails as SQLite fails or a stored id does not read.
pub(crate) fn read_session_run_ids(
    reader: &Connection,
    session_id: &SessionId,
) -> rusqlite::Result<Vec<RunId>> {
    read_run_ids(reader, session_id, SESSION_RUN_IDS_SQL)
}

fn read_run_ids(
    reader: &Connection,
    session_id: &SessionId,
    sql: &str,
) -> rusqlite::Result<Vec<RunId>> {
    reader
        .prepare_cached(sql)?
        .query_map(
            named_params! { "@sessionId": session_id.text().as_str() },
            |row| text_column(row, 0, |text| RunId::new(&text)),
        )?
        .collect()
}

// Each run of the session whose `agent.run.queued` row is for the agent.
static SELECT_AGENT_RUN_IDS_SQL: LazyLock<String> = LazyLock::new(|| {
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
