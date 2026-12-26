//! The six agent tools the shared callback host adjudicates before dispatch.

use std::sync::Arc;

use serde_json::Value;
use sidekicks_agent::tools::bridge::{
    AgentHandleArguments, AgentMessageArguments, AgentRunArguments, AgentWaitArguments,
};
use sidekicks_contracts::agent::definition::binding::AgentBindingOverrides;
use sidekicks_contracts::orchestration::{
    AgentRunCreateRequest, DefinitionRunCreateRequest, LiveAgentRunCreateRequest,
};
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_provider::callback_tools::host::CallbackToolPortError;
use sidekicks_provider::driver::callback_tool::{CallbackToolInvocation, CallbackToolResult};
use sidekicks_provider::driver::native_helpers::{
    AGENT_CLOSE, AGENT_LIST, AGENT_MESSAGE, AGENT_RUN, AGENT_STOP, AGENT_WAIT,
};
use sidekicks_queue::service::AgentRunSender;
use sidekicks_session::interventions::mint_client_key;
use sidekicks_session::queue_store::BridgeTask;
use sidekicks_session::run::read::read_run_provider;
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::events::log_service::FollowStart;
use tokio::sync::oneshot;

use super::handles::{
    BridgeHandleCloseReason, list_open_bridge_handles, mint_bridge_handle, resolve_bridge_handle,
};
use super::wait::WaitDeadline;
use super::{AgentBridge, BridgeResult, Peer};

fn completed(text: String) -> CallbackToolResult {
    CallbackToolResult::Completed {
        output: Some(Value::String(text)),
        session_links: Vec::new(),
    }
}

fn failed(error: String) -> CallbackToolResult {
    CallbackToolResult::Failed { error: Some(error) }
}

impl AgentBridge {
    /// Answers a checked and approved call. Only a tool result carries an expected refusal.
    pub(crate) async fn execute(
        self: &Arc<Self>,
        mut call: CallbackToolInvocation,
    ) -> BridgeResult<CallbackToolResult> {
        let session = call.session_id;
        let arguments = Value::Object(std::mem::take(&mut call.arguments));
        let tool = call.tool_name.as_str();
        if tool == AGENT_LIST {
            let mut lines = Vec::new();
            for handle in list_open_bridge_handles(&self.reads, session).await? {
                let peer = self.peer(session, handle).await?;
                lines.push(format!(
                    "h-{} · {} · {}",
                    peer.handle.number.get(),
                    peer.name,
                    peer.status()
                ));
            }
            return Ok(completed(if lines.is_empty() {
                "No agent started with agent_run is open in this session.".into()
            } else {
                lines.join("\n")
            }));
        }
        let operation = match tool {
            AGENT_RUN => {
                let request: AgentRunArguments = serde_json::from_value(arguments)?;
                if request.agent.is_some() {
                    return self.run(&call, Submission::Task(request), None).await;
                }
                Operation::Submit(Submission::Task(request))
            }
            AGENT_WAIT => {
                let request: AgentWaitArguments = serde_json::from_value(arguments)?;
                Operation::Wait(request.handle, WaitDeadline::new(request.timeout_seconds))
            }
            AGENT_MESSAGE => {
                Operation::Submit(Submission::Message(serde_json::from_value(arguments)?))
            }
            AGENT_STOP => Operation::Stop(serde_json::from_value(arguments)?),
            AGENT_CLOSE => Operation::Close(serde_json::from_value(arguments)?),
            _ => return Err("an unregistered agent tool reached the callback host".into()),
        };
        let handle = operation.handle();
        let number = handle
            .strip_prefix("h-")
            .and_then(|digits| digits.parse::<u64>().ok())
            .and_then(SafeInt::<1>::new);
        // Read the handle under the same hold as its mutation so a close wins over later work.
        let Some(number) = number else {
            return Ok(unknown_handle(handle));
        };
        let key = (session, number);
        let (hold, _waiting) = if matches!(&operation, Operation::Wait(..)) {
            (None, self.begin_wait(key))
        } else {
            (Some(self.callers.operations.acquire(key).await), None)
        };
        let resolve = async {
            let Some(stored) = resolve_bridge_handle(&self.reads, session, number).await? else {
                return Ok(None);
            };
            Ok(Some(self.peer(session, stored).await?))
        };
        let peer = if let Operation::Wait(_, deadline) = &operation {
            deadline.read(self, resolve).await?
        } else {
            resolve.await?
        };
        let Some(peer) = peer else {
            return Ok(unknown_handle(handle));
        };
        let label = peer.label();
        if let Some(closed) = &peer.handle.close {
            return Ok(match operation {
                Operation::Close(_) => completed(format!("{label} was already closed.")),
                Operation::Wait(..)
                    if closed.reason == BridgeHandleCloseReason::CloseClockRanOut =>
                {
                    completed(super::close::timed_out(&label))
                }
                Operation::Submit(_) | Operation::Wait(..) | Operation::Stop(_) => {
                    closed_handle(handle)
                }
            });
        }
        if !matches!(&operation, Operation::Wait(..)) && call.acting_level().is_none() {
            return Ok(CallbackToolResult::expired());
        }
        let text = match operation {
            Operation::Wait(_, deadline) => self.wait(&peer, deadline).await?,
            Operation::Stop(_) => {
                if self.interrupt(&peer).await? {
                    format!("Stopped {label}.")
                } else {
                    format!("Nothing stopped: {label} is not working.")
                }
            }
            Operation::Close(_) => {
                self.close(&peer, BridgeHandleCloseReason::CallerClosed)
                    .await?;
                format!("Closed {label}.")
            }
            Operation::Submit(Submission::Message(request)) if !peer.state.is_terminal() => {
                let item = self
                    .queue()?
                    .steer_peer(
                        session,
                        peer.handle.bridged_agent_id,
                        peer.run_id,
                        request.message,
                    )
                    .await?;
                drop(hold);
                if self.wait_for_delivery(session, item).await? {
                    format!("Delivered to {label} while it works.")
                } else {
                    format!("Queued for {label}; it takes the message at its next step.")
                }
            }
            Operation::Submit(submission) => {
                return self.run(&call, submission, Some(peer)).await;
            }
        };
        Ok(completed(text))
    }

    async fn run(
        self: &Arc<Self>,
        call: &CallbackToolInvocation,
        submission: Submission,
        peer: Option<Peer>,
    ) -> BridgeResult<CallbackToolResult> {
        let session = call.session_id;
        let caller = call.run_id;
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
            Submission::Message(request) => (None, request.message, BridgeTask::default(), true),
        };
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
            let name = name.ok_or("agent_run needs an agent or a handle")?;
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
            let providers = self
                .providers
                .upgrade()
                .ok_or("the provider registry stopped")?;
            let pack = providers
                .session_packs
                .require_port()?
                .agents(session, provider)
                .await?;
            let Some(agent) = pack.into_iter().find(|agent| agent.name == name) else {
                return Ok(failed(format!(
                    "No agent named \"{name}\" runs on another provider. \
                     Use a name from the agent field's list."
                )));
            };
            AgentRunCreateRequest::Definition(DefinitionRunCreateRequest {
                session_id: session,
                target_definition_id: agent.definition_id,
                binding: Some(AgentBindingOverrides {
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
        let queue = self.queue()?;
        let (register, registered) = oneshot::channel();
        if call.acting_level().is_none() {
            return Ok(CallbackToolResult::expired());
        }
        let created = match queue
            .create_agent_run(request, AgentRunSender::Bridge(task, registered))
            .await
        {
            Ok(created) => created,
            Err(error) => return Ok(denied(&error)),
        };
        let is_new = peer.is_none();
        let (stored, _minted_hold) = if let Some(peer) = peer {
            (peer.handle, None)
        } else {
            let agent = self.agent_id(session, created.run_id).await?;
            let caller_agent = self.agent_id(session, caller).await?;
            let number = mint_bridge_handle(
                &self.writer,
                session,
                agent,
                caller_agent,
                &WireInstant::now(),
            )
            .await?;
            let hold = self.callers.operations.acquire((session, number)).await;
            let stored = resolve_bridge_handle(&self.reads, session, number)
                .await?
                .ok_or("the new handle could not be read")?;
            (stored, Some(hold))
        };
        let peer = self.peer(session, stored).await?;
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
}

enum Submission {
    Task(AgentRunArguments),
    Message(AgentMessageArguments),
}

enum Operation {
    Submit(Submission),
    Wait(String, WaitDeadline),
    Stop(AgentHandleArguments),
    Close(AgentHandleArguments),
}

impl Operation {
    fn handle(&self) -> &str {
        match self {
            Self::Submit(Submission::Task(task)) => task
                .handle
                .as_deref()
                .expect("a task without a name has a handle"),
            Self::Submit(Submission::Message(request)) => &request.handle,
            Self::Wait(handle, _) => handle,
            Self::Stop(request) | Self::Close(request) => &request.handle,
        }
    }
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

fn denied(error: &sidekicks_queue::error::QueueError) -> CallbackToolResult {
    CallbackToolResult::Denied {
        error: Some(format!("Not started: {error}")),
    }
}
