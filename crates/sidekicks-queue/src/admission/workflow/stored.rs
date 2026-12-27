//! Recovery and results use the exact run a workflow execution queued, including after a retry.

use std::sync::{Arc, LazyLock};

use rusqlite::{OptionalExtension as _, named_params};
use serde_json::Value;
use sidekicks_contracts::event::registry::SessionEventType;
use sidekicks_contracts::run::events::{AgentRunFailedPayload, AgentRunInterruptedPayload};
use sidekicks_contracts::run::queued::RunQueuedResolvedAgentPayload;
use sidekicks_contracts::run::state::RunState;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::AnyValue;
use sidekicks_contracts::workflow::definition::document::WorkflowDefinitionId;
use sidekicks_contracts::workflow::definition::item::WorkflowItem;
use sidekicks_contracts::workflow::run::step::record::WorkflowStepKey;
use sidekicks_session::agent_tree::read::head::{
    read_run_final_message, read_run_structured_output,
};
use sidekicks_session::queue_store::{QueueItemReader, QueueItemRecord};
use sidekicks_session::run::read::RunStateReader;
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::events::session::read::{readable_event_sql, session_read_bound};
use sidekicks_workflow::engine::ports::attached::AgentStepScope;
use sidekicks_workflow::engine::ports::{
    AgentStepOutcome, PortError, WorkflowNodeKey, uncoded_step_error,
};
use sidekicks_workflow::runs::cost::execution_cost;
use sidekicks_workflow::runs::record::queued_steps_sql;

use super::{QueueAdmission, WorkflowTurn};

const READ_WORKFLOW: &str = "SELECT workflow.session_id, version.definition_id
    FROM workflow_runs AS workflow
    JOIN workflow_versions AS version ON version.id = workflow.workflow_version_id
    WHERE workflow.id = ?";

static READ_OPENING: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT payload FROM ({})
         WHERE workflow_run_id = @workflow AND session_id = @session_id
           AND sequence < @read_bound AND node_id = @node AND attempt = @attempt
           AND execution_index = @execution ORDER BY sequence DESC LIMIT 1",
        queued_steps_sql(),
    )
});

static READ_RUN_EVENT: LazyLock<String> = LazyLock::new(|| {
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
    peer: Option<QueueItemRecord>,
) -> Result<Option<(WorkflowTurn, RunState)>, PortError> {
    let caller = scope.caller;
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
            let session_id = SessionId::new(&session)?;
            let read_bound = session_read_bound(damaged.as_ref(), &session_id, None);
            let parent = match caller {
                Some(caller) => caller,
                None => sidekicks_contracts::run::id::RunId::new(workflow.as_str())?,
            };
            let payload = if let Some(item) = &peer {
                // A connected agent can have the same step key as its lead. Only the
                // original item identifies the child, including its admitted payer.
                let child = item
                    .target_run_id
                    .ok_or("The original workflow agent is unavailable.")?;
                reader.prepare_cached(&READ_RUN_EVENT)?.query_row(
                    named_params! {
                        "@session_id": session,
                        "@run": child.text().as_str(),
                        "@read_bound": read_bound,
                        "@type": SessionEventType::AgentRunQueued.as_str(),
                    },
                    |row| row.get::<_, String>(0),
                )?
            } else {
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
                payload
            };
            let queued: RunQueuedResolvedAgentPayload = serde_json::from_str(&payload)?;
            let node_key =
                WorkflowNodeKey::new(WorkflowDefinitionId::new(&definition)?, &step.node_id);
            let opening = queued.workflow.ok_or("the workflow run lost its step")?;
            if queued.session_id != session_id
                || queued.parent_run_id != Some(parent)
                || opening.step != step
                || peer.is_some_and(|item| {
                    item.session_id != session_id
                        || item.id != opening.message_id
                        || item.target_run_id != Some(queued.run_id)
                })
            {
                return Err("The workflow agent no longer matches this call.".into());
            }
            let message = QueueItemReader::new(reader)
                .get(&opening.message_id)?
                .ok_or("the workflow run lost its opening")?;
            let state = RunStateReader::new(reader)
                .read_run(&queued.run_id)?
                .ok_or("the workflow agent run is absent")?
                .state;
            Ok(Some((
                queued.session_id,
                parent,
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
    let Some((session_id, parent, run_id, agent, account, opening, message, node_key, state)) =
        read
    else {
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
            parent,
            calls: Default::default(),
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
        // A nested tool returns only its output. Its requests join the owning step once.
        let step = self.scope.caller.is_none().then_some((
            self.opening.step.workflow_run_id,
            self.opening.step.execution_index,
        ));
        let structured = self.opening.output_schema.is_some();
        let read_bound =
            session_read_bound(deps.read_damaged_from_sequence.as_ref(), &session_id, None);
        deps.pool
            .read(ReadLength::Long, move |reader| {
                let terminal = |kind: SessionEventType| {
                    reader.prepare_cached(&READ_RUN_EVENT)?.query_row(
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
                            let text = read_run_final_message(
                                reader,
                                &session_id,
                                run_id,
                                None,
                                read_bound,
                            )?
                            .ok_or("the completed agent run has no answer")?;
                            Value::String(text)
                        };
                        let cost = match step {
                            Some((workflow, position)) => {
                                execution_cost(reader, workflow, position)?
                            }
                            None => None,
                        };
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
