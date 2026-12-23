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
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::id::SessionId;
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

use super::handles::{
    BridgeHandleCloseReason, list_open_bridge_handles, mint_bridge_handle, resolve_bridge_handle,
};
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
        call: CallbackToolInvocation,
    ) -> BridgeResult<CallbackToolResult> {
        let session = call.session_id;
        let caller = call.run_id;
        let arguments = Value::Object(call.arguments);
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
                    return self.run(session, caller, request, None).await;
                }
                Operation::Task(request)
            }
            AGENT_WAIT => Operation::Wait(serde_json::from_value(arguments)?),
            AGENT_MESSAGE => Operation::Message(serde_json::from_value(arguments)?),
            AGENT_STOP => Operation::Stop(serde_json::from_value(arguments)?),
            AGENT_CLOSE => Operation::Close(serde_json::from_value(arguments)?),
            _ => return Err("an unregistered agent tool reached the callback host".into()),
        };
        let handle = operation.handle();
        let number = handle
            .strip_prefix("h-")
            .and_then(|digits| digits.parse::<u64>().ok())
            .and_then(SafeInt::<1>::new);
        let stored = match number {
            Some(number) => resolve_bridge_handle(&self.reads, session, number).await?,
            None => None,
        };
        let Some(stored) = stored else {
            return Ok(failed(format!(
                "No agent with handle \"{handle}\" in this session. Call agent_list to see them."
            )));
        };
        let peer = self.peer(session, stored).await?;
        let label = peer.label();
        if let Some(closed) = &peer.handle.close {
            return Ok(match operation {
                Operation::Close(_) => completed(format!("{label} was already closed.")),
                Operation::Wait(_)
                    if closed.reason == BridgeHandleCloseReason::CloseClockRanOut =>
                {
                    completed(super::close::timed_out(&label))
                }
                Operation::Task(_)
                | Operation::Message(_)
                | Operation::Wait(_)
                | Operation::Stop(_) => failed(format!(
                    "{handle} is closed and its conversation has ended. \
                     Start the agent again with agent_run."
                )),
            });
        }
        let text = match operation {
            Operation::Task(request) => {
                return self.run(session, caller, request, Some(peer)).await;
            }
            Operation::Wait(request) => self.wait(&peer, request.timeout_seconds).await?,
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
            Operation::Message(request) => {
                if peer.state.is_terminal() {
                    let request = AgentRunCreateRequest::Agent(LiveAgentRunCreateRequest {
                        session_id: session,
                        target_agent_id: peer.handle.bridged_agent_id,
                        parent_run_id: Some(caller),
                        config: None,
                        content: request.message,
                        client_idempotency_key: mint_client_key(),
                    });
                    let before = self
                        .log
                        .read_follow_start(session, FollowStart::Newest)
                        .await?;
                    if let Err(error) = self
                        .queue()?
                        .create_agent_run(request, AgentRunSender::Bridge(BridgeTask::default()))
                        .await
                    {
                        return Ok(denied(&error));
                    }
                    let next = self.peer(session, peer.handle).await?;
                    self.watch(next, before);
                    format!(
                        "{label} had finished; your message started a new turn in its conversation."
                    )
                } else {
                    let item = self
                        .queue()?
                        .steer_peer(
                            session,
                            peer.handle.bridged_agent_id,
                            peer.run_id,
                            request.message,
                        )
                        .await?;
                    if self.wait_for_delivery(session, item).await? {
                        format!("Delivered to {label} while it works.")
                    } else {
                        format!("Queued for {label}; it takes the message at its next step.")
                    }
                }
            }
        };
        Ok(completed(text))
    }

    async fn run(
        self: &Arc<Self>,
        session: SessionId,
        caller: RunId,
        mut arguments: AgentRunArguments,
        peer: Option<Peer>,
    ) -> BridgeResult<CallbackToolResult> {
        let request = if let Some(peer) = &peer {
            AgentRunCreateRequest::Agent(LiveAgentRunCreateRequest {
                session_id: session,
                target_agent_id: peer.handle.bridged_agent_id,
                parent_run_id: Some(caller),
                config: None,
                content: arguments.message,
                client_idempotency_key: mint_client_key(),
            })
        } else {
            let name = arguments
                .agent
                .as_deref()
                .ok_or("agent_run needs an agent or a handle")?;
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
                    "No agent named \"{name}\" runs on another provider. Use a name from the agent field's list."
                )));
            };
            AgentRunCreateRequest::Definition(DefinitionRunCreateRequest {
                session_id: session,
                target_definition_id: agent.definition_id,
                binding: Some(AgentBindingOverrides {
                    model_id: arguments.model.take(),
                    effort: arguments.effort.take().map(Some),
                    ..AgentBindingOverrides::default()
                }),
                parent_run_id: Some(caller),
                config: None,
                content: arguments.message,
                client_idempotency_key: mint_client_key(),
            })
        };
        let task = BridgeTask {
            model: arguments.model,
            effort: arguments.effort,
            output_schema: arguments.output_schema,
            after_run_id: None,
        };
        let before = self
            .log
            .read_follow_start(session, FollowStart::Newest)
            .await?;
        let created = match self
            .queue()?
            .create_agent_run(request, AgentRunSender::Bridge(task))
            .await
        {
            Ok(created) => created,
            Err(error) => return Ok(denied(&error)),
        };
        let is_new = peer.is_none();
        let stored = if let Some(peer) = peer {
            peer.handle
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
            resolve_bridge_handle(&self.reads, session, number)
                .await?
                .ok_or("the new handle could not be read")?
        };
        let peer = self.peer(session, stored).await?;
        let handle = format!("h-{}", peer.handle.number.get());
        let wait = format!("agent_wait {{\"handle\": \"{handle}\"}} for its answer.");
        let answer = if is_new {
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
        self.watch(peer, before);
        Ok(completed(answer))
    }
}

enum Operation {
    Task(AgentRunArguments),
    Message(AgentMessageArguments),
    Wait(AgentWaitArguments),
    Stop(AgentHandleArguments),
    Close(AgentHandleArguments),
}

impl Operation {
    fn handle(&self) -> &str {
        match self {
            Self::Task(task) => task
                .handle
                .as_deref()
                .expect("a task without a name has a handle"),
            Self::Message(request) => &request.handle,
            Self::Wait(request) => &request.handle,
            Self::Stop(request) | Self::Close(request) => &request.handle,
        }
    }
}

fn denied(error: &sidekicks_queue::error::QueueError) -> CallbackToolResult {
    CallbackToolResult::Denied {
        error: Some(format!("Not started: {error}")),
    }
}
