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
use sidekicks_session::messaging::receipts::{self, TaskCaller};
use sidekicks_session::run::held_tool_calls::{read_held_task, read_task_end};
use sidekicks_session::run::read::RunStateReader;
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::events::session::read::{DamagedFromSequenceReader, SessionEventReads};
use tokio::sync::oneshot;

use super::{
    AgentToolError, BackgroundTasks, Caller, ToolResult, record_stop, same_agent, unknown,
};

// A disposable question has no MCP server receipt. Its copy id and original
// route remain authoritative even when a crash preceded the provider's echo.
fn question_digest(id: QueueItemId, session: SessionId, caller: &TaskCaller) -> ToolResult {
    crate::orchestration::session_messages::peers::digest(&(
        ask::DESCRIPTION.name,
        id,
        session,
        caller,
    ))
    .map_err(AgentToolError::failed)
}

fn question(
    reader: &rusqlite::Connection,
    session: SessionId,
    id: QueueItemId,
) -> ToolResult<Option<(TaskCaller, bool)>> {
    let Some(saved) = receipts::submission(reader, id)? else {
        return Ok(None);
    };
    let Some(caller) = saved.question else {
        return Ok(None);
    };
    if saved.source != session
        || saved.target != Some(session)
        || saved.digest != question_digest(id, session, &caller)?
    {
        return Err(unknown(&id.to_string()));
    }
    Ok(Some((caller, saved.admitted)))
}

fn question_result(
    reader: &rusqlite::Connection,
    damage: &DamagedFromSequenceReader,
    session: SessionId,
    id: &str,
    caller: &TaskCaller,
    admitted: bool,
) -> ToolResult {
    let label = format!("{DAEMON_TOOL_SERVER_NAME}/{}", ask::DESCRIPTION.name);
    let result = if caller.terminal.is_some() {
        if admitted {
            BackgroundResult::Unknown("The terminal result is no longer available.".into())
        } else {
            BackgroundResult::Stopped(ToolCallEndCause::DaemonRestart)
        }
    } else if let Some((run, tool, result)) = read_result(reader, damage, session, caller.run, id)?
    {
        if run != caller.run
            || (tool != ask::DESCRIPTION.name
                && tool
                    != compose_tool_server_tool_name(
                        DAEMON_TOOL_SERVER_NAME,
                        ask::DESCRIPTION.name,
                    ))
        {
            return Err(unknown(id));
        }
        result
    } else if damage(&session).is_some() || admitted {
        BackgroundResult::Unknown("The saved result could not be read.".into())
    } else {
        BackgroundResult::Stopped(ToolCallEndCause::DaemonRestart)
    };
    Ok(result.text(id, &label))
}

impl BackgroundTasks {
    /// Save the original caller before returning a local task handle.
    pub(super) async fn record_question(
        &self,
        task: &BackgroundStart,
        caller: &Caller,
    ) -> ToolResult<()> {
        let id = QueueItemId::new(&task.id).map_err(AgentToolError::failed)?;
        let original = TaskCaller {
            run: task.run_id,
            conversation: task.conversation,
            terminal: caller.terminal.clone(),
            child: caller.child,
        };
        let digest = question_digest(id, task.session_id, &original)?;
        let route = serde_json::to_string(&original).map_err(AgentToolError::failed)?;
        let session = task.session_id;
        let claim = receipts::claim(
            id,
            session,
            &digest,
            receipts::Destination::Question(&route),
        );
        // The host can drop its executor while the writer still owns the request.
        // Only a live handoff acknowledges the commit. A withdrawn caller drops
        // that acknowledgement, including after the writer sent its result.
        let (done, committed) = oneshot::channel();
        let (take, taken) = oneshot::channel();
        let tasks = self.clone();
        tokio::spawn(async move {
            let result = tasks.messages.writer.write(vec![claim]).await.map(drop);
            let saved = result.is_ok();
            let _caller = done.send(result);
            if saved
                && taken.await.is_err()
                && let Err(error) = tasks.retire_question(session, id).await
            {
                tracing::error!(%id, %error, "could not retire a withdrawn background question");
            }
        });
        committed
            .await
            .map_err(AgentToolError::failed)?
            .map_err(AgentToolError::failed)?;
        // No suspension between this acknowledgement and starting the worker.
        let _accepted = take.send(());
        Ok(())
    }

    /// A closed session cannot later inherit an unpaid notification.
    pub(super) async fn retire_question(
        &self,
        session: SessionId,
        id: QueueItemId,
    ) -> ToolResult<()> {
        self.messages
            .writer
            .write(vec![receipts::finish_question(session, id)])
            .await
            .map_err(AgentToolError::failed)?;
        Ok(())
    }

    /// Settle only the lead notifications owed before callback admission. No copy survives.
    pub(crate) async fn recover_questions(&self, pending: Vec<(SessionId, QueueItemId)>) {
        for (session, id) in pending {
            if self.messages.stop.is_cancelled() {
                return;
            }
            if let Err(error) = self.recover_question(session, id).await {
                tracing::error!(
                    error = &error as &(dyn Error + 'static),
                    task_id = %id,
                    "could not recover a background question"
                );
            }
        }
    }

    async fn recover_question(&self, session: SessionId, id: QueueItemId) -> ToolResult<()> {
        let directory = &self.messages.directory;
        let damage = Arc::clone(&directory.read_damaged_from_sequence);
        let pending = directory
            .pool
            .read(ReadLength::Short, move |reader| {
                let Some((caller, false)) = question(reader, session, id)? else {
                    return Ok::<_, AgentToolError>(None);
                };
                if caller.child
                    || caller.terminal.is_some()
                    || damage(&session).is_some()
                    || !RunStateReader::new(reader)
                        .read_run_parentage(&caller.run)?
                        .is_some_and(|row| row.session_id == session && row.parent_run_id.is_none())
                {
                    return Ok(None);
                }
                let body = question_result(
                    reader,
                    damage.as_ref(),
                    session,
                    &id.to_string(),
                    &caller,
                    false,
                )?;
                Ok(Some((caller, body)))
            })
            .await?;
        if let Some((caller, body)) = pending
            && !self
                .messages
                .queue_task_result(
                    session,
                    &caller,
                    id,
                    body,
                    receipts::finish_question(session, id),
                )
                .await
                .map_err(AgentToolError::failed)?
        {
            self.retire_question(session, id).await?;
        }
        Ok(())
    }

    /// Reads a finished task only for the conversation that received the handle.
    pub(super) async fn stored_output(
        &self,
        call: &CallbackToolInvocation,
        id: &str,
    ) -> ToolResult {
        let (session, current, id) = (call.session_id, call.run_id, id.to_owned());
        let terminal = call.terminal.as_ref().map(|caller| caller.provider.clone());
        let directory = &self.messages.directory;
        let owner = Arc::clone(directory);
        let damage = Arc::clone(&directory.read_damaged_from_sequence);
        directory
            .pool
            .read(ReadLength::Short, move |reader| {
                let saved = match QueueItemId::new(&id) {
                    Ok(key) if key.to_string() == id => question(reader, session, key)?,
                    _ => None,
                };
                if terminal.is_some() {
                    let Some((caller, admitted)) =
                        saved.filter(|(caller, _)| caller.terminal == terminal)
                    else {
                        return Err(unknown(&id));
                    };
                    return question_result(
                        reader,
                        damage.as_ref(),
                        session,
                        &id,
                        &caller,
                        admitted,
                    );
                }
                let Some(conversation) =
                    super::current_conversation(reader, &owner, session, current)?
                else {
                    return Err(unknown(&id));
                };
                if let Some((caller, _)) = &saved
                    && (caller.terminal.is_some()
                        || caller.conversation != conversation
                        || !same_agent(reader, session, current, caller.run)?)
                {
                    return Err(unknown(&id));
                }
                // A queued answer is the notification itself. Its result wins over a
                // synthetic restart close, including when the handle never echoed.
                if damage(&session).is_none()
                    && let Some((_, send)) = read_message_receipt(reader, session, &id)?
                    && let Some(SessionMessageKind::TaskResult { body }) = send.content
                    && send.sender_origin == SessionMessageOrigin::Hosted
                    && send.source_session_id == session.text().as_str()
                    && send.target_session_id == session
                    && !send.is_terminal_target
                    && send.receiver_conversation == Some(conversation)
                    && let Some(run) = send.run_id
                    && saved.as_ref().is_none_or(|(caller, _)| caller.run == run)
                    && same_agent(reader, session, current, run)?
                {
                    return Ok(body);
                }
                if let Some((caller, admitted)) = saved {
                    return question_result(
                        reader,
                        damage.as_ref(),
                        session,
                        &id,
                        &caller,
                        admitted,
                    );
                }
                let Some((run, _, result)) =
                    read_result(reader, damage.as_ref(), session, current, &id)?
                else {
                    return Err(unknown(&id));
                };
                let label =
                    AgentCallReceipt::read_background_label(reader, run, &id, conversation)?
                        .ok_or_else(|| unknown(&id))?;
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
