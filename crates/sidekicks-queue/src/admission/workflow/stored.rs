//! Recovery and results use the exact run a workflow execution queued, including after a retry.

use std::sync::{Arc, LazyLock};

use rusqlite::{OptionalExtension as _, named_params};
use serde_json::Value;
use sidekicks_contracts::agent::definition::AgentId;
use sidekicks_contracts::agent::tree::AgentTreeMember;
use sidekicks_contracts::event::registry::SessionEventType;
use sidekicks_contracts::run::events::{AgentRunFailedPayload, AgentRunInterruptedPayload};
use sidekicks_contracts::run::queued::{RunQueuedResolvedAgentPayload, WorkflowAgentOpening};
use sidekicks_contracts::run::state::RunState;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::AnyValue;
use sidekicks_contracts::workflow::definition::document::WorkflowDefinitionId;
use sidekicks_contracts::workflow::definition::item::WorkflowItem;
use sidekicks_contracts::workflow::run::step::record::{WorkflowCost, WorkflowStepKey};
use sidekicks_session::agent_tree::read::head::{
    read_run_final_message, read_run_structured_output,
};
use sidekicks_session::budget::spend::read_session_spend;
use sidekicks_session::queue_store::QueueItemReader;
use sidekicks_session::run::read::RunStateReader;
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::events::session::read::{readable_event_sql, session_read_bound};
use sidekicks_workflow::engine::ports::attached::AgentStepScope;
use sidekicks_workflow::engine::ports::{
    AgentStepOutcome, PortError, WorkflowNodeKey, uncoded_step_error,
};

use super::{QueueAdmission, WorkflowTurn};

const READ_WORKFLOW: &str = "SELECT workflow.session_id, version.definition_id
    FROM workflow_runs AS workflow
    JOIN workflow_versions AS version ON version.id = workflow.workflow_version_id
    WHERE workflow.id = ?";

static READ_OPENING: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT queued.payload
         FROM runs AS child
         JOIN session_events AS queued
           ON queued.session_id = child.session_id AND queued.run_id = child.run_id
         WHERE child.parent_run_id = @workflow AND child.session_id = @session_id
           AND queued.type = '{}' AND {}
           AND json_extract(queued.payload, '$.workflow.step.nodeId') = @node
           AND json_extract(queued.payload, '$.workflow.step.attempt') = @attempt
           AND json_extract(queued.payload, '$.workflow.step.executionIndex') = @execution",
        SessionEventType::AgentRunQueued.as_str(),
        readable_event_sql("queued")
    )
});

static READ_AGENT_OPENING: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT json_extract(queued.payload, '$.workflow') FROM session_events AS queued
         WHERE queued.session_id = @session_id
           AND queued.type = '{}' AND {}
           AND json_extract(queued.payload, '$.workflow.step.workflowRunId') IS NOT NULL
           AND json_extract(queued.payload, '$.resolvedAgent.agentId') = @agent_id",
        SessionEventType::AgentRunQueued.as_str(),
        readable_event_sql("queued")
    )
});

impl QueueAdmission {
    /// The workflow settings of the turn that created this agent, if any. Later messages
    /// keep its workspace and access level without reviving the step's tools or output schema.
    pub(in crate::admission) fn read_agent_opening(
        reader: &rusqlite::Connection,
        session_id: SessionId,
        agent_id: AgentId,
        read_bound: i64,
    ) -> Result<Option<WorkflowAgentOpening>, PortError> {
        let saved = reader
            .prepare_cached(&READ_AGENT_OPENING)?
            .query_row(
                named_params! {
                    "@session_id": session_id.text().as_str(),
                    "@agent_id": agent_id.text().as_str(),
                    "@read_bound": read_bound,
                },
                |row| row.get::<_, String>(0),
            )
            .optional()?;
        let Some(saved) = saved else {
            return Ok(None);
        };
        let mut opening: WorkflowAgentOpening = serde_json::from_str(&saved)?;
        opening.helpers.clear();
        opening.output_schema = None;
        Ok(Some(opening))
    }
}

static READ_TERMINAL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT terminal.payload FROM session_events AS terminal
         WHERE terminal.session_id = @session_id AND terminal.run_id = @run
           AND terminal.type = @type AND {}
         ORDER BY terminal.sequence DESC LIMIT 1",
        readable_event_sql("terminal")
    )
});

/// Reads the queued record and its own opening. A step that never queued a run has neither.
pub(super) async fn read_turn(
    admission: Arc<QueueAdmission>,
    step: WorkflowStepKey,
    scope: AgentStepScope,
) -> Result<Option<(WorkflowTurn, RunState)>, PortError> {
    let damaged = Arc::clone(&admission.deps.read_damaged_from_sequence);
    let read = admission
        .deps
        .pool
        .read(ReadLength::Short, move |reader| {
            let workflow = step.workflow_run_id.text();
            let (session, definition) = reader
                .prepare_cached(READ_WORKFLOW)?
                .query_row([workflow.as_str()], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                })?;
            let read_bound = session_read_bound(damaged.as_ref(), &SessionId::new(&session)?, None);
            let Some(payload) = reader
                .prepare_cached(&READ_OPENING)?
                .query_row(
                    named_params! {
                        "@workflow": workflow.as_str(),
                        "@session_id": session,
                        "@read_bound": read_bound,
                        "@node": step.node_id.as_str(),
                        "@attempt": i64::from(step.attempt),
                        "@execution": i64::from(step.execution_index),
                    },
                    |row| row.get::<_, String>(0),
                )
                .optional()?
            else {
                return Ok::<_, PortError>(None);
            };
            let queued: RunQueuedResolvedAgentPayload = serde_json::from_str(&payload)?;
            let node_key =
                WorkflowNodeKey::new(WorkflowDefinitionId::new(&definition)?, &step.node_id);
            let opening = queued.workflow.ok_or("the workflow run lost its step")?;
            let message = QueueItemReader::new(reader)
                .get(&opening.message_id)?
                .ok_or("the workflow run lost its opening")?;
            let state = RunStateReader::new(reader)
                .read_run(&queued.run_id)?
                .ok_or("the workflow agent run is absent")?
                .state;
            Ok(Some((
                queued.session_id,
                queued.run_id,
                queued.resolved_agent,
                queued.admitted_provider_account_id,
                opening,
                message,
                node_key,
                state,
            )))
        })
        .await?;
    let Some((session_id, run_id, agent, account, opening, message, node_key, state)) = read else {
        return Ok(None);
    };
    let driver = admission
        .deps
        .providers
        .lookup(&agent.binding.provider_name)?;
    Ok(Some((
        WorkflowTurn {
            admission,
            driver,
            session_id,
            run_id,
            agent,
            account,
            parent: sidekicks_contracts::run::id::RunId::new(
                opening.step.workflow_run_id.text().as_str(),
            )?,
            scope,
            opening,
            message,
            node_key,
            signals: Default::default(),
            prepared: tokio::sync::OnceCell::new(),
        },
        state,
    )))
}

impl WorkflowTurn {
    /// Rejoins the terminal event, complete reply and charge for this agent alone.
    pub(super) async fn read_outcome(
        &self,
        state: RunState,
    ) -> Result<AgentStepOutcome, PortError> {
        let deps = &self.admission.deps;
        let session_id = self.session_id;
        let run_id = self.run_id;
        let agent_id = self.agent.agent_id;
        let provider_account_id = self.account.clone();
        let structured = self.opening.output_schema.is_some();
        let read_bound =
            session_read_bound(deps.read_damaged_from_sequence.as_ref(), &session_id, None);
        deps.pool
            .read(ReadLength::Long, move |reader| {
                let terminal = |kind: SessionEventType| {
                    reader.prepare_cached(&READ_TERMINAL)?.query_row(
                        named_params! {
                            "@session_id": session_id.text().as_str(),
                            "@run": run_id.text().as_str(),
                            "@read_bound": read_bound,
                            "@type": kind.as_str(),
                        },
                        |row| row.get::<_, String>(0),
                    )
                };
                let failure = match state {
                    RunState::Completed => {
                        let json = if structured {
                            let Some(text) = read_run_structured_output(
                                reader,
                                &session_id,
                                run_id,
                                read_bound,
                            )?
                            else {
                                return Ok(AgentStepOutcome::Failed {
                                    error: uncoded_step_error(
                                        "The sidekick returned no structured answer.".to_owned(),
                                    ),
                                });
                            };
                            serde_json::from_str(&text)?
                        } else {
                            let text =
                                read_run_final_message(reader, &session_id, run_id, read_bound)?
                                    .ok_or("the completed agent run has no answer")?;
                            Value::String(text)
                        };
                        let spend = read_session_spend(reader, &session_id)?;
                        let cost = spend
                            .agent_spend
                            .into_iter()
                            .find(|spend| spend.agent == AgentTreeMember::Agent { agent_id })
                            .map(|spend| WorkflowCost {
                                usd_micros: spend.subtree_usd_micros,
                                provider_account_id,
                            });
                        return Ok(AgentStepOutcome::Completed {
                            items: vec![WorkflowItem {
                                json: AnyValue(json),
                                binary: None,
                                paired_item: None,
                                error: None,
                            }],
                            cost,
                        });
                    }
                    RunState::Interrupted => {
                        let ended: AgentRunInterruptedPayload = serde_json::from_str(&terminal(
                            SessionEventType::AgentRunInterrupted,
                        )?)?;
                        if let Some(limit) = ended.usage_limit {
                            return Ok(AgentStepOutcome::AccountSpent {
                                provider_account_id: limit.provider_account_id,
                                resets_at: limit.reset_boundary.map(|boundary| boundary.resets_at),
                            });
                        }
                        "The sidekick was interrupted.".to_owned()
                    }
                    RunState::Failed => {
                        let ended: AgentRunFailedPayload =
                            serde_json::from_str(&terminal(SessionEventType::AgentRunFailed)?)?;
                        ended.provider_failure_detail.map_or_else(
                            || "The sidekick run failed.".to_owned(),
                            |detail| detail.as_str().to_owned(),
                        )
                    }
                    RunState::Stopped => "The sidekick was stopped.".to_owned(),
                    RunState::Queued
                    | RunState::Starting
                    | RunState::Running
                    | RunState::Pausing
                    | RunState::Paused
                    | RunState::WaitingForInput
                    | RunState::WaitingForApproval => {
                        return Err("the agent run has no terminal record".into());
                    }
                };
                Ok::<_, PortError>(AgentStepOutcome::Failed {
                    error: uncoded_step_error(failure),
                })
            })
            .await
    }
}
