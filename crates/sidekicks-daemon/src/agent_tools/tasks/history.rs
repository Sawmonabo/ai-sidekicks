//! Read a recorded result on its original tool row, including when a crash left only its
//! notification outstanding. A task with no recorded result resumes on its existing receipt.

use std::error::Error;
use std::sync::Arc;

use sidekicks_agent::tools::session::ask;
use sidekicks_contracts::event::declared_variants::ToolCallEndCause;
use sidekicks_contracts::event::envelope::HydratedSessionEventContent;
use sidekicks_contracts::event::session::SessionEvent;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::queue::QueueItemId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::messaging::{SessionMessageKind, SessionMessageOrigin};
use sidekicks_mcp::client::dispatch::agent::{AgentCall, AgentCallReceipt};
use sidekicks_provider::callback_tools::tasks::{BackgroundResult, BackgroundStart};
use sidekicks_provider::driver::callback_tool::CallbackToolInvocation;
use sidekicks_provider::mcp::tool_name::compose_tool_server_tool_name;
use sidekicks_provider::tool_server_name::DAEMON_TOOL_SERVER_NAME;
use sidekicks_session::messaging::paused_queue::read_message_receipt;
use sidekicks_session::messaging::receipts;
use sidekicks_session::run::held_tool_calls::{read_held_task, read_task_end};
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::events::session::read::{DamagedFromSequenceReader, SessionEventReads};

use super::{AgentToolError, BackgroundTasks, ToolResult, record_stop, same_agent, unknown};

// A local question has no MCP command receipt. Its own handle must still identify
// the original caller after a rebind, even for children that never queue a notification.
fn question_digest(session: SessionId, run: RunId, conversation: SessionId) -> ToolResult {
    crate::orchestration::session_messages::peers::digest(&(
        ask::DESCRIPTION.name,
        session,
        run,
        conversation,
    ))
    .map_err(AgentToolError::failed)
}

impl BackgroundTasks {
    /// Save the original caller before returning a local task handle.
    pub(super) async fn record_question(&self, task: &BackgroundStart) -> ToolResult<()> {
        let id = QueueItemId::new(&task.id).map_err(AgentToolError::failed)?;
        let digest = question_digest(task.session_id, task.run_id, task.conversation)?;
        self.messages
            .writer
            .write(vec![receipts::claim(
                id,
                task.session_id,
                &digest,
                receipts::Destination::Send(task.session_id),
            )])
            .await
            .map_err(AgentToolError::failed)?;
        Ok(())
    }

    /// Reads a finished task only for the conversation that received the handle.
    pub(super) async fn stored_output(
        &self,
        call: &CallbackToolInvocation,
        id: &str,
    ) -> ToolResult {
        if call.terminal.is_some() {
            return Err(unknown(id));
        }
        let (session, current, id) = (call.session_id, call.run_id, id.to_owned());
        let directory = &self.messages.directory;
        let owner = Arc::clone(directory);
        let damage = Arc::clone(&directory.read_damaged_from_sequence);
        directory
            .pool
            .read(ReadLength::Short, move |reader| {
                let Some(conversation) =
                    super::current_conversation(reader, &owner, session, current)?
                else {
                    return Err(unknown(&id));
                };
                let Some((run, tool, result)) =
                    read_result(reader, damage.as_ref(), session, current, &id)?
                else {
                    // An interrupted turn may never have echoed its handle to the transcript.
                    if damage(&session).is_none()
                        && let Some((_, send)) = read_message_receipt(reader, session, &id)?
                        && let Some(SessionMessageKind::TaskResult { body }) = send.content
                        && send.sender_origin == SessionMessageOrigin::Hosted
                        && send.source_session_id == session.text().as_str()
                        && send.target_session_id == session
                        && !send.is_terminal_target
                        && send.receiver_conversation == Some(conversation)
                        && let Some(run) = send.run_id
                        && same_agent(reader, session, current, run)?
                    {
                        return Ok(body);
                    }
                    return Err(unknown(&id));
                };
                let label = if let Some(label) =
                    AgentCallReceipt::read_background_label(reader, run, &id, conversation)?
                {
                    label
                } else if (tool == ask::DESCRIPTION.name
                    || tool
                        == compose_tool_server_tool_name(
                            DAEMON_TOOL_SERVER_NAME,
                            ask::DESCRIPTION.name,
                        ))
                    && let Ok(key) = QueueItemId::new(&id)
                    && let Some(saved) = receipts::submission(reader, key)?
                    && saved.source == session
                    && saved.target == Some(session)
                    && saved.admitted
                    && saved.digest == question_digest(session, run, conversation)?
                {
                    format!("{DAEMON_TOOL_SERVER_NAME}/{}", ask::DESCRIPTION.name)
                } else {
                    return Err(unknown(&id));
                };
                Ok(result.text(&id, &label))
            })
            .await
    }

    /// Rebind a receipt to its own run even when its transcript row has already closed.
    pub(super) async fn resume_mcp(&self, call: AgentCall) {
        let session = call.session_id;
        let run = call.run_id;
        let receipt = call.receipt;
        let id = receipt.command_id();
        let caller = match self.caller(session, run, None).await {
            Ok(caller) => caller,
            Err(error) => {
                tracing::error!(
                    error = &error as &(dyn Error + 'static),
                    task_id = id,
                    "could not find the caller of a resumed task"
                );
                return;
            }
        };
        let directory = &self.messages.directory;
        let damage = Arc::clone(&directory.read_damaged_from_sequence);
        let key = id.to_owned();
        let follows = receipt.can_resume();
        let prior = directory
            .pool
            .read(ReadLength::Short, move |reader| {
                let held = read_held_task(reader, &session, &key)?.filter(|row| row.run_id == run);
                // The server can accept a durable task after the initial handle was returned.
                let recorded = if held.as_ref().is_some_and(|row| {
                    row.end_cause.is_none()
                        || (row.end_cause == Some(ToolCallEndCause::DaemonRestart) && follows)
                }) {
                    None
                } else {
                    read_result(reader, damage.as_ref(), session, run, &key)?
                        .map(|(_, _, result)| result)
                };
                Ok::<_, AgentToolError>((held, recorded))
            })
            .await;
        let (held, recorded) = match prior {
            Ok(result) => result,
            Err(error) => {
                tracing::error!(
                    error = &error as &(dyn Error + 'static),
                    task_id = id,
                    "could not read a resumed call's tool row"
                );
                return;
            }
        };
        let task = self.calls.start(
            BackgroundStart {
                conversation: receipt
                    .original_conversation()
                    .expect("a resumed task has a recorded destination"),
                id: id.to_owned(),
                session_id: session,
                run_id: run,
                tool_call_id: call.tool_call_id,
                server: receipt.server_name().to_owned(),
                tool: receipt.tool_name().to_owned(),
                stop: call.stop,
                record_stop: Some(record_stop(&receipt)),
                survives_restart: follows,
            },
            None,
            None,
            caller.child,
        );
        self.reconcile_run(&task).await;
        let mut closing = held;
        let outcome = if let Some(recorded) = recorded {
            closing = None;
            receipt.restore_result(&recorded);
            recorded
        } else if follows {
            self.follow(
                &task,
                async { receipt.background_result(call.work.await) },
                true,
            )
            .await
        } else {
            BackgroundResult::Stopped(ToolCallEndCause::DaemonRestart)
        };
        if self.messages.stop.is_cancelled() {
            return;
        }
        let outcome = task.finish(outcome);
        if let Some(held) = closing {
            let posted = async {
                self.dispatch
                    .require_port()?
                    .dispatch(outcome.close(session, &held, None))
                    .await?;
                Ok::<_, Box<dyn Error + Send + Sync>>(())
            }
            .await;
            if let Err(error) = posted {
                tracing::error!(
                    error = error.as_ref() as &(dyn Error + 'static),
                    task_id = id,
                    "could not close a resumed tool call"
                );
                return;
            }
        }
        self.calls.finish_reporting(id, true);
        self.deliver(&task, &outcome, caller.child, Some(&receipt))
            .await;
    }
}

fn read_result(
    reader: &rusqlite::Connection,
    damage: &DamagedFromSequenceReader,
    session: SessionId,
    current: RunId,
    id: &str,
) -> ToolResult<Option<(RunId, String, BackgroundResult)>> {
    let reads = SessionEventReads::new(reader, damage);
    let _snapshot = reads.snapshot()?;
    let Some((original, sequence)) =
        read_task_end(reader, session, id, reads.read_bound(&session, None))?
    else {
        return Ok(None);
    };
    if !same_agent(reader, session, current, original)? {
        return Err(unknown(id));
    }
    let mut page = reads
        .read_hydrated_rows(&session, sequence - 1, 1)
        .map_err(AgentToolError::failed)?;
    let row = if let Some(unloaded) = page.oversized {
        reads.load_body(unloaded).map_err(AgentToolError::failed)?
    } else {
        page.events.pop().ok_or_else(|| unknown(id))?
    };
    let body = match row.content {
        HydratedSessionEventContent::Available { body, .. } => body,
        HydratedSessionEventContent::Unavailable { .. } => String::new(),
    };
    let event = SessionEvent::from_envelope(&row.event).map_err(AgentToolError::failed)?;
    let (tool, result) = if let SessionEvent::AgentToolCallCompleted(done) = event {
        (done.tool_name, BackgroundResult::Completed(body))
    } else if let SessionEvent::AgentToolCallFailed(failed) = event {
        let result = match failed.end_cause {
            Some(ToolCallEndCause::OutcomeUnknown) => BackgroundResult::Unknown(body),
            Some(cause) => BackgroundResult::Stopped(cause),
            None => BackgroundResult::Failed(body),
        };
        (failed.tool_name, result)
    } else {
        return Err(unknown(id));
    };
    Ok(Some((original, tool.into_string(), result)))
}
