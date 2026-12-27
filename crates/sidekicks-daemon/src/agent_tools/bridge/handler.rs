//! The six agent tools the shared callback host adjudicates before dispatch.

use std::sync::Arc;

use serde_json::Value;
use sidekicks_agent::tools::bridge::{
    AgentHandleArguments, AgentMessageArguments, AgentRunArguments, AgentWaitArguments,
};
use sidekicks_contracts::agent::definition::binding::{AgentBindingOverrides, ProviderToken};
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::orchestration::{
    AgentRunCreateRequest, DefinitionRunCreateRequest, LiveAgentRunCreateRequest,
};
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::queue::MessageContent;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_provider::callback_tools::host::CallbackToolPortError;
use sidekicks_provider::driver::callback_tool::{
    CallbackToolInvocation, CallbackToolResult, CallbackToolStanding,
};
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::native_helpers::{
    AGENT_CLOSE, AGENT_LIST, AGENT_MESSAGE, AGENT_RUN, AGENT_STOP, AGENT_WAIT,
};
use sidekicks_queue::error::QueueError;
use sidekicks_queue::service::AgentRunSender;
use sidekicks_session::interventions::mint_client_key;
use sidekicks_session::queue_store::BridgeTask;
use sidekicks_session::run::read::read_run_provider;
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::events::log_service::FollowStart;
use sidekicks_store::events::log_service::admission::AppendCancellation;
use sidekicks_workspace::lost_folder::LostFolderError;
use tokio::sync::oneshot;

use super::close::StopOutcome;
use super::handles::{
    BridgeHandleCloseReason, list_open_bridge_handles, mint_bridge_handle, resolve_bridge_handle,
};
use super::wait::WaitDeadline;
use super::{AgentBridge, BridgeResult, Peer};
use crate::agent_tools::{AgentToolError, settle_action};

enum Submission {
    Task(AgentRunArguments),
    Message(MessageContent),
}

enum Operation {
    Submit(Submission),
    Stop,
    Close,
}

impl AgentBridge {
    /// Answers a checked and approved call. Only a tool result carries an expected refusal.
    pub(crate) async fn execute(
        self: &Arc<Self>,
        mut call: CallbackToolInvocation,
    ) -> BridgeResult<CallbackToolResult> {
        let Some(standing) = call.standing.as_ref() else {
            return Ok(CallbackToolResult::expired());
        };
        if call.terminal.is_some() || !standing.is_current() {
            return Ok(CallbackToolResult::expired());
        }
        let session = call.session_id;
        let caller = call.run_id;
        let arguments = Value::Object(std::mem::take(&mut call.arguments));
        let tool = call.tool_name.as_str();
        if tool == AGENT_LIST {
            let mut lines = Vec::new();
            for handle in list_open_bridge_handles(&self.reads, session).await? {
                if !standing.is_current() {
                    return Ok(CallbackToolResult::expired());
                }
                let Some(peer) = self.peer(session, caller, handle).await? else {
                    continue;
                };
                lines.push(format!(
                    "h-{} · {} · {}",
                    peer.handle.number.get(),
                    peer.name,
                    peer.status()
                ));
            }
            if !standing.is_current() {
                return Ok(CallbackToolResult::expired());
            }
            return Ok(completed(if lines.is_empty() {
                "No subagent you started with agent_run is open.".into()
            } else {
                lines.join("\n")
            }));
        }
        if tool == AGENT_WAIT {
            let request: AgentWaitArguments = serde_json::from_value(arguments)?;
            let Some(number) = handle_number(&request.handle) else {
                return Ok(unknown_handle(&request.handle));
            };
            let deadline = WaitDeadline::new(request.timeout_seconds);
            let resolved = deadline
                .read(self, self.resolve(session, caller, number))
                .await?;
            if !standing.is_current() {
                return Ok(CallbackToolResult::expired());
            }
            let Some(peer) = resolved else {
                return Ok(unknown_handle(&request.handle));
            };
            if let Some(closed) = &peer.handle.close {
                return Ok(
                    if closed.reason == BridgeHandleCloseReason::CloseClockRanOut {
                        completed(super::close::timed_out(&peer.label()))
                    } else {
                        closed_handle(&request.handle)
                    },
                );
            }
            let _waiting = self.begin_wait(peer.key());
            return self.wait(&peer, deadline, standing).await;
        }
        if call.acting_level().is_none() {
            return Ok(CallbackToolResult::expired());
        }
        let standing = standing.clone();
        let tool = call.tool_name.clone();
        let bridge = Arc::clone(self);
        let action = settle_action(&call, move |cancel| async move {
            bridge
                .act(session, caller, tool.as_str(), arguments, standing, cancel)
                .await
                .map_err(AgentToolError::Failed)
        })
        .await;
        match action {
            Ok(answer) => Ok(answer),
            Err(AgentToolError::Denied(error)) => {
                Ok(CallbackToolResult::Denied { error: Some(error) })
            }
            Err(AgentToolError::Refused(error)) => Ok(failed(error)),
            Err(AgentToolError::Failed(error)) => Err(error),
        }
    }

    async fn act(
        self: &Arc<Self>,
        session: SessionId,
        caller: RunId,
        tool: &str,
        arguments: Value,
        standing: CallbackToolStanding,
        cancel: AppendCancellation,
    ) -> BridgeResult<CallbackToolResult> {
        let (handle, operation) = match tool {
            AGENT_RUN => {
                let mut request: AgentRunArguments = serde_json::from_value(arguments)?;
                let Some(handle) = request.handle.take() else {
                    return self
                        .run(
                            session,
                            caller,
                            Submission::Task(request),
                            None,
                            standing,
                            cancel,
                        )
                        .await;
                };
                (handle, Operation::Submit(Submission::Task(request)))
            }
            AGENT_MESSAGE => {
                let AgentMessageArguments { handle, message } = serde_json::from_value(arguments)?;
                (handle, Operation::Submit(Submission::Message(message)))
            }
            AGENT_STOP | AGENT_CLOSE => {
                let AgentHandleArguments { handle } = serde_json::from_value(arguments)?;
                (
                    handle,
                    if tool == AGENT_STOP {
                        Operation::Stop
                    } else {
                        Operation::Close
                    },
                )
            }
            _ => return Err("an unregistered agent tool reached the callback host".into()),
        };
        let Some(number) = handle_number(&handle) else {
            return Ok(unknown_handle(&handle));
        };
        // The task owns the handle hold until an accepted operation settles.
        let hold = self.callers.operations.acquire((session, number)).await;
        if cancel.is_canceled() {
            return Ok(CallbackToolResult::expired());
        }
        let resolved = self.resolve(session, caller, number).await?;
        if cancel.is_canceled() {
            return Ok(CallbackToolResult::expired());
        }
        let Some(peer) = resolved else {
            return Ok(unknown_handle(&handle));
        };
        let label = peer.label();
        if peer.handle.close.is_some() {
            return Ok(match operation {
                Operation::Close => completed(format!("{label} was already closed.")),
                Operation::Submit(_) | Operation::Stop => closed_handle(&handle),
            });
        }
        let text = match operation {
            Operation::Stop | Operation::Close => {
                let reason = matches!(operation, Operation::Close)
                    .then_some(BridgeHandleCloseReason::CallerClosed);
                match self.stop(&peer, reason, Some(&cancel)).await? {
                    StopOutcome::Stopped => format!("Stopped {label}."),
                    StopOutcome::Idle => format!("Nothing stopped: {label} is not working."),
                    StopOutcome::Closed => format!("Closed {label}."),
                    StopOutcome::Canceled => return Ok(CallbackToolResult::expired()),
                }
            }
            Operation::Submit(Submission::Message(message)) if !peer.state.is_terminal() => {
                let item = match self
                    .queue()?
                    .steer_peer(
                        session,
                        peer.handle.bridged_agent_id,
                        peer.run_id,
                        message,
                        standing.bridge_scope,
                        cancel,
                    )
                    .await
                {
                    Ok(item) => item,
                    Err(error) if error.is_canceled() => return Ok(CallbackToolResult::expired()),
                    Err(error) if start_refused(&error) => {
                        return Ok(CallbackToolResult::Denied {
                            error: Some(error.to_string()),
                        });
                    }
                    Err(error) => return Err(error.into()),
                };
                drop(hold);
                if self.wait_for_delivery(session, item).await? {
                    format!("Delivered to {label} while it works.")
                } else {
                    format!("Queued for {label}; it takes the message at its next step.")
                }
            }
            Operation::Submit(submission) => {
                return self
                    .run(session, caller, submission, Some(peer), standing, cancel)
                    .await;
            }
        };
        Ok(completed(text))
    }

    async fn run(
        self: &Arc<Self>,
        session: SessionId,
        caller: RunId,
        submission: Submission,
        peer: Option<Peer>,
        standing: CallbackToolStanding,
        cancel: AppendCancellation,
    ) -> BridgeResult<CallbackToolResult> {
        let (name, content, mut task, is_message) = match submission {
            Submission::Task(request) => (
                request.agent,
                request.message,
                BridgeTask {
                    model: request.model,
                    effort: request.effort,
                    output_schema: request.output_schema,
                    after_run_id: None,
                },
                false,
            ),
            Submission::Message(message) => (None, message, BridgeTask::default(), true),
        };
        let destination = standing.bridge_target;
        let request = if let Some(peer) = &peer {
            AgentRunCreateRequest::Agent(LiveAgentRunCreateRequest {
                session_id: session,
                target_agent_id: peer.handle.bridged_agent_id,
                parent_run_id: Some(caller),
                config: None,
                content,
                client_idempotency_key: mint_client_key(),
            })
        } else {
            let Some(selected) = destination.as_deref() else {
                return Ok(CallbackToolResult::expired());
            };
            let provider = self
                .reads
                .read(ReadLength::Short, move |reader| {
                    Ok::<_, CallbackToolPortError>(
                        read_run_provider(reader, &caller)?
                            .ok_or("the caller is not bound")?
                            .provider,
                    )
                })
                .await?;
            if cancel.is_canceled() {
                return Ok(CallbackToolResult::expired());
            }
            let providers = self
                .providers
                .upgrade()
                .ok_or("the provider registry stopped")?;
            let pack = providers
                .session_packs
                .require_port()?
                .agents(session, provider)
                .await?;
            let agent = &selected.agent;
            if cancel.is_canceled()
                || name.as_deref() != Some(agent.name.as_str())
                || !pack.contains(agent)
            {
                return Ok(CallbackToolResult::expired());
            }
            AgentRunCreateRequest::Definition(DefinitionRunCreateRequest {
                session_id: session,
                target_definition_id: agent.definition_id,
                binding: Some(AgentBindingOverrides {
                    provider_name: Some(
                        ProviderToken::new(agent.provider.to_string())
                            .expect("a provider id fits a provider token"),
                    ),
                    model_id: task.model.take(),
                    effort: task.effort.take().map(Some),
                    ..AgentBindingOverrides::default()
                }),
                parent_run_id: Some(caller),
                config: None,
                content,
                client_idempotency_key: mint_client_key(),
            })
        };
        let before = self
            .log
            .read_follow_start(session, FollowStart::Newest)
            .await?;
        if cancel.is_canceled() {
            return Ok(CallbackToolResult::expired());
        }
        let queue = self.queue()?;
        let (register, registered) = oneshot::channel();
        // The queue's write admits the run. Its handle, registration and watcher
        // complete that same action even if the caller leaves before the receipt.
        let created = match queue
            .create_agent_run(
                request,
                AgentRunSender::Bridge {
                    task,
                    destination,
                    scope: standing.bridge_scope,
                    registered,
                    cancel,
                },
            )
            .await
        {
            Ok(created) => created,
            Err(error) if error.is_canceled() => return Ok(CallbackToolResult::expired()),
            Err(error) if start_refused(&error) => {
                return Ok(CallbackToolResult::Denied {
                    error: Some(format!("Not started: {error}")),
                });
            }
            Err(error) => return Err(error.into()),
        };
        let is_new = peer.is_none();
        let (stored, _minted_hold) = if let Some(peer) = peer {
            (peer.handle, None)
        } else {
            let agent = self.agent_id(session, created.run_id).await?;
            let number =
                mint_bridge_handle(&self.writer, session, agent, caller, &WireInstant::now())
                    .await?;
            let hold = self.callers.operations.acquire((session, number)).await;
            let stored = resolve_bridge_handle(&self.reads, session, number)
                .await?
                .ok_or("the new handle could not be read")?;
            (stored, Some(hold))
        };
        let peer = self
            .peer(session, caller, stored)
            .await?
            .ok_or("the admitted handle belongs to another conversation")?;
        let handle = format!("h-{}", peer.handle.number.get());
        // A handle becomes visible to agent_list as soon as its insert commits.
        if peer.handle.close.is_some() {
            return Ok(closed_handle(&handle));
        }
        let wait = format!("agent_wait {{\"handle\": \"{handle}\"}} for its answer.");
        let answer = if is_message {
            format!(
                "{} had finished; your message started a new turn in its conversation.",
                peer.label()
            )
        } else if is_new {
            format!(
                "Started {} · handle {handle}. It is working; call {wait}",
                peer.name
            )
        } else {
            format!(
                "Gave {} a new task in its same conversation. Call {wait}",
                peer.label()
            )
        };
        queue
            .admission()
            .keep_bridge(session, peer.handle.bridged_agent_id);
        register.send(()).map_err(|()| "the agent start stopped")?;
        if peer.run_id == created.run_id {
            self.watch(peer, before);
        }
        Ok(completed(answer))
    }

    async fn resolve(
        &self,
        session: SessionId,
        caller: RunId,
        number: SafeInt<1>,
    ) -> BridgeResult<Option<Peer>> {
        let Some(stored) = resolve_bridge_handle(&self.reads, session, number).await? else {
            return Ok(None);
        };
        self.peer(session, caller, stored).await
    }
}

fn handle_number(handle: &str) -> Option<SafeInt<1>> {
    SafeInt::new(handle.strip_prefix("h-")?.parse().ok()?)
}

/// A successful bridge reply carries its text and no session links.
pub(super) fn completed(text: String) -> CallbackToolResult {
    CallbackToolResult::Completed {
        output: Some(Value::String(text)),
        session_links: Vec::new(),
    }
}

fn failed(error: String) -> CallbackToolResult {
    CallbackToolResult::Failed { error: Some(error) }
}

fn unknown_handle(handle: &str) -> CallbackToolResult {
    failed(format!(
        "No agent with handle \"{handle}\" in this session. Call agent_list to see them."
    ))
}

fn closed_handle(handle: &str) -> CallbackToolResult {
    failed(format!(
        "{handle} is closed and its conversation has ended. Start the agent again with agent_run."
    ))
}

// A missing target and infrastructure failures are failed calls. Only a
// resolved target's own admission refusal is a denial.
fn start_refused(error: &QueueError) -> bool {
    if let QueueError::Refused(refusal) = error {
        return !matches!(
            refusal.code,
            RefusalCode::AgentDefinitionNotFound
                | RefusalCode::AgentDefinitionUnreadable
                | RefusalCode::AgentNotFound
                | RefusalCode::AgentRunNotFound
                | RefusalCode::AgentQueueItemPersistenceUnavailable
                | RefusalCode::AgentQueueItemRunChanged
                | RefusalCode::ProviderUnavailable
                | RefusalCode::SessionNotFound
        );
    }
    matches!(
        error,
        QueueError::Driver(DriverError::Refused(_))
            | QueueError::LostFolder(LostFolderError::Refused(_))
    )
}
