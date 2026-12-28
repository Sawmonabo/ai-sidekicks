//! Agent tool calls use the same receipt and task follow as workflow calls. Their caller
//! decides whether the result goes back inline or is owed a notification.

use std::error::Error;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use futures::future::BoxFuture;
use rmcp::ErrorData;
use rmcp::model::{CallToolRequestParams, CallToolResult, ErrorCode, ProgressNotificationParam};
use rmcp::service::ServiceError::McpError;
use serde_json::Value;
use sidekicks_contracts::event::declared_variants::ToolCallEndCause;
use sidekicks_contracts::event::version::EVENT_FIELD_MAX_LEN;
use sidekicks_contracts::mcp::server::McpServerName;
use sidekicks_contracts::provider::driver::runtime_binding::RuntimeBindingId;
use sidekicks_contracts::provider::tool_call::ToolCallId;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::tool_call_status::{TOOL_CALL_STATUS_MAX_LEN, ToolCallStatusKey};
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_ipc::redaction::RedactedError;
use sidekicks_provider::callback_tools::tasks::BackgroundResult;
use sidekicks_provider::driver::callback_tool::CallbackToolStanding;
use sidekicks_provider::port::tool_call_status_publisher::ToolCallStatusPublisher;
use sidekicks_std::mutex_lock::lock;
use sidekicks_std::text_cut::cut_to_code_points;
use sidekicks_store::database::statement::WriteStatement;
use sidekicks_store::database::writer::PendingWrite;
use tokio::sync::{oneshot, watch};
use tokio_util::sync::CancellationToken;

use crate::client::McpClient;
use crate::client::connection::McpServerConnection;
use crate::client::connection::standing::McpStandingConnection;
use crate::client::dispatch::{McpDispatchedCall, McpToolDispatch, McpToolDispatchError};
use crate::client::poll::{CONTACT_LOST_AFTER, PollError as _, PollFailure};
use crate::client::proxy::ConfiguredServer;
use crate::client::requests::McpRequestError;
use crate::client::tasks::recorder::McpTaskHandleRecordOutcome;
use crate::client::tasks::{
    McpTaskContact, McpTaskDispatchIdentity, McpToolCall, McpToolCallEnd, McpToolCallError,
};
use crate::command_receipts::{
    BackgroundCall, CommandOutcome, CommandReceiptId, CommandReceiptStore, InFlightReceipt,
};

/// A server's full answer, including structured content and protocol errors.
pub type AgentCallResult = Result<CallToolResult, ErrorData>;

/// A call whose work moves intact from the foreground to the session's background tasks.
pub struct AgentCall {
    /// The session to notify.
    pub session_id: SessionId,
    /// The run that called, including a helper's own run.
    pub run_id: RunId,
    /// The provider's row for this call.
    pub tool_call_id: ToolCallId,
    /// Records the handoff and the delivery.
    pub receipt: AgentCallReceipt,
    /// Asks the server to cancel the call or its accepted task.
    pub stop: CancellationToken,
    /// The only execution of this call, or the follow of its stored task after a restart.
    pub work: BoxFuture<'static, AgentCallResult>,
}

/// The session's owner of held calls and their result notifications.
pub trait AgentCalls: Send + Sync {
    /// Waits inline or moves the running call to the background and returns its handle.
    fn hold(&self, call: AgentCall) -> BoxFuture<'_, AgentCallResult>;

    /// Reinstates a background call after a restart and notifies its session when it ends.
    fn resume(&self, call: AgentCall) -> BoxFuture<'_, ()>;
}

/// A claimed receipt shared by the dispatch and the caller waiting for a handoff.
#[derive(Clone, Debug)]
pub(crate) struct ClaimedAgentCall {
    /// The row claimed before the agent call could be handed off.
    pub(super) receipt_id: CommandReceiptId,
    /// Selected before claiming. Recovery never issues another tool call.
    pub(in crate::client) registration: Option<RuntimeBindingId>,
    task: watch::Sender<TaskRecord>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TaskRecord {
    Unaccepted,
    Recording,
    Failed,
    Stdio,
    Remote,
}

impl TaskRecord {
    fn recorded(remote: bool) -> Self {
        if remote { Self::Remote } else { Self::Stdio }
    }

    // Keep the read lock through the caller's synchronous decision. A new
    // acceptance can only take effect before that decision or after it.
    async fn settled(task: &mut watch::Receiver<Self>) -> watch::Ref<'_, Self> {
        task.wait_for(|record| *record != Self::Recording)
            .await
            .expect("the receipt holds the sender")
    }
}

impl ClaimedAgentCall {
    /// An accepted task must no longer qualify for an ordinary call's handoff.
    pub(super) fn accept_task(&self) {
        self.task.send_replace(TaskRecord::Recording);
    }

    /// A recorded stdio task can move to the background but cannot survive a restart.
    pub(super) fn record_handle(&self, remote: bool, outcome: McpTaskHandleRecordOutcome) {
        self.task.send_replace(match outcome {
            McpTaskHandleRecordOutcome::Recorded | McpTaskHandleRecordOutcome::AlreadyRecorded => {
                TaskRecord::recorded(remote)
            }
            McpTaskHandleRecordOutcome::Refused { .. }
            | McpTaskHandleRecordOutcome::StorageFailed => TaskRecord::Failed,
        });
    }
}

/// The receipt shared by one call, its foreground wait and any later notification.
#[derive(Clone)]
pub struct AgentCallReceipt(Arc<Receipt>);

struct Receipt {
    store: CommandReceiptStore,
    command_id: String,
    call: BackgroundCall,
    claimed: ClaimedAgentCall,
    outcome: Mutex<ReceiptOutcome>,
    background: AtomicBool,
}

// Closing a session can settle the receipt before a caller reads the result. Keep
// the dispatch's certainty independent of who still owes a write.
#[derive(Clone, Copy)]
enum ReceiptOutcome {
    Pending(CommandOutcome),
    Settled(CommandOutcome),
    Stopping,
}

impl ReceiptOutcome {
    fn pending(self) -> Option<CommandOutcome> {
        match self {
            Self::Pending(outcome) => Some(outcome),
            Self::Settled(_) | Self::Stopping => None,
        }
    }
}

impl AgentCallReceipt {
    /// Persists the agent's stop before signaling the running call, including during reconnect.
    pub async fn request_stop(&self) -> Result<(), ErrorData> {
        self.0
            .store
            .request_stop(self.0.claimed.receipt_id, false)
            .await
            .map_err(|error| write_failed(&error))
    }

    /// Stable idempotency key for the call and its queued result.
    pub fn command_id(&self) -> &str {
        &self.0.command_id
    }

    /// The tool's own name.
    pub fn tool_name(&self) -> &str {
        &self.0.call.tool
    }

    /// The name the provider gave the server.
    pub fn server_name(&self) -> &str {
        &self.0.call.server
    }

    /// Whether the server is at an address and accepted a task the daemon can still follow.
    pub fn can_resume(&self) -> bool {
        *self.0.claimed.task.borrow() == TaskRecord::Remote
    }

    /// The original server and tool on a recorded background call. Fails on a receipt read error.
    pub fn read_background_label(
        reader: &rusqlite::Connection,
        run: RunId,
        command_id: &str,
        conversation: SessionId,
    ) -> rusqlite::Result<Option<String>> {
        Ok(
            crate::command_receipts::read_step_receipt(reader, command_id)?
                .filter(|(receipt, _)| receipt.run_id == run)
                .and_then(|(receipt, _)| receipt.background)
                .filter(|call| call.conversation == Some(conversation))
                .map(|call| format!("{}/{}", call.server, call.tool)),
        )
    }

    /// The recorded destination of a restored call.
    pub fn original_conversation(&self) -> Option<SessionId> {
        self.0.call.conversation
    }

    /// Queue the handoff once any accepted task is stored. A refused handle keeps the
    /// original wait inline. The worker must own the pending write before yielding.
    pub async fn background(
        &self,
        conversation: SessionId,
    ) -> Result<Option<PendingWrite>, ErrorData> {
        let call = BackgroundCall {
            conversation: Some(conversation),
            ..self.0.call.clone()
        };
        let mut task = self.0.claimed.task.subscribe();
        let record = TaskRecord::settled(&mut task).await;
        if *record == TaskRecord::Failed {
            return Ok(None);
        }
        let receipt = self.clone();
        self.0
            .store
            .background(
                self.command_id(),
                &call,
                Box::new(move |_| {
                    receipt.0.background.store(true, Ordering::Release);
                }),
            )
            .map(Some)
            .map_err(|error| write_failed(&error))
    }

    /// Recheck a task accepted while the handoff committed. Return restart eligibility,
    /// or no handoff if the handle could not be stored.
    pub async fn handoff_after_commit(&self) -> Option<bool> {
        let mut task = self.0.claimed.task.subscribe();
        let record = TaskRecord::settled(&mut task).await;
        (*record != TaskRecord::Failed).then_some(*record == TaskRecord::Remote)
    }

    /// Records the foreground result unless the dispatch already settled it or the client stopped.
    pub async fn complete(&self) -> Result<(), ErrorData> {
        // A late acceptance can prevent a handle after the handoff committed.
        // Its inline answer fulfills the notification that write reserved.
        if self.0.background.load(Ordering::Acquire)
            && *self.0.claimed.task.borrow() == TaskRecord::Failed
        {
            return self.delivered().await;
        }
        let outcome = lock(&self.0.outcome).pending();
        if let Some(outcome) = outcome {
            self.0
                .store
                .complete(self.0.claimed.receipt_id, outcome, None)
                .await
                .map_err(|error| write_failed(&error))?;
        }
        Ok(())
    }

    /// Preserve the dispatch outcome even when a server returned a cancellation error
    /// code for a task it could no longer find.
    pub fn background_result(&self, result: AgentCallResult) -> BackgroundResult {
        match result {
            Ok(reply) => {
                let body = serde_json::to_string(&reply).expect("a tool result serializes as JSON");
                if reply.is_error == Some(true) {
                    BackgroundResult::Failed(body)
                } else {
                    BackgroundResult::Completed(body)
                }
            }
            Err(error) if self.outcome_unknown() => {
                BackgroundResult::Unknown(error.message.into_owned())
            }
            Err(error) if error.code.0 == -32800 => {
                BackgroundResult::Stopped(ToolCallEndCause::Stopped)
            }
            Err(error) => BackgroundResult::Failed(error.message.into_owned()),
        }
    }

    /// Recover an already recorded result without polling a server that may have expired it.
    pub fn restore_result(&self, result: &BackgroundResult) {
        *lock(&self.0.outcome) = ReceiptOutcome::Pending(match result {
            BackgroundResult::Completed(_) => CommandOutcome::Completed,
            BackgroundResult::Failed(_) | BackgroundResult::Stopped(ToolCallEndCause::Stopped) => {
                CommandOutcome::Failed
            }
            BackgroundResult::Unknown(_) | BackgroundResult::Stopped(_) => CommandOutcome::Unknown,
        });
    }

    /// Ends the receipt in the notification's queue write, unless already settled or stopping.
    pub fn delivery_statement(&self) -> Option<WriteStatement> {
        let outcome = lock(&self.0.outcome).pending()?;
        Some(crate::command_receipts::hand_off_statement(
            self.0.claimed.receipt_id,
            outcome,
        ))
    }

    /// Ends a call whose caller has gone, without claiming the result reached it.
    pub async fn abandon(&self) -> Result<(), ErrorData> {
        let outcome = lock(&self.0.outcome).pending();
        if let Some(outcome) = outcome {
            self.0
                .store
                .complete_at_session_close(self.0.claimed.receipt_id, outcome)
                .await
                .map_err(|error| write_failed(&error))?;
        }
        Ok(())
    }

    /// Records a background result after the agent's own hook took its notification.
    pub async fn delivered(&self) -> Result<(), ErrorData> {
        let outcome = lock(&self.0.outcome).pending();
        if let Some(outcome) = outcome {
            self.0
                .store
                .delivered(self.0.claimed.receipt_id, outcome)
                .await
                .map_err(|error| write_failed(&error))?;
        }
        Ok(())
    }

    fn outcome_unknown(&self) -> bool {
        matches!(
            *lock(&self.0.outcome),
            ReceiptOutcome::Pending(CommandOutcome::Unknown)
                | ReceiptOutcome::Settled(CommandOutcome::Unknown)
                | ReceiptOutcome::Stopping
        )
    }

    fn answer(
        &self,
        dispatched: Result<McpDispatchedCall, McpToolDispatchError>,
    ) -> AgentCallResult {
        // A session or client close can drop the recorder during its write.
        self.0.claimed.task.send_if_modified(|record| {
            if *record != TaskRecord::Recording {
                return false;
            }
            *record = TaskRecord::Failed;
            true
        });
        let dispatched = match dispatched {
            Ok(dispatched) => dispatched,
            Err(error) => {
                // Shutdown leaves the claim for recovery. Other dispatch errors precede the send.
                let failed = ReceiptOutcome::Pending(CommandOutcome::Failed);
                let (outcome, reply) = match error {
                    McpToolDispatchError::ClientStopping => (ReceiptOutcome::Stopping, canceled()),
                    McpToolDispatchError::Canceled => (failed, canceled()),
                    McpToolDispatchError::SessionClosed
                    | McpToolDispatchError::NotConnected
                    | McpToolDispatchError::ToolsRead(_)
                    | McpToolDispatchError::Receipt(_) => {
                        (failed, ErrorData::internal_error(error.to_string(), None))
                    }
                };
                *lock(&self.0.outcome) = outcome;
                return Err(reply);
            }
        };
        if let Some(write) = dispatched.settled_write {
            *lock(&self.0.outcome) = ReceiptOutcome::Settled(dispatched.outcome);
            write.map_err(|error| write_failed(&error))?;
        } else {
            *lock(&self.0.outcome) = ReceiptOutcome::Pending(dispatched.outcome);
        }
        match dispatched.end {
            Ok(McpToolCallEnd::Answered { result }) => {
                serde_json::from_value(Value::Object(result)).map_err(|error| {
                    // A decoding message can quote the server's private result.
                    tracing::warn!(
                        category = ?error.classify(),
                        "the server returned an invalid tool result"
                    );
                    invalid_result()
                })
            }
            Ok(McpToolCallEnd::InvalidResult) => Err(invalid_result()),
            // A dropped request sends a one-way cancellation. Only a confirmed task
            // cancellation has a known outcome and can be reported as stopped.
            Ok(McpToolCallEnd::Canceled) if dispatched.outcome == CommandOutcome::Failed => {
                Err(canceled())
            }
            Ok(McpToolCallEnd::Failed { error } | McpToolCallEnd::TaskUnknown { error })
            | Err(McpToolCallError::Request(McpRequestError::Refused { error, .. })) => Err(
                serde_json::from_value(Value::Object(error)).unwrap_or_else(|_| {
                    ErrorData::internal_error("The server returned an invalid tool error", None)
                }),
            ),
            Ok(
                McpToolCallEnd::Canceled
                | McpToolCallEnd::ConnectionClosed
                | McpToolCallEnd::InputLost,
            ) => Err(ErrorData::internal_error(
                "The server did not confirm the result.",
                None,
            )),
            Err(
                McpToolCallError::Service(McpError(error))
                | McpToolCallError::Request(McpRequestError::Service(McpError(error))),
            ) => Err(error),
            Err(error) => Err(ErrorData::internal_error(error.to_string(), None)),
        }
    }
}

fn canceled() -> ErrorData {
    ErrorData::new(ErrorCode(-32800), "The call was canceled", None)
}

fn invalid_result() -> ErrorData {
    ErrorData::internal_error("The server returned an invalid tool result", None)
}

fn write_failed(error: &sidekicks_store::database::writer::WriteError) -> ErrorData {
    tracing::error!(
        error = &RedactedError::new(error) as &(dyn Error + 'static),
        "the tool call receipt could not be written"
    );
    ErrorData::internal_error("The tool call receipt could not be written", None)
}

/// The provider row receiving this call's live progress and contact information.
#[derive(Clone)]
pub(crate) struct CallStatus {
    /// The owning session.
    pub(crate) session_id: SessionId,
    /// The original lead or helper run that opened this row.
    pub(crate) run_id: RunId,
    /// The row receiving notices for this call.
    pub(crate) tool_call_id: ToolCallId,
    /// The exact invocation name on a provider that can name its server later.
    pub(crate) opening_tool_name: Option<FreeFormText<EVENT_FIELD_MAX_LEN>>,
    /// The session's live status channel.
    pub(crate) publisher: Option<Arc<dyn ToolCallStatusPublisher>>,
    /// Only a still-connected caller has a progress stream.
    pub(crate) progress: Option<watch::Sender<Option<ProgressNotificationParam>>>,
}

/// A live request, bound to the original command id even after a restart.
#[derive(Clone)]
pub(crate) struct ActiveStatus {
    route: CallStatus,
    call: Option<ToolCallStatusKey>,
    message: watch::Sender<Option<FreeFormText<TOOL_CALL_STATUS_MAX_LEN>>>,
}

tokio::task_local! {
    static STATUS: ActiveStatus;
}

impl ActiveStatus {
    /// Captured at the request's own token registration, before the server replies.
    pub(crate) fn current() -> Option<Self> {
        STATUS.try_with(Clone::clone).ok()
    }

    /// The provider receives its own token, while the session receives the server's message.
    pub(crate) fn progress(&self, params: ProgressNotificationParam) {
        if let Some(message) = &params.message {
            self.message(message);
        }
        if let Some(sender) = &self.route.progress
            && sender.receiver_count() > 0
        {
            sender.send_replace(Some(params));
        }
    }

    /// A missing or empty update leaves the latest useful message in place.
    pub(in crate::client) fn message(&self, message: &str) {
        let Ok(text) =
            FreeFormText::new(cut_to_code_points(message, TOOL_CALL_STATUS_MAX_LEN).to_owned())
        else {
            return;
        };
        self.message.send_if_modified(|latest| {
            if latest.as_ref() == Some(&text) {
                return false;
            }
            *latest = Some(text);
            true
        });
    }

    fn report(&self, line: Option<FreeFormText<TOOL_CALL_STATUS_MAX_LEN>>) {
        let (Some(publisher), Some(call)) = (&self.route.publisher, &self.call) else {
            return;
        };
        if let Some(text) = line {
            publisher.publish_tool_call_status(self.route.session_id, call.clone(), text);
        } else {
            publisher.clear_tool_call_status(self.route.session_id, call.clone());
        }
    }

    async fn follow(&self, server: &str, mut contact: watch::Receiver<McpTaskContact>) {
        let mut lost_at = None;
        let mut messages = self.message.subscribe();
        let mut shown = None;
        loop {
            let reading = *contact.borrow_and_update();
            let mut deadline = None;
            let line = match reading {
                McpTaskContact::NeedsSignIn | McpTaskContact::SignInNotAccepted => {
                    Some(format!("{server} · Needs sign-in"))
                }
                McpTaskContact::CancelRefused { is_from_stop: true } => {
                    Some(format!("Couldn't stop · {server} refused"))
                }
                McpTaskContact::Lost | McpTaskContact::ErrorsPersisted => Some(lost_line(server)),
                McpTaskContact::NotConfigured | McpTaskContact::Reconfigured => {
                    let lost =
                        *lost_at.get_or_insert_with(tokio::time::Instant::now) + CONTACT_LOST_AFTER;
                    if lost <= tokio::time::Instant::now() {
                        Some(lost_line(server))
                    } else {
                        deadline = Some(lost);
                        None
                    }
                }
                McpTaskContact::Reached
                | McpTaskContact::AnsweredWithErrors
                | McpTaskContact::TaskIdRejected
                | McpTaskContact::DidNotAskAgain { .. }
                | McpTaskContact::CancelRefused {
                    is_from_stop: false,
                } => {
                    lost_at = None;
                    None
                }
            };
            // One publisher gives a contact warning precedence over every progress
            // source, restoring the newest words when the warning clears.
            let showing_warning = line.is_some();
            let next = match line {
                Some(warning) => FreeFormText::new(warning).ok(),
                None => messages.borrow_and_update().clone(),
            };
            if shown != next {
                self.report(next.clone());
                shown = next;
            }
            tokio::select! {
                biased;
                result = contact.changed() => if result.is_err() { return; },
                () = async {
                    if let Some(deadline) = deadline {
                        tokio::time::sleep_until(deadline).await;
                    } else {
                        std::future::pending::<()>().await;
                    }
                } => {}
                result = messages.changed(), if !showing_warning => if result.is_err() { return; },
            }
        }
    }
}

fn lost_line(server: &str) -> String {
    format!(
        "{server} not answering · {} min",
        CONTACT_LOST_AFTER.as_secs() / 60
    )
}

/// The lifetime of one agent call, including the connection held while it runs in the background.
pub(crate) struct AgentDispatch {
    /// The daemon's shared receipt writer.
    pub(crate) dispatch: Arc<McpToolDispatch>,
    /// Tracks shutdown and cancellation to their end.
    pub(crate) client: Arc<McpClient>,
    /// This conversation's transport across reconnects.
    pub(crate) standing: McpStandingConnection,
    /// The row that shows progress, including after a restart.
    pub(crate) status: CallStatus,
    /// Keeps the original transport open until the call ends, even after a provider fork.
    pub(crate) server: Option<(Arc<ConfiguredServer>, Arc<McpServerConnection>)>,
}

impl AgentDispatch {
    /// Claims the provider's call id before work starts, so a retry can never repeat a write.
    pub(crate) async fn start(
        self,
        server: String,
        registration: Option<RuntimeBindingId>,
        request: CallToolRequestParams,
        caller: CallbackToolStanding,
        calls: &dyn AgentCalls,
    ) -> AgentCallResult {
        let stop = CancellationToken::new();
        let tool_call_id = self.status.tool_call_id.clone();
        let tool = request.name.into_owned();
        let identity = serde_json::to_vec(&(self.status.run_id, &server, &tool_call_id))
            .expect("tool identities are JSON");
        // A retried provider row and its message must derive the same UUID across restarts.
        let mut bytes = [0; 16];
        bytes.copy_from_slice(&blake3::hash(&identity).as_bytes()[..16]);
        let command_id = uuid::Builder::from_custom_bytes(bytes)
            .into_uuid()
            .to_string();
        let receipt_id = self
            .dispatch
            .receipts
            .accept_and_claim(&command_id, self.status.run_id, &stop)
            .await
            .map_err(|error| ErrorData::internal_error(error.to_string(), None))?;
        let claimed = ClaimedAgentCall {
            receipt_id,
            registration,
            task: watch::Sender::new(TaskRecord::Unaccepted),
        };
        let receipt = AgentCallReceipt(Arc::new(Receipt {
            store: self.dispatch.receipts.clone(),
            command_id: command_id.clone(),
            call: BackgroundCall {
                conversation: None,
                server,
                tool: tool.clone(),
                tool_call_id,
            },
            claimed: claimed.clone(),
            // Rejection while looking up the caller precedes any dispatch.
            outcome: Mutex::new(ReceiptOutcome::Pending(CommandOutcome::Failed)),
            background: AtomicBool::new(false),
        }));
        let call = McpToolCall {
            hook: None,
            workflow_timeout: None,
            claimed: Some((claimed, Arc::new(caller))),
            dispatch: McpTaskDispatchIdentity {
                command_id,
                tool_name: tool,
            },
            arguments: request.arguments,
            run_id: self.status.run_id,
        };
        calls
            .hold(self.execution(receipt.clone(), stop, Execution::Call(call)))
            .await
            .map_err(|mut error| {
                // A foreground error has no background notification to warn the
                // caller. Preserve the server's original code, data and detail.
                if receipt.outcome_unknown() {
                    error.message = format!(
                        "{} {}",
                        ToolCallEndCause::OUTCOME_UNKNOWN_WARNING,
                        error.message
                    )
                    .into();
                }
                error
            })
    }

    /// Restores the original notification key and follows only the stored handle.
    pub(super) async fn resume(self, stored: InFlightReceipt, calls: &dyn AgentCalls) {
        let receipt = AgentCallReceipt(Arc::new(Receipt {
            store: self.dispatch.receipts.clone(),
            command_id: stored.command_id.clone(),
            call: stored
                .background
                .clone()
                .expect("only a background call is resumed here"),
            claimed: ClaimedAgentCall {
                receipt_id: stored.id,
                registration: None,
                task: watch::Sender::new(
                    stored.task.as_ref().map_or(TaskRecord::Unaccepted, |task| {
                        TaskRecord::recorded(task.endpoint.is_address())
                    }),
                ),
            },
            outcome: Mutex::new(ReceiptOutcome::Pending(CommandOutcome::Unknown)),
            background: AtomicBool::new(true),
        }));
        calls
            .resume(self.execution(receipt, CancellationToken::new(), Execution::Resume(stored)))
            .await;
    }

    fn execution(
        self,
        receipt: AgentCallReceipt,
        stop: CancellationToken,
        execution: Execution,
    ) -> AgentCall {
        let session_id = self.status.session_id;
        let tool_call_id = self.status.tool_call_id.clone();
        let run_id = self.status.run_id;
        let result = receipt.clone();
        let cancel = stop.clone();
        let guard = ForegroundWait {
            stop: stop.clone(),
            receipt: receipt.clone(),
        };
        let work = Box::pin(async move {
            let _guard = guard;
            *lock(&result.0.outcome) = ReceiptOutcome::Pending(CommandOutcome::Unknown);
            let (send, receive) = oneshot::channel();
            // A provider disconnect drops the wait, but the server's cancel still has to run.
            let tracker = self.client.closings.clone();
            tracker.spawn(self.run(execution, cancel, result, send));
            receive.await.unwrap_or_else(|_| Err(canceled()))
        });
        AgentCall {
            session_id,
            run_id,
            tool_call_id,
            receipt,
            stop,
            work,
        }
    }

    async fn run(
        self,
        execution: Execution,
        cancel: CancellationToken,
        receipt: AgentCallReceipt,
        send: oneshot::Sender<AgentCallResult>,
    ) {
        let contact = watch::Sender::new(McpTaskContact::Reached);
        // A replacement during the call owns its own status.
        let connection = self
            .server
            .as_ref()
            .map(|(_, connection)| Arc::clone(connection));
        let response = async {
            match execution {
                Execution::Call(call) => {
                    self.dispatch
                        .call(&self.standing, connection, call, &contact, &cancel)
                        .await
                }
                Execution::Resume(stored) => {
                    self.dispatch
                        .resume(&self.standing, stored, &contact, &cancel)
                        .await
                }
            }
        };
        // The command id includes the configured server. It also becomes the
        // transcript's task id at handoff, distinct from the remote task handle.
        let status = ActiveStatus {
            message: watch::Sender::new(None),
            call: FreeFormText::new(receipt.command_id().to_owned())
                .ok()
                .map(|task_id| ToolCallStatusKey {
                    run_id: self.status.run_id,
                    tool_call_id: self.status.tool_call_id.clone(),
                    task_id,
                    opening_server: McpServerName::new(receipt.server_name().to_owned()).ok(),
                    opening_tool_name: self.status.opening_tool_name.clone(),
                }),
            route: self.status,
        };
        let dispatched = tokio::select! {
            biased;
            dispatched = STATUS.scope(status.clone(), response) => dispatched,
            () = status.follow(receipt.server_name(), contact.subscribe()) => {
                unreachable!("the dispatch holds the sender")
            }
        };
        if let Some((server, connection)) = &self.server {
            let failure = match &dispatched {
                Ok(call) => match &call.end {
                    Err(error) => Some(error.poll_failure()),
                    Ok(McpToolCallEnd::ConnectionClosed) => Some(PollFailure::ConnectionClosed),
                    Ok(_) => None,
                },
                Err(McpToolDispatchError::ToolsRead(error)) => Some(error.poll_failure()),
                Err(_) => None,
            };
            if let Some(failure) = failure {
                server.report_call_failure(connection, &failure).await;
            }
        }
        status.report(None);
        if send.send(receipt.answer(dispatched)).is_err()
            && !receipt.0.background.load(Ordering::Acquire)
            && let Err(error) = receipt.complete().await
        {
            tracing::error!(
                error = &RedactedError::new(&error) as &(dyn Error + 'static),
                "a disconnected call could not be settled"
            );
        }
    }
}

enum Execution {
    Call(McpToolCall),
    Resume(InFlightReceipt),
}

// A disconnected foreground caller cancels its work. A background worker is dropped during
// shutdown, when a remote task must instead remain available to the restart sweep.
struct ForegroundWait {
    stop: CancellationToken,
    receipt: AgentCallReceipt,
}

impl Drop for ForegroundWait {
    fn drop(&mut self) {
        if !self.receipt.0.background.load(Ordering::Acquire) {
            self.stop.cancel();
        }
    }
}
