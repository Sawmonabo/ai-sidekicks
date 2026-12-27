//! The daemon's background calls shared with the driver that reports each tool result.
//! A call leaves the table once its row and its notification have both been handed over.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use futures::future::BoxFuture;
use jiff::Timestamp;
use sidekicks_contracts::event::declared_variants::{ToolActivityPayload, ToolCallEndCause};
use sidekicks_contracts::event::envelope::EventOccurredAt;
use sidekicks_contracts::event::version::EVENT_FIELD_MAX_LEN;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::provider::tool_call::ToolCallId;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_std::mutex_lock::lock;
use tokio::sync::watch;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::driver::session_messages::SessionWaitEnd;
use crate::hand_over::canonical_transcript::CanonicalToolResultOutcome;
use crate::port::held_tool_calls::HeldToolCall;
use crate::run::delivery::{InboundDelivery, LateAppendableRow};
use crate::tool_call_action::{tool_duration_ms, tool_word};

/// The daemon tool for reading a handle returned by another tool.
pub const OUTPUT: &str = "task_output";

/// The daemon tool for stopping a call that returned a handle.
pub const STOP: &str = "task_stop";

/// Calls retained by this daemon, including calls made by helpers.
#[derive(Default)]
pub struct BackgroundCalls(Mutex<HashMap<String, Entry>>);

enum Entry {
    Task(Task),
    Wait(Arc<ChildWait>),
}

struct Task {
    task: Arc<BackgroundCall>,
    claimed: bool,
    delivered: bool,
}

impl Entry {
    fn task(&self) -> Option<&Task> {
        match self {
            Self::Task(task) => Some(task),
            Self::Wait(_) => None,
        }
    }
}

struct ChildWait {
    run: RunId,
    ready: watch::Sender<Option<(String, SessionId, SessionWaitEnd)>>,
    ended: CancellationToken,
}

/// A child wake belongs to its exact run until taken or that run ends.
pub struct ChildWaitRegistration {
    owner: Arc<BackgroundCalls>,
    id: String,
    wait: Arc<ChildWait>,
}

impl ChildWaitRegistration {
    /// Finish without exposing a task handle or waking a different run.
    pub async fn deliver(&self, name: String, session: SessionId, end: SessionWaitEnd) {
        let _prior = self.wait.ready.send_replace(Some((name, session, end)));
        self.wait.ended.cancelled().await;
    }

    /// The original child ended or took the wake.
    pub fn ended(&self) -> CancellationToken {
        self.wait.ended.clone()
    }
}

impl Drop for ChildWaitRegistration {
    fn drop(&mut self) {
        self.wait.ended.cancel();
        let mut entries = lock(&self.owner.0);
        if matches!(entries.get(&self.id), Some(Entry::Wait(wait)) if Arc::ptr_eq(wait, &self.wait))
        {
            entries.remove(&self.id);
        }
    }
}

/// Persists a server task's stop before sending it to the server.
pub type RecordStop = Box<dyn Fn() -> BoxFuture<'static, Result<(), String>> + Send + Sync>;

/// The origin and cancellation signal of one inbound MCP call.
pub struct BackgroundStart {
    /// Stable id shared with a server receipt where one exists.
    pub id: String,
    /// Whether the server has given us a handle we can follow after a restart.
    pub survives_restart: bool,
    /// Session that owns this call.
    pub session_id: SessionId,
    /// The provider conversation selected before work began.
    pub conversation: SessionId,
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
    /// Present for a call with a durable receipt.
    pub record_stop: Option<RecordStop>,
}

/// One call that has returned its handle to the model.
pub struct BackgroundCall {
    /// The id the model uses with the task tools.
    pub id: String,
    /// The caller's session.
    pub session_id: SessionId,
    /// The provider conversation selected before work began.
    pub conversation: SessionId,
    /// The run that made the call, even if the answer comes after it ends.
    pub run_id: RunId,
    /// The terminal provider for a call without a hosted transcript.
    pub terminal: Option<ProviderId>,
    /// The provider's call id, matching the opening row.
    pub tool_call_id: ToolCallId,
    /// The server as the model called it, even when another server uses the same call id.
    pub server: String,
    tool: String,
    /// Display word from the actual tool called, independent of the server and wire id.
    pub tool_word: Option<FreeFormText<EVENT_FIELD_MAX_LEN>>,
    /// The start of the original foreground call.
    pub started: Instant,
    stop: CancellationToken,
    stopping: tokio::sync::Mutex<()>,
    /// Whether this call can be followed across daemon restarts.
    pub survives_restart: bool,
    /// Released when the calling agent takes the notification.
    pub notification_taken: CancellationToken,
    /// Released when a child ends before taking the notification.
    pub caller_ended: CancellationToken,
    /// Released when the tool row has been settled.
    pub reported: CancellationToken,
    child: bool,
    record_stop: Option<RecordStop>,
    outcome: watch::Sender<Option<Arc<BackgroundResult>>>,
}

/// What ended a call, including the body to keep on its tool row.
pub enum BackgroundResult {
    /// The tool answered.
    Completed(String),
    /// The tool reported an error.
    Failed(String),
    /// The task may have run, but the server could not confirm its outcome.
    Unknown(String),
    /// No result was produced.
    Stopped(ToolCallEndCause),
}

impl BackgroundCalls {
    /// Registers a call before returning its handle. A recovered call has no live start time
    /// and recovery already owns its closing row. A terminal has no transcript row to write.
    pub fn start(
        &self,
        call: BackgroundStart,
        terminal: Option<ProviderId>,
        started: Option<Instant>,
        child: bool,
    ) -> Arc<BackgroundCall> {
        let task = Arc::new(BackgroundCall {
            id: call.id,
            survives_restart: call.survives_restart,
            notification_taken: CancellationToken::new(),
            caller_ended: CancellationToken::new(),
            reported: CancellationToken::new(),
            session_id: call.session_id,
            conversation: call.conversation,
            run_id: call.run_id,
            terminal,
            tool_call_id: call.tool_call_id,
            server: call.server,
            tool_word: tool_word(&call.tool),
            tool: call.tool,
            started: started.unwrap_or_else(Instant::now),
            stop: call.stop,
            stopping: tokio::sync::Mutex::new(()),
            child,
            record_stop: call.record_stop,
            outcome: watch::Sender::new(None),
        });
        if task.terminal.is_some() {
            task.reported.cancel();
        }
        lock(&self.0).insert(
            task.id.clone(),
            Entry::Task(Task {
                task: Arc::clone(&task),
                claimed: task.terminal.is_some() || started.is_none(),
                delivered: false,
            }),
        );
        task
    }

    /// Looks up a model's handle in its own session.
    pub fn find(&self, session: SessionId, id: &str) -> Option<Arc<BackgroundCall>> {
        lock(&self.0)
            .get(id)
            .and_then(Entry::task)
            .filter(|entry| entry.task.session_id == session)
            .map(|entry| Arc::clone(&entry.task))
    }

    /// The background task behind one provider tool result, if the result is a handle.
    pub fn for_call(
        &self,
        run: RunId,
        call: &str,
        server: Option<&str>,
    ) -> Option<Arc<BackgroundCall>> {
        let mut entries = lock(&self.0);
        let mut matching = entries.values_mut().filter_map(|entry| match entry {
            Entry::Task(task)
                if !task.claimed
                    && task.task.run_id == run
                    && task.task.tool_call_id.as_str() == call
                    && server.is_none_or(|name| task.task.server == name) =>
            {
                Some(task)
            }
            Entry::Task(_) | Entry::Wait(_) => None,
        });
        let only = matching.next()?;
        if matching.next().is_some() {
            return None;
        }
        only.claimed = true;
        Some(Arc::clone(&only.task))
    }

    /// A child has no session queue to receive a result once it exits. A lead's calls continue.
    pub fn end_run(&self, run: RunId) {
        lock(&self.0).retain(|_, entry| {
            let Entry::Task(entry) = entry else {
                if let Entry::Wait(wait) = entry
                    && wait.run == run
                {
                    wait.ended.cancel();
                    return false;
                }
                return true;
            };
            let task = &entry.task;
            if task.run_id != run {
                return true;
            }
            if task.child && !entry.delivered {
                task.caller_ended.cancel();
                entry.delivered = true;
            }
            // A run interrupted before it echoed a handle can no longer claim that row.
            if !entry.claimed {
                entry.claimed = true;
                task.reported.cancel();
            }
            !entry.delivered || !task.reported.is_cancelled()
        });
    }

    /// A failed append leaves a durable task in flight for recovery. Local calls have
    /// no receipt to recover and release the driver on either outcome.
    pub fn finish_reporting(&self, id: &str, recorded: bool) {
        let mut entries = lock(&self.0);
        if let Some(Entry::Task(entry)) = entries.get_mut(id) {
            if !recorded && entry.task.record_stop.is_some() {
                return;
            }
            entry.task.reported.cancel();
            if entry.delivered {
                entries.remove(id);
            }
        }
    }

    /// Releases the notification after the caller's queue took it.
    pub fn delivered(&self, id: &str) {
        let mut entries = lock(&self.0);
        if let Some(Entry::Task(entry)) = entries.get_mut(id) {
            entry.delivered = true;
            if entry.task.reported.is_cancelled() {
                entries.remove(id);
            }
        }
    }

    /// Join the same last-chance hook as a background task, without issuing a task handle.
    pub fn wait_on_child(
        self: &Arc<Self>,
        run: RunId,
        id: String,
    ) -> Option<ChildWaitRegistration> {
        let id = format!("wait:{id}");
        let wait = Arc::new(ChildWait {
            run,
            ready: watch::Sender::new(None),
            ended: CancellationToken::new(),
        });
        let mut entries = lock(&self.0);
        let std::collections::hash_map::Entry::Vacant(entry) = entries.entry(id.clone()) else {
            return None;
        };
        entry.insert(Entry::Wait(Arc::clone(&wait)));
        Some(ChildWaitRegistration {
            owner: Arc::clone(self),
            id,
            wait,
        })
    }

    /// A child takes each answer once, as added context or at its last chance before finishing.
    pub async fn take_child_answers(
        &self,
        run: RunId,
        finishing: bool,
        render: fn(&str, SessionId, &SessionWaitEnd) -> String,
    ) -> String {
        loop {
            let waiting = {
                let mut entries = lock(&self.0);
                let mut answers = Vec::new();
                let mut waiting: Vec<BoxFuture<'static, ()>> = Vec::new();
                entries.retain(|_, entry| {
                    let entry = match entry {
                        Entry::Task(entry) => entry,
                        Entry::Wait(wait) => {
                            if wait.run != run {
                                return true;
                            }
                            if wait.ended.is_cancelled() {
                                return false;
                            }
                            if let Some((name, session, end)) = wait.ready.borrow().as_ref() {
                                answers.push(render(name, *session, end));
                                wait.ended.cancel();
                                return false;
                            }
                            if finishing {
                                let mut ready = wait.ready.subscribe();
                                let ended = wait.ended.clone();
                                waiting.push(Box::pin(async move {
                                    let _ = ended
                                        .run_until_cancelled(ready.wait_for(Option::is_some))
                                        .await;
                                }));
                            }
                            return true;
                        }
                    };
                    let task = &entry.task;
                    if task.run_id != run || !task.child || entry.delivered {
                        return true;
                    }
                    if let Some(outcome) = task.result() {
                        answers.push(outcome.text(&task.id, &task.label()));
                        entry.delivered = true;
                        task.notification_taken.cancel();
                        return !task.reported.is_cancelled();
                    }
                    if finishing {
                        let task = Arc::clone(task);
                        waiting.push(Box::pin(async move {
                            let _ = task.caller_ended.run_until_cancelled(task.wait()).await;
                        }));
                    }
                    true
                });
                if !answers.is_empty() || waiting.is_empty() {
                    return answers.join("\n\n");
                }
                waiting
            };
            // A server can refuse a stop. A retired route must still release its last hook.
            futures::future::select_all(waiting).await;
        }
    }
}

impl BackgroundCall {
    /// The server and tool as the model called them.
    pub fn label(&self) -> String {
        format!("{}/{}", self.server, self.tool)
    }

    /// Requests a stop, reporting a receipt failure before the cancellation can be lost.
    pub async fn request_stop(&self) -> Result<(), String> {
        // A second request after a refusal must not leave an unconsumed stop for recovery.
        let _guard = self.stopping.lock().await;
        if self.stop.is_cancelled() || self.result().is_some() {
            return Ok(());
        }
        if let Some(record) = &self.record_stop
            && let Err(error) = record().await
        {
            // The result can commit between the check above and the receipt write.
            if self.result().is_none() {
                return Err(error);
            }
            return Ok(());
        }
        self.stop.cancel();
        Ok(())
    }

    /// Waits for a local operation to be stopped, or its child run to end.
    pub async fn stopped(&self) {
        tokio::select! {
            () = self.stop.cancelled() => {},
            () = self.caller_ended.cancelled() => {},
        }
    }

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
            Self::Unknown(body) => {
                format!(
                    "{name} · {}\n{body}",
                    ToolCallEndCause::OUTCOME_UNKNOWN_WARNING
                )
            }
            Self::Stopped(ToolCallEndCause::Stopped) => format!("{name} stopped."),
            Self::Stopped(cause) => format!(
                "{name} · {}",
                CanonicalToolResultOutcome::NoResult(*cause).as_str()
            ),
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
            task_list: None,
            advisor: None,
            tool_word: held.heading.word.clone(),
            mcp_server_label: held.heading.server.clone(),
            tool_argument_summary: held.heading.parts.clone(),
            tool_call_id: Some(held.tool_call_id.clone()),
            task_id: Some(held.task_id.clone()),
            duration_ms: duration_ms.or_else(|| {
                let start = held
                    .invoked_at
                    .as_ref()
                    .and_then(EventOccurredAt::timestamp)?;
                tool_duration_ms(start, Timestamp::now())
            }),
            action: held.heading.late_action.clone(),
            omitted_patches: None,
            patch_output: None,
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
            Self::Unknown(body) => (
                LateAppendableRow::AgentToolCallFailed(
                    payload.into_failed(Some(ToolCallEndCause::OutcomeUnknown)),
                ),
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
