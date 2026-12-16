//! Completed tasks are read from their own tool rows. Restarted calls follow the same receipt
//! and use its id again when queuing a notification.

use std::error::Error;
use std::sync::Arc;

use sidekicks_contracts::event::envelope::HydratedSessionEventContent;
use sidekicks_contracts::event::session::SessionEvent;
use sidekicks_mcp::client::dispatch::agent::AgentCall;
use sidekicks_provider::callback_tools::tasks::BackgroundStart;
use sidekicks_provider::driver::callback_tool::CallbackToolInvocation;
use sidekicks_session::run::held_tool_calls::{read_held_tool_calls, read_task_end};
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::events::session::read::SessionEventReads;
use tokio::time::Instant;

use super::{
    AgentToolError, BackgroundTasks, ToolResult, mcp_result, record_delivery, same_agent, unknown,
};

impl BackgroundTasks {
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
        let damage = Arc::clone(&directory.read_damaged_from_sequence);
        directory
            .pool
            .read(ReadLength::Short, move |reader| {
                let reads = SessionEventReads::new(reader, damage.as_ref());
                let _snapshot = reads.snapshot()?;
                let (original, sequence) =
                    read_task_end(reader, session, &id, reads.read_bound(&session, None))?
                        .ok_or_else(|| unknown(&id))?;
                if !same_agent(reader, session, current, original)? {
                    return Err(unknown(&id));
                }
                let mut page = reads
                    .read_hydrated_rows(&session, sequence - 1, 1)
                    .map_err(AgentToolError::failed)?;
                let row = if let Some(unloaded) = page.oversized {
                    reads.load_body(unloaded).map_err(AgentToolError::failed)?
                } else {
                    page.events.pop().ok_or_else(|| unknown(&id))?
                };
                let status = match SessionEvent::from_envelope(&row.event)
                    .map_err(AgentToolError::failed)?
                {
                    SessionEvent::AgentToolCallCompleted(_) => "completed",
                    SessionEvent::AgentToolCallFailed(failed) if failed.end_cause.is_some() => {
                        "stopped"
                    }
                    SessionEvent::AgentToolCallFailed(_) => "failed",
                    _ => return Err(unknown(&id)),
                };
                let mut output = format!("MCP task {id} {status}.");
                if let HydratedSessionEventContent::Available { body, .. } = row.content {
                    output.push('\n');
                    output.push_str(&body);
                }
                Ok(output)
            })
            .await
    }

    /// Follows a server's existing task after a restart. A close may have landed before a crash
    /// interrupted notification, in which case only the notification remains.
    pub(super) async fn resume_mcp(&self, call: AgentCall) {
        let session = call.session_id;
        let run = call.run_id;
        let receipt = call.receipt;
        let id = receipt.command_id();
        let held = self
            .messages
            .directory
            .pool
            .read(ReadLength::Short, move |reader| {
                Ok::<_, AgentToolError>(read_held_tool_calls(reader, &session, None)?)
            })
            .await;
        let held = match held {
            Ok(calls) => calls
                .into_iter()
                .find(|call| call.run_id == run && call.task_id.as_str() == id),
            Err(error) => {
                tracing::error!(%error, task_id = id, "could not read a resumed call's tool row");
                return;
            }
        };
        let caller = match self.caller(session, run, None).await {
            Ok(caller) => caller,
            Err(error) => {
                tracing::error!(%error, task_id = id, "could not find the caller of a resumed task");
                return;
            }
        };
        let server = receipt.server_name().to_owned();
        let tool = receipt.tool_name().to_owned();
        let task = held.as_ref().map(|held| {
            let task = self.calls.start(
                BackgroundStart {
                    id: id.to_owned(),
                    session_id: session,
                    run_id: run,
                    tool_call_id: held.tool_call_id.clone(),
                    server: server.clone(),
                    tool: tool.clone(),
                    stop: call.stop,
                    survives_restart: true,
                },
                None,
                Instant::now(),
                caller.helper,
            );
            let _claimed = self.calls.for_call(run, held.tool_call_id.as_str());
            task
        });
        let outcome = mcp_result(call.work.await);
        let body = outcome.text(id, &format!("{server}/{tool}"));
        if let Some((task, held)) = task.zip(held) {
            let outcome = task.finish(outcome);
            let posted = async {
                self.dispatch
                    .require_port()?
                    .dispatch(outcome.close(session, &held, None))
                    .await?;
                Ok::<_, Box<dyn Error + Send + Sync>>(())
            }
            .await;
            self.calls.reported(id);
            if let Err(error) = posted {
                tracing::error!(%error, task_id = id, "could not close a resumed tool call");
            }
            if caller.helper {
                if self
                    .messages
                    .stop
                    .run_until_cancelled(task.notification_taken.cancelled())
                    .await
                    .is_some()
                {
                    record_delivery(&receipt).await;
                }
                return;
            }
            self.calls.delivered(id);
        }
        if !caller.helper && self.notify(session, (session, server), id, body).await {
            record_delivery(&receipt).await;
        }
    }
}
