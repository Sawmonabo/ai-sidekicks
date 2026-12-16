//! The daemon's background calls shared with the driver that reports each tool result.
//! A call leaves the table once its row and its notification have both been handed over.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use sidekicks_contracts::event::declared_variants::{ToolActivityPayload, ToolCallEndCause};
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::provider::tool_call::ToolCallId;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_std::mutex_lock::lock;
use tokio::sync::watch;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::port::held_tool_calls::HeldToolCall;
use crate::run::delivery::{InboundDelivery, LateAppendableRow};

/// The daemon tool for reading a handle returned by another tool.
pub const OUTPUT: &str = "task_output";

/// The daemon tool for stopping a call that returned a handle.
pub const STOP: &str = "task_stop";

/// Calls retained by this daemon, including calls made by helpers.
#[derive(Default)]
pub struct BackgroundCalls(Mutex<HashMap<String, Entry>>);

struct Entry {
    task: Arc<BackgroundCall>,
    claimed: bool,
    delivered: bool,
}

/// The origin and cancellation signal of one inbound MCP call.
pub struct BackgroundStart {
    /// Stable id shared with a server receipt where one exists.
    pub id: String,
    /// Whether the server has given us a handle we can follow after a restart.
    pub survives_restart: bool,
    /// Session that owns this call.
    pub session_id: SessionId,
    /// The run that made the call.
    pub run_id: RunId,
    /// The call id its provider reports on the transcript.
    pub tool_call_id: ToolCallId,
    /// The server's name in the calling conversation.
    pub server: String,
    /// The tool called on the server.
    pub tool: String,
    /// Cancels the underlying operation.
    pub stop: CancellationToken,
}

/// One call that has returned its handle to the model.
pub struct BackgroundCall {
    /// The id the model uses with the task tools.
    pub id: String,
    /// The caller's session.
    pub session_id: SessionId,
    /// The run that made the call, even if the answer comes after it ends.
    pub run_id: RunId,
    /// The terminal provider for a call without a hosted transcript.
    pub terminal: Option<ProviderId>,
    /// The provider's call id, matching the opening row.
    pub tool_call_id: ToolCallId,
    /// The server and tool as the model called them.
    pub label: String,
    /// The start of the original foreground call.
    pub started: Instant,
    /// Signals that the client should stop the underlying operation.
    pub stop: CancellationToken,
    /// Whether this call can be followed across daemon restarts.
    pub survives_restart: bool,
    /// Released when the helper takes the notification, or when it exits.
    pub notification_taken: CancellationToken,
    /// Released when the tool row has been settled.
    pub reported: CancellationToken,
    helper: bool,
    outcome: watch::Sender<Option<Arc<BackgroundResult>>>,
}

/// What ended a call, including the body to keep on its tool row.
pub enum BackgroundResult {
    /// The tool answered.
    Completed(String),
    /// The tool reported an error.
    Failed(String),
    /// No result was produced.
    Stopped(ToolCallEndCause),
}

impl BackgroundCalls {
    /// Registers a call before returning its handle. A terminal has no transcript row to write.
    pub fn start(
        &self,
        call: BackgroundStart,
        terminal: Option<ProviderId>,
        started: Instant,
        helper: bool,
    ) -> Arc<BackgroundCall> {
        let task = Arc::new(BackgroundCall {
            id: call.id,
            survives_restart: call.survives_restart,
            notification_taken: CancellationToken::new(),
            reported: CancellationToken::new(),
            session_id: call.session_id,
            run_id: call.run_id,
            terminal,
            tool_call_id: call.tool_call_id,
            label: format!("{}/{}", call.server, call.tool),
            started,
            stop: call.stop,
            helper,
            outcome: watch::Sender::new(None),
        });
        if task.terminal.is_some() {
            task.reported.cancel();
        }
        lock(&self.0).insert(
            task.id.clone(),
            Entry {
                task: Arc::clone(&task),
                claimed: task.terminal.is_some(),
                delivered: false,
            },
        );
        task
    }

    /// Looks up a model's handle in its own session.
    pub fn find(&self, session: SessionId, id: &str) -> Option<Arc<BackgroundCall>> {
        lock(&self.0)
            .get(id)
            .filter(|entry| entry.task.session_id == session)
            .map(|entry| Arc::clone(&entry.task))
    }

    /// The background task behind one provider tool result, if the result is a handle.
    pub fn for_call(&self, run: RunId, call: &str) -> Option<Arc<BackgroundCall>> {
        lock(&self.0)
            .values_mut()
            .find(|entry| {
                !entry.claimed
                    && entry.task.run_id == run
                    && entry.task.tool_call_id.as_str() == call
            })
            .map(|entry| {
                entry.claimed = true;
                Arc::clone(&entry.task)
            })
    }

    /// A run interrupted before it echoed a handle can no longer claim that row.
    pub fn forget_unclaimed(&self, run: RunId) {
        lock(&self.0).retain(|_, entry| {
            if entry.task.run_id == run && !entry.claimed {
                entry.task.reported.cancel();
                return !entry.delivered;
            }
            true
        });
    }

    /// Releases the driver's hold once the final tool row has landed.
    pub fn reported(&self, id: &str) {
        let mut entries = lock(&self.0);
        if let Some(entry) = entries.get_mut(id) {
            entry.task.reported.cancel();
            if entry.delivered {
                entries.remove(id);
            }
        }
    }

    /// Releases the notification after the caller's queue took it.
    pub fn delivered(&self, id: &str) {
        let mut entries = lock(&self.0);
        if let Some(entry) = entries.get_mut(id) {
            entry.delivered = true;
            if entry.task.reported.is_cancelled() {
                entries.remove(id);
            }
        }
    }

    /// A helper takes each answer once, as added context or at its last chance before finishing.
    pub async fn take_helper_answers(&self, run: RunId, finishing: bool) -> String {
        loop {
            let waiting = {
                let mut entries = lock(&self.0);
                let mut answers = Vec::new();
                let mut waiting = Vec::new();
                entries.retain(|_, entry| {
                    let task = &entry.task;
                    if task.run_id != run || !task.helper || entry.delivered {
                        return true;
                    }
                    if let Some(outcome) = task.result() {
                        answers.push(outcome.text(&task.id, &task.label));
                        entry.delivered = true;
                        task.notification_taken.cancel();
                        return !task.reported.is_cancelled();
                    }
                    if finishing {
                        waiting.push(Arc::clone(task));
                    }
                    true
                });
                if !answers.is_empty() || waiting.is_empty() {
                    return answers.join("\n\n");
                }
                waiting
            };
            // Keep a finishing helper alive until at least one result can continue it.
            futures::future::select_all(waiting.iter().map(|task| Box::pin(task.wait()))).await;
        }
    }

    /// A helper whose route has ended cannot consume any more answers.
    pub fn end_helper(&self, run: RunId) {
        lock(&self.0).retain(|_, entry| {
            if entry.task.run_id != run || !entry.task.helper {
                return true;
            }
            entry.task.stop.cancel();
            entry.task.notification_taken.cancel();
            entry.delivered = true;
            entry.claimed && !entry.task.reported.is_cancelled()
        });
    }
}

impl BackgroundCall {
    /// Makes the result visible to the transcript and any number of waiting tool calls.
    pub fn finish(&self, outcome: BackgroundResult) -> Arc<BackgroundResult> {
        let outcome = Arc::new(outcome);
        self.outcome.send_replace(Some(Arc::clone(&outcome)));
        outcome
    }

    /// The current result, absent while running.
    pub fn result(&self) -> Option<Arc<BackgroundResult>> {
        self.outcome.borrow().clone()
    }

    /// Waits without polling for the task to end.
    pub async fn wait(&self) -> Arc<BackgroundResult> {
        let mut result = self.outcome.subscribe();
        result
            .wait_for(Option::is_some)
            .await
            .expect("the call holds the sender")
            .as_ref()
            .expect("the call has ended")
            .clone()
    }
}

impl BackgroundResult {
    /// The notification delivered to the model and read by the task output tool.
    pub fn text(&self, id: &str, label: &str) -> String {
        let name = format!("MCP task {id} ({label})");
        match self {
            Self::Completed(body) => format!("{name} completed.\n{body}"),
            Self::Failed(body) => format!("{name} failed.\n{body}"),
            Self::Stopped(_) => format!("{name} stopped."),
        }
    }

    /// Closes the original tool call even when the conversation has moved to a later run.
    pub fn close(
        &self,
        session_id: SessionId,
        held: &HeldToolCall,
        duration_ms: Option<SafeInt<0>>,
    ) -> InboundDelivery<'static> {
        let payload = ToolActivityPayload {
            session_id,
            run_id: held.run_id,
            tool_name: held.tool_name.clone(),
            tool_call_id: Some(held.tool_call_id.clone()),
            duration_ms,
            action: None,
            omitted_patches: None,
            source_epoch: None,
            source_position: None,
            content_length: None,
            content_encoding: None,
        };
        let (row, content) = match self {
            Self::Completed(body) => (
                LateAppendableRow::AgentToolCallCompleted(payload),
                Some(body.clone()),
            ),
            Self::Failed(body) => (
                LateAppendableRow::AgentToolCallFailed(payload.into_failed(None)),
                Some(body.clone()),
            ),
            Self::Stopped(cause) => (
                LateAppendableRow::AgentToolCallFailed(payload.into_failed(Some(*cause))),
                None,
            ),
        };
        InboundDelivery::AfterRunRow {
            binding_id: held.binding_id.clone(),
            row,
            content,
        }
    }
}
