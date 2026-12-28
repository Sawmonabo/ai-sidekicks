//! The authority recorded at the run's own admission. Native helpers keep the
//! requesting agent's identity even after a parent correction or an interruption.

use std::sync::LazyLock;

use rusqlite::{Connection, OptionalExtension as _, named_params};
use sidekicks_contracts::agent::definition::AgentId;
use sidekicks_contracts::event::registry::SessionEventType;
use sidekicks_contracts::provider::driver::capabilities::ExecutionPosture;
use sidekicks_contracts::run::events::AgentRunRunningPayload;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::queued::{ChildRunProvenance, WorkflowAgentOpening};
use sidekicks_contracts::run::state::RunState;
use sidekicks_contracts::session::controls::methods::PermissionLevel;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_store::database::stored_column::text_column;
use sidekicks_store::events::session::read::readable_event_sql;
use sidekicks_workspace::run_setup_gates::{
    ChildPostureSource, ParentRun, RunSetupContext, RunSetupGateError,
};

use super::RunStateReader;
use crate::run::agent::RunAgentReader;
use crate::run::engine::errors::RunEngineError;

// Read the newest stamp only. A pause/resume can enter running without changing it.
// An unreadable stamp or opening must not expose an older or inherited grant.
static READ_STAMP: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT CASE WHEN {readable} THEN running.payload END
         FROM session_events AS running
         WHERE running.session_id = @session_id AND running.run_id = @run_id
           AND running.type = '{running}'
           AND json_extract(running.payload, '$.executionPosture') IS NOT NULL
           AND NOT EXISTS (
             SELECT 1 FROM run_execution_contexts AS owned
             WHERE owned.run_id = running.run_id AND (owned.session_id <> running.session_id
               OR (owned.released_at IS NOT NULL) <> @released))
           AND EXISTS (
             SELECT 1 FROM session_events AS queued
             WHERE queued.session_id = @session_id AND queued.run_id = @run_id
               AND queued.type = '{queued}' AND {opening})
         ORDER BY running.sequence DESC LIMIT 1",
        running = SessionEventType::AgentRunRunning.as_str(),
        queued = SessionEventType::AgentRunQueued.as_str(),
        readable = readable_event_sql("running"),
        opening = readable_event_sql("queued"),
    )
});

static READ_AGENT_OPENING: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT CASE WHEN {readable} THEN json_extract(queued.payload, '$.workflow') END
         FROM session_events AS queued
         WHERE queued.session_id = @session_id
           AND queued.type = '{}'
           AND json_type(queued.payload, '$.workflow') IS NOT NULL
           AND json_extract(queued.payload, '$.resolvedAgent.agentId') = @agent_id",
        SessionEventType::AgentRunQueued.as_str(),
        readable = readable_event_sql("queued")
    )
});

/// The workflow settings of the turn that created this agent, if any. Later messages
/// keep its workspace and access level without reviving the step's tools or output schema.
pub fn read_agent_opening(
    reader: &Connection,
    session_id: SessionId,
    agent_id: AgentId,
    read_bound: i64,
) -> rusqlite::Result<Option<WorkflowAgentOpening>> {
    reader
        .prepare_cached(&READ_AGENT_OPENING)?
        .query_row(
            named_params! {
                "@session_id": session_id.text().as_str(),
                "@agent_id": agent_id.text().as_str(),
                "@read_bound": read_bound,
            },
            |row| {
                let mut opening: WorkflowAgentOpening =
                    text_column(row, 0, |text| serde_json::from_str(&text))?;
                opening.helpers.clear();
                opening.output_schema = None;
                Ok(opening)
            },
        )
        .optional()
}

/// Reports the effective level recorded when this run entered running, including any
/// provider fallback. It conveys no live authority. Fails if the stamp cannot be read.
pub fn read_started_level(
    reader: &Connection,
    session_id: SessionId,
    run_id: RunId,
    read_bound: i64,
) -> rusqlite::Result<Option<PermissionLevel>> {
    Ok(read_stamp(reader, session_id, run_id, read_bound, None)?
        .map(|posture| posture.permission_level()))
}

fn read_stamp(
    reader: &Connection,
    session_id: SessionId,
    run_id: RunId,
    read_bound: i64,
    released: Option<bool>,
) -> rusqlite::Result<Option<ExecutionPosture>> {
    let stamp: Option<AgentRunRunningPayload> = reader
        .prepare_cached(&READ_STAMP)?
        .query_row(
            named_params! {
                "@session_id": session_id.text().as_str(),
                "@run_id": run_id.text().as_str(),
                "@released": released,
                "@read_bound": read_bound,
            },
            |row| text_column(row, 0, |text| serde_json::from_str(&text)),
        )
        .optional()?;
    Ok(stamp
        .filter(|entry| entry.session_id == session_id && entry.run_id == run_id)
        .and_then(|entry| entry.execution_posture))
}

/// Reads the exact run, agent and checkout together. A parent link alone cannot
/// identify a grant. The queued payer records admission, while a runtime binding
/// follows the provider's actual account moves.
pub(crate) fn read_run_grant(
    reader: &Connection,
    session_id: SessionId,
    run_id: RunId,
    state: RunState,
    read_bound: i64,
) -> Result<RunSetupContext, RunEngineError> {
    let unavailable = || RunEngineError::Gate {
        run_id,
        source: Box::new(RunSetupGateError::Failed(
            "the run's original permissions are unavailable".into(),
        )),
    };
    let snapshot = reader.unchecked_transaction()?;
    let runs = RunStateReader::new(&snapshot);
    let run = runs
        .read_run_parentage(&run_id)?
        .filter(|row| row.session_id == session_id && row.state == state)
        .ok_or_else(unavailable)?;
    let execution_posture = read_stamp(
        &snapshot,
        session_id,
        run_id,
        read_bound,
        Some(state.is_terminal()),
    )?
    .ok_or_else(unavailable)?;
    let agents = RunAgentReader::new(&snapshot);
    let agent = agents.read_agent(&session_id, &run_id)?;
    agents.read_admitted_account(&session_id, &run_id)?;
    let workflow = read_agent_opening(&snapshot, session_id, agent, read_bound)?;
    if run.reached_by.is_some() != run.parent_run_id.is_some()
        || (workflow.is_some() && run.parent_run_id.is_none())
        || (workflow.is_none() && run.reached_by == Some(ChildRunProvenance::WorkflowStep))
    {
        return Err(unavailable());
    }
    let workspace_id = runs.read_run_bound_workspace(&run_id)?;
    Ok(RunSetupContext {
        session_id,
        run_id,
        opening_words: None,
        workspace_id,
        parent_run: run.parent_run_id.map(|parent| ParentRun {
            posture_source: ChildPostureSource::Retained(run_id),
            run_id: parent,
            workspace_id,
            workflow_run_id: workflow.map(|opening| opening.step.workflow_run_id),
        }),
        execution_posture,
    })
}
