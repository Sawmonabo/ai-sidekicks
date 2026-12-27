//! The six agent tools the shared callback host adjudicates before dispatch.

use std::sync::Arc;

use serde_json::Value;
use sidekicks_agent::tools::bridge::{AgentHandleArguments, AgentRunArguments, AgentWaitArguments};
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::release_manifest::Sha256Hex;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_provider::callback_tools::host::CallbackToolPortError;
use sidekicks_provider::driver::callback_tool::{
    BridgeTarget, CallbackToolInvocation, CallbackToolResult, CallbackToolStanding,
};
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::native_helpers::{
    AGENT_CLOSE, AGENT_LIST, AGENT_MESSAGE, AGENT_RUN, AGENT_STOP, AGENT_WAIT,
};
use sidekicks_queue::error::QueueError;
use sidekicks_queue::service::{AgentRunStart, BridgeMessage, BridgeRecipient};
use sidekicks_session::interventions::mint_client_key;
use sidekicks_session::queue_store::BridgeTask;
use sidekicks_session::run::read::read_run_provider;
use sidekicks_std::bounded_wait::wait_within;
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::events::log_service::admission::AppendCancellation;
use sidekicks_workspace::lost_folder::LostFolderError;
use tokio::time::Instant;

use super::close::StopOutcome;
use super::handles::{list_open_bridge_handles, opened_handle, resolve_bridge_handle};
use super::wait::WaitDeadline;
use super::{AgentBridge, BridgeResult, Peer};
use crate::agent_tools::{AgentToolError, settle_action};

mod participants;

struct AuthorizedCall {
    session: SessionId,
    caller: RunId,
    standing: CallbackToolStanding,
    request_digest: Option<Sha256Hex>,
    cancel: AppendCancellation,
}

enum Operation {
    Submit(AgentRunArguments),
    Stop,
    Close,
}

impl AgentBridge {
    /// Answers a checked and approved call. Only a tool result carries an expected refusal.
    pub(crate) async fn execute(
        self: &Arc<Self>,
        mut call: CallbackToolInvocation,
    ) -> BridgeResult<CallbackToolResult> {
        let entered = Instant::now();
        let Some(standing) = call.standing.as_ref() else {
            return Ok(CallbackToolResult::expired());
        };
        if call.terminal.is_some() || !standing.is_current() {
            return Ok(CallbackToolResult::expired());
        }
        let session = call.session_id;
        let caller = call.run_id;
        let tool = call.tool_name.as_str();
        if tool == AGENT_LIST {
            let mut lines = Vec::new();
            let mut recipients = Vec::new();
            for handle in list_open_bridge_handles(&self.reads, session).await? {
                if !standing.is_current() {
                    return Ok(CallbackToolResult::expired());
                }
                let agent = handle.bridged_agent_id;
                let Some(peer) = self.peer(session, caller, handle).await? else {
                    recipients.push(agent);
                    continue;
                };
                lines.push(format!(
                    "h-{} · {} · {}",
                    peer.handle.number.get(),
                    peer.name,
                    Peer::status(peer.state)
                ));
            }
            if standing.can_message_agents {
                lines.extend(
                    self.participants(session, caller, recipients, standing)
                        .await?,
                );
            }
            if !standing.is_current() {
                return Ok(CallbackToolResult::expired());
            }
            return Ok(completed(if lines.is_empty() {
                "No open subagents or available recipients.".into()
            } else {
                lines.join("\n")
            }));
        }
        if tool == AGENT_WAIT {
            let request: AgentWaitArguments =
                serde_json::from_value(Value::Object(call.arguments))?;
            let Some(number) = handle_number(&request.handle) else {
                return Ok(unknown_handle(&request.handle));
            };
            let deadline = WaitDeadline::from_entry(entered, request.timeout_seconds);
            let resolved = deadline
                .read(self, self.resolve(session, caller, number))
                .await?;
            if !standing.is_current() {
                return Ok(CallbackToolResult::expired());
            }
            let Some(peer) = resolved else {
                return Ok(unknown_handle(&request.handle));
            };
            if peer.handle.close.is_some() {
                return Ok(closed_handle(&request.handle));
            }
            return self.wait(&peer, deadline, standing).await;
        }
        if call.acting_level().is_none() {
            return Ok(CallbackToolResult::expired());
        }
        let request_digest = match &standing.bridge_target {
            Some(BridgeTarget::Receipt(run)) => {
                let opened = opened_handle(&self.reads, session, *run).await?;
                let peer = self.peer(session, caller, opened).await?;
                let Some(peer) = peer.filter(|_| standing.is_current()) else {
                    return Ok(CallbackToolResult::expired());
                };
                return Ok(run_answer(&peer, true));
            }
            Some(BridgeTarget::New(selected)) => selected.request_digest.clone(),
            None => standing
                .native_request_key
                .as_ref()
                .map(|_| call.bridge_digest(None))
                .transpose()?,
        };
        let arguments = Value::Object(std::mem::take(&mut call.arguments));
        let bounded = tool == AGENT_MESSAGE;
        let deadline = WaitDeadline::from_entry(entered, None);
        let standing = standing.clone();
        let tool = call.tool_name.clone();
        let bridge = Arc::clone(self);
        let action = settle_action(&call, move |cancel| async move {
            let grant = AuthorizedCall {
                session,
                caller,
                standing,
                request_digest,
                cancel,
            };
            bridge
                .act(tool.as_str(), arguments, grant, deadline)
                .await
                .map_err(AgentToolError::Failed)
        });
        // A timed-out steer can already be in the writer. Stop waiting for the receipt.
        // settle_action withdraws unissued work and settles an accepted write on its own.
        let action = if bounded {
            let Some(answer) = wait_within(
                std::pin::pin!(action),
                deadline.remaining(),
                Some(&self.stop),
            )
            .await
            else {
                return Ok(failed(
                    "Message delivery is unconfirmed. Do not send the same message again."
                        .to_owned(),
                ));
            };
            answer
        } else {
            action.await
        };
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
        &self,
        tool: &str,
        arguments: Value,
        grant: AuthorizedCall,
        deadline: WaitDeadline,
    ) -> BridgeResult<CallbackToolResult> {
        let AuthorizedCall {
            session,
            caller,
            ref cancel,
            ..
        } = grant;
        let (handle, operation) = match tool {
            AGENT_RUN => {
                let mut request: AgentRunArguments = serde_json::from_value(arguments)?;
                let Some(handle) = request.handle.take() else {
                    return self.run(request, None, grant).await;
                };
                (handle, Operation::Submit(request))
            }
            AGENT_MESSAGE => {
                return self
                    .message(serde_json::from_value(arguments)?, grant, deadline)
                    .await;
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
        let _hold = self.operations.acquire((session, number)).await;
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
                match self
                    .stop(&peer, matches!(operation, Operation::Close), cancel)
                    .await?
                {
                    StopOutcome::Stopped => format!("Stopped {label}."),
                    StopOutcome::Idle => format!("Nothing stopped: {label} is not working."),
                    StopOutcome::Closed => format!("Closed {label}."),
                    StopOutcome::Canceled => return Ok(CallbackToolResult::expired()),
                }
            }
            Operation::Submit(submission) => {
                return self.run(submission, Some(peer), grant).await;
            }
        };
        Ok(completed(text))
    }

    async fn run(
        &self,
        request: AgentRunArguments,
        peer: Option<Peer>,
        grant: AuthorizedCall,
    ) -> BridgeResult<CallbackToolResult> {
        let AuthorizedCall {
            session,
            caller,
            standing,
            request_digest,
            cancel,
        } = grant;
        let (name, provider, content, task) = (
            request.agent,
            request.provider,
            request.message,
            BridgeTask {
                // A new target's choices are already in the approved binding.
                model: request.model.filter(|_| peer.is_some()),
                effort: request.effort.filter(|_| peer.is_some()),
                output_schema: request.output_schema,
                grant: None,
                after_run_id: None,
            },
        );
        let key = standing.native_request_key.unwrap_or_else(mint_client_key);
        let recipient = if let Some(peer) = &peer {
            BridgeRecipient::Open(peer.handle.bridged_agent_id)
        } else {
            let Some(BridgeTarget::New(selected)) = standing.bridge_target else {
                return Ok(CallbackToolResult::expired());
            };
            let caller_provider = self
                .reads
                .read(ReadLength::Short, move |reader| {
                    Ok::<_, CallbackToolPortError>(
                        read_run_provider(reader, &caller)?
                            .ok_or("the caller is not bound")?
                            .provider,
                    )
                })
                .await?;
            let destination = &selected.resolved.binding.provider_name;
            if cancel.is_canceled() || &caller_provider == destination {
                return Ok(CallbackToolResult::expired());
            }
            let providers = self
                .providers
                .upgrade()
                .ok_or("the provider registry stopped")?;
            if let Some(agent) = selected.choice.saved() {
                let pack = providers
                    .session_packs
                    .require_port()?
                    .agents(session, caller_provider)
                    .await?;
                if cancel.is_canceled()
                    || name.as_deref() != Some(agent.name.as_str())
                    || &agent.provider != destination
                    || !pack.contains(agent)
                {
                    return Ok(CallbackToolResult::expired());
                }
            } else if provider.as_ref() != Some(destination)
                || providers.descriptor(destination).is_err()
            {
                return Ok(CallbackToolResult::expired());
            }
            BridgeRecipient::New(selected)
        };
        let queue = self.queue()?;
        // Admission records the handle with the run, even if the caller misses the reply.
        let created = match queue
            .create_agent_run(AgentRunStart::Bridge {
                session_id: session,
                caller,
                recipient,
                message: BridgeMessage {
                    content,
                    key,
                    request_digest,
                },
                task,
                scope: standing.bridge_scope,
                cancel,
            })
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
        let stored = match peer {
            Some(peer) => peer.handle,
            None => opened_handle(&self.reads, session, created.run_id).await?,
        };
        let peer = self
            .peer(session, caller, stored)
            .await?
            .ok_or("the admitted handle belongs to another conversation")?;
        Ok(run_answer(&peer, is_new))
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

fn run_answer(peer: &Peer, is_new: bool) -> CallbackToolResult {
    let handle = format!("h-{}", peer.handle.number.get());
    // A handle becomes visible to agent_list as soon as its insert commits.
    if peer.handle.close.is_some() {
        return closed_handle(&handle);
    }
    let wait = format!("agent_wait {{\"handle\": \"{handle}\"}} for its answer.");
    let answer = if is_new {
        format!("Started {} · handle {handle}. Call {wait}", peer.name)
    } else {
        format!(
            "Gave {} a new task in its same conversation. Call {wait}",
            peer.label()
        )
    };
    completed(answer)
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
