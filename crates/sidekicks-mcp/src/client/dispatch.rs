//! The tool call's dispatch, one per daemon: a call's receipt is recorded and claimed before the
//! call is sent, the task the server accepts it as is stored on that receipt before its first
//! poll, and every wait races the session's close and the caller's cancel.
//!
//! - The dispatch writes a call's end only when the session's close reaches the call: a plain
//!   call is dropped, which tells the server it is canceled, and its end is unknown; a task is
//!   canceled on the still-open connection and its end read once, within two requests' bounds,
//!   or its end is unknown at once when the server refused the caller's cancel already; a task
//!   waiting for its connection's replacement reads unknown. The caller writes every other end
//!   through [`McpDispatchedCall::complete`], or hands it off, the unknown end of a caller's
//!   cancel during that wait included.
//! - The caller's cancel asks the server to cancel an accepted task beside its follow, which goes
//!   on to the end the server gives: `failed` after `cancelled`, `completed` when the result came
//!   first, and on through a refused or failed cancel.
//! - A task on a server at an address whose connection closes under its follow is re-bound to the
//!   connection a Reconnect puts in its place, and a receipt the restart left in flight is resumed
//!   through the same race ([`resume`]).
//! - An end without the server's answer while the client stops came from the stop, so nothing is
//!   written and the receipt stays in flight.

use std::pin::pin;
use std::sync::{Arc, Mutex};

use futures::future::BoxFuture;
use rmcp::service::ServiceError;
use sidekicks_std::bounded_wait::wait_within;
use sidekicks_std::keyed_lock::KeyHold;
use sidekicks_std::mutex_lock::lock;
use sidekicks_store::database::writer::{DatabaseWriter, WriteError};
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

use crate::binding::store::McpBindingKey;
use crate::client::connection::McpServerConnection;
use crate::client::connection::standing::McpStandingConnection;
use crate::client::poll::{PollError as _, PollFailure};
use crate::client::requests::{McpRequestError, ORDINARY_REQUEST_TIMEOUT};
use crate::client::tasks::recorder::McpTaskHandleRecorder;
use crate::client::tasks::{
    McpTaskCancelOutcome, McpTaskContact, McpTaskGeneration, McpTaskHandleObservation,
    McpTaskHandleSink, McpToolCall, McpToolCallEnd, McpToolCallError,
};
use crate::command_receipts::{
    CommandOutcome, CommandReceiptError, CommandReceiptId, CommandReceiptStore,
};

pub mod agent;
pub mod restart_sweep;
mod resume;
pub mod workflow_step;

/// The daemon's one tool call dispatch: the receipts every call is recorded in, and the recorder
/// each accepted task's handle is stored through.
pub struct McpToolDispatch {
    receipts: CommandReceiptStore,
    recorder: McpTaskHandleRecorder,
}

/// Why a call was not dispatched. The dispatch writes no new receipt on these paths.
/// An agent retains responsibility for its receipt claimed before tool selection.
#[derive(Debug, thiserror::Error)]
pub(crate) enum McpToolDispatchError {
    /// The caller canceled before the call was sent.
    #[error("the tool call was canceled before it was sent")]
    Canceled,
    /// The session's connections closed before the call was sent.
    #[error("the session's tool-server connections closed")]
    SessionClosed,
    /// The client is stopping. A claim with no answer stays in flight for recovery.
    #[error("the tool-server client is stopping")]
    ClientStopping,
    /// No connection to the server is live in the session.
    #[error("the tool server is not connected in this session")]
    NotConnected,
    /// The server's tools, which say whether the tool takes a task, could not be read.
    #[error("the tool server's tools could not be read")]
    ToolsRead(#[source] McpRequestError),
    /// The receipt was not written, so the call was not sent.
    #[error("the tool call's receipt was not written")]
    Receipt(#[source] CommandReceiptError),
}

/// Why [`McpDispatchedCall::complete`] wrote no end.
#[derive(Debug, thiserror::Error)]
pub(crate) enum McpCallCompletionError {
    /// The dispatch wrote the end itself, at the session's close.
    #[error("the tool call's end was written by its dispatch")]
    Settled,
    /// The call ended without the server's answer and the client is stopping, so the stop caused
    /// the end; the receipt stays in flight.
    #[error("the tool call ended as the tool-server client stopped")]
    ClientStopping,
    /// The end's write failed; the receipt stays in flight.
    #[error(transparent)]
    Write(#[from] WriteError),
}

/// A call the dispatch sent, with its end. Its caller writes the end through [`Self::complete`],
/// or hands it off; dropped, its receipt stays in flight.
#[must_use = "a dispatched call's end is written through `complete` or handed off"]
pub(crate) struct McpDispatchedCall {
    receipt_id: CommandReceiptId,
    step_answer: Option<sidekicks_store::database::statement::WriteStatement>,
    end: Result<McpToolCallEnd, McpToolCallError>,
    outcome: CommandOutcome,
    /// The dispatch's own write of the end, at the session's close; `None` when the caller writes
    /// it.
    settled_write: Option<Result<(), WriteError>>,
    receipts: CommandReceiptStore,
    /// Read for its stopping mark when the end is written.
    standing: McpStandingConnection,
}

/// How the race between a sent call and its session's close or its caller's cancel came out.
enum CallRace {
    /// The call ended.
    Ended(Result<McpToolCallEnd, McpToolCallError>),
    /// The dispatch writes this end and outcome itself: the session's connections closed.
    Settled(Result<McpToolCallEnd, McpToolCallError>, CommandOutcome),
    /// The client is stopping.
    ClientStopping,
    /// The sent call ended without confirmation from the server.
    Canceled,
}

/// What the caller's cancel came to.
enum CallerCancel {
    /// No task was held, so the call is dropped.
    Unaccepted,
    /// A V1 server acknowledged that its task was canceled.
    Confirmed,
    /// The held task was asked to cancel beside its follow.
    Sent {
        /// Whether the server refused the cancel.
        is_refused: bool,
    },
}

/// One call's handle sink: it keeps the handle the server accepted the call under, so the
/// session's close can cancel the task, and stores it through the recorder.
struct CallHandleSink<'recorder> {
    recorder: &'recorder McpTaskHandleRecorder,
    claimed: Option<&'recorder agent::ClaimedAgentCall>,
    stop_receipt: Option<(&'recorder CommandReceiptStore, CommandReceiptId)>,
    // Workflows have a finite step deadline even if a server refuses its cancellation.
    stop_after_cancel: bool,
    handle: Mutex<Option<(McpTaskGeneration, String)>>,
}

// A workflow approval belongs to one listing of this exact transport.
struct DispatchTool {
    connection: Arc<McpServerConnection>,
    is_task_tool: bool,
    approval_revision: Option<u64>,
}

impl McpServerConnection {
    /// A replacement transport cannot continue an unaccepted call.
    pub(super) fn is_current_on(&self, standing: &McpStandingConnection) -> bool {
        !standing.is_stopping()
            && !standing.is_closed()
            && !self.service.is_closed()
            && standing
                .current()
                .is_some_and(|live| std::ptr::eq(live.as_ref(), self))
            && self
                .scope
                .route
                .as_ref()
                .is_none_or(|route| route.is_current())
    }
}

impl DispatchTool {
    fn is_current(&self, standing: &McpStandingConnection) -> bool {
        self.connection.is_current_on(standing)
            && self.approval_revision.is_none_or(|revision| {
                self.connection.has_tool_revision(revision)
                    && self
                        .connection
                        .scope
                        .workflow
                        .as_ref()
                        .is_some_and(|grant| grant.server.lifetime.is_current())
            })
    }
}

impl McpToolDispatch {
    /// A dispatch recording each call's receipt and each accepted task's handle through
    /// `writer`.
    pub fn new(writer: Arc<DatabaseWriter>) -> Self {
        Self {
            receipts: CommandReceiptStore::new(Arc::clone(&writer)),
            recorder: McpTaskHandleRecorder::new(writer),
        }
    }

    /// Calls `call`'s tool on the connection selected from `standing`. Whether it takes a task is
    /// read, the receipt recorded and claimed, then the call made, `contact` saying whether a
    /// task's server still answers. The session's close ends the call at once, writing its end;
    /// `cancellation` drops a call the server has not accepted as a task, its end `Canceled`
    /// and outcome unknown, and asks the server to cancel an accepted task, which is followed to
    /// its end, `contact` reading `CancelRefused` when the server refuses. A task on a server at
    /// an address whose connection closes is followed on over the connection that replaces it;
    /// the session's close during that wait writes its end unknown. An agent's stop waits
    /// until it can reach the accepted task. A workflow's deadline ends the wait.
    ///
    /// A failed selection or cancellation before the claim writes no receipt. Once claimed,
    /// even an unsent cancellation or withdrawal settles the receipt. If the client stops
    /// before an answer, `ClientStopping` leaves the claim in flight for recovery.
    pub(crate) async fn call(
        &self,
        standing: &McpStandingConnection,
        connection: Option<Arc<McpServerConnection>>,
        call: McpToolCall,
        contact: &watch::Sender<McpTaskContact>,
        cancellation: &CancellationToken,
    ) -> Result<McpDispatchedCall, McpToolDispatchError> {
        // Taken before the marks are read, so a close that marks after the read waits for it.
        let _tracked = standing.track();
        read_marks(standing, cancellation)?;
        if call.hook.as_ref().is_some_and(|hook| hook.check().is_err()) {
            return Err(McpToolDispatchError::Canceled);
        }
        let connection = connection.ok_or(McpToolDispatchError::NotConnected)?;
        if let Some((claim, caller)) = &call.claimed
            && (!caller.is_current()
                || !connection.is_current_on(standing)
                || connection
                    .require_registration(claim.registration.as_ref())
                    .is_err())
        {
            return Err(McpToolDispatchError::NotConnected);
        }
        let is_task_tool = tokio::select! {
            biased;
            () = standing.closed() => return Err(closed_error(standing)),
            () = cancellation.cancelled() => return Err(McpToolDispatchError::Canceled),
            read = connection.is_task_tool(&call.dispatch.tool_name) => {
                read.map_err(McpToolDispatchError::ToolsRead)?
            }
        };
        let tool = DispatchTool {
            connection,
            is_task_tool,
            approval_revision: None,
        };
        self.call_on(standing, tool, call, contact, cancellation, None)
            .await
    }

    // The caller tracks this work on the feed throughout selection and dispatch.
    async fn call_on(
        &self,
        standing: &McpStandingConnection,
        tool: DispatchTool,
        call: McpToolCall,
        contact: &watch::Sender<McpTaskContact>,
        cancellation: &CancellationToken,
        binding_hold: Option<KeyHold<'_, McpBindingKey>>,
    ) -> Result<McpDispatchedCall, McpToolDispatchError> {
        let registration = match &call.claimed {
            Some((claim, _)) => Ok(claim.registration.clone()),
            None => tool.connection.registration(),
        };
        if (call.hook.is_some() || call.claimed.is_some())
            && (registration.is_err()
                || call.admission_withdrawn().await
                || !tool.is_current(standing))
        {
            return Err(McpToolDispatchError::Canceled);
        }
        read_marks(standing, cancellation)?;
        let receipt_id = match &call.claimed {
            Some((claimed, _)) => claimed.receipt_id,
            None => self
                .receipts
                .accept_and_claim(&call.dispatch.command_id, call.run_id, cancellation)
                .await
                .map_err(McpToolDispatchError::Receipt)?,
        };
        // The claim orders this call before any waiting edit. No transport waits hold this lock.
        drop(binding_hold);
        // A withdrawal while the claim was queued must never send or replay the call.
        if call.claimed.is_some()
            || call.hook.is_some()
            || tool.approval_revision.is_some()
            || tool.connection.scope.route.is_some()
        {
            let policy = if let Ok(expected) = &registration {
                tokio::select! {
                    biased;
                    () = standing.closed() => Ok(()),
                    () = cancellation.cancelled() => Ok(()),
                    result = tool.connection.check_access(expected.as_ref(), Some(&call.dispatch.tool_name)) => result,
                }
            } else {
                Err(ServiceError::TransportClosed)
            };
            let withdrawn = policy.is_ok() && call.admission_withdrawn().await;
            let race = if standing.is_stopping() {
                Some(CallRace::ClientStopping)
            } else if standing.is_closed() {
                if call.claimed.is_some() {
                    return Err(McpToolDispatchError::SessionClosed);
                }
                Some(CallRace::Settled(
                    Ok(McpToolCallEnd::Canceled),
                    CommandOutcome::Failed,
                ))
            } else if cancellation.is_cancelled() || withdrawn {
                if call.claimed.is_some() {
                    return Err(McpToolDispatchError::Canceled);
                }
                // The actual request has not left the dispatch.
                Some(CallRace::Ended(Ok(McpToolCallEnd::Canceled)))
            } else if !tool.is_current(standing)
                || !registration.is_ok_and(|expected| {
                    tool.connection
                        .require_registration(expected.as_ref())
                        .is_ok()
                })
            {
                Some(CallRace::Ended(Ok(McpToolCallEnd::ConnectionClosed)))
            } else if let Err(error) = policy {
                Some(CallRace::Ended(Err(McpToolCallError::Service(error))))
            } else {
                None
            };
            if let Some(race) = race {
                return self.end_dispatch(standing, receipt_id, race).await;
            }
        }
        let DispatchTool {
            connection,
            is_task_tool,
            ..
        } = tool;
        let wait = if call.claimed.is_some() {
            CancellationToken::new()
        } else {
            cancellation.clone()
        };
        let sink = CallHandleSink {
            claimed: call.claimed.as_ref().map(|(claim, _)| claim),
            stop_receipt: call.claimed.as_ref().map(|_| (&self.receipts, receipt_id)),
            stop_after_cancel: connection.scope.binding.is_some() && call.claimed.is_none(),
            recorder: &self.recorder,
            handle: Mutex::new(None),
        };
        // The connection the task is followed on, which a re-bind moves to the replacement.
        let following = watch::Sender::new(Arc::clone(&connection));
        let ending = async {
            let end = connection
                .call_tool(standing, call.clone(), is_task_tool, &sink, contact)
                .await;
            match sink.held_handle() {
                Some(handle) => {
                    resume::follow_across_reconnects(
                        standing,
                        call.run_id,
                        handle,
                        end,
                        &following,
                        contact,
                        &wait,
                    )
                    .await
                }
                None => CallRace::Ended(end),
            }
        };
        // Boxed, so the race, which holds the call and its follow, is kept off the caller's future.
        let race = Box::pin(race_call(
            standing,
            &sink,
            &following,
            ending,
            contact,
            cancellation,
        ))
        .await;
        self.end_dispatch(standing, receipt_id, race).await
    }

    /// The dispatched call of receipt `receipt_id` from how its race came out: an end the dispatch
    /// writes is written here. Fails with `ClientStopping`, writing nothing, when the client's stop
    /// ended the call.
    async fn end_dispatch(
        &self,
        standing: &McpStandingConnection,
        receipt_id: CommandReceiptId,
        race: CallRace,
    ) -> Result<McpDispatchedCall, McpToolDispatchError> {
        let (end, outcome, settled_write) = match race {
            CallRace::Ended(end) => {
                if standing.is_stopping() && !has_server_answer(&end) {
                    return Err(McpToolDispatchError::ClientStopping);
                }
                let outcome = outcome_of(&end);
                (end, outcome, None)
            }
            CallRace::Canceled => (Ok(McpToolCallEnd::Canceled), CommandOutcome::Unknown, None),
            CallRace::ClientStopping => return Err(McpToolDispatchError::ClientStopping),
            CallRace::Settled(end, outcome) => {
                let write = self
                    .receipts
                    .complete_at_session_close(receipt_id, outcome)
                    .await;
                (end, outcome, Some(write))
            }
        };
        Ok(McpDispatchedCall {
            receipt_id,
            step_answer: None,
            end,
            outcome,
            settled_write,
            receipts: self.receipts.clone(),
            standing: standing.clone(),
        })
    }
}

impl McpDispatchedCall {
    /// Writes the call's end inline and returns it with how the write went: `Settled` when the
    /// dispatch wrote it itself, `ClientStopping` when the end came without the server's answer
    /// as the client stopped, and the store's error, a backgrounded call's refusal among them,
    /// when the write fails.
    pub(crate) async fn complete(
        self,
    ) -> (
        Result<McpToolCallEnd, McpToolCallError>,
        Result<(), McpCallCompletionError>,
    ) {
        let written = match self.settled_write {
            Some(Ok(())) => Err(McpCallCompletionError::Settled),
            Some(Err(error)) => Err(McpCallCompletionError::Write(error)),
            None if self.standing.is_stopping() && !has_server_answer(&self.end) => {
                Err(McpCallCompletionError::ClientStopping)
            }
            None => self
                .receipts
                .complete(self.receipt_id, self.outcome, self.step_answer)
                .await
                .map_err(McpCallCompletionError::Write),
        };
        (self.end, written)
    }
}

/// Races `ending`, a sent call's end on `following`'s connection, against the session's close and
/// the caller's cancel. The close drops a call the server has not accepted as a task, which tells
/// the server it is canceled, and cancels an accepted one on the connection followed, its end read
/// once. The cancel drops a call with no task too, and asks the server to cancel an accepted task
/// beside its follow, which goes on.
async fn race_call(
    standing: &McpStandingConnection,
    sink: &CallHandleSink<'_>,
    following: &watch::Sender<Arc<McpServerConnection>>,
    ending: impl Future<Output = CallRace>,
    contact: &watch::Sender<McpTaskContact>,
    cancellation: &CancellationToken,
) -> CallRace {
    let mut ending = pin!(ending);
    // The caller's cancel: a call the server has not accepted as a task is dropped; an accepted
    // task is asked to cancel beside its follow, which goes on.
    let mut caller_cancel = pin!(async {
        cancellation.cancelled().await;
        let Some((generation, mcp_task_id)) = sink.held_handle() else {
            return CallerCancel::Unaccepted;
        };
        let mut owner = following.subscribe();
        loop {
            let followed = Arc::clone(&owner.borrow_and_update());
            let answer = Box::pin(cancel_followed_task(
                &followed,
                generation,
                &mcp_task_id,
                contact,
            ))
            .await;
            if let Some(answer) = answer {
                if let Some((receipts, id)) = sink.stop_receipt
                    && let Err(error) = receipts.settle_stop(id).await
                {
                    tracing::warn!(%error, "the answer to a task's stop could not be recorded");
                }
                return answer;
            }
            if sink.stop_receipt.is_none() || !followed.task_endpoint().is_address() {
                return CallerCancel::Sent { is_refused: false };
            }
            // Wait for this task's follow to transfer its claim. Publication of some
            // connection at the same address alone cannot transfer a stop request.
            if owner.changed().await.is_err() {
                return CallerCancel::Sent { is_refused: false };
            }
        }
    });
    let mut is_cancel_sent = false;
    let mut is_cancel_refused = false;
    loop {
        tokio::select! {
            biased;
            race = &mut ending => return race,
            () = standing.closed() => {
                if standing.is_stopping() {
                    return CallRace::ClientStopping;
                }
                // A plain call is dropped with `ending`, which tells the server its request is
                // canceled; a task is canceled first, its follow still held, unless the server
                // refused the caller's cancel already, which leaves its end unknown.
                return match sink.held_handle() {
                    None => {
                        CallRace::Settled(Ok(McpToolCallEnd::Canceled), CommandOutcome::Unknown)
                    }
                    Some(_) if is_cancel_refused => CallRace::Settled(
                        Ok(McpToolCallEnd::ConnectionClosed),
                        CommandOutcome::Unknown,
                    ),
                    Some((generation, mcp_task_id)) => {
                        let followed = Arc::clone(&following.borrow());
                        if followed.scope.task_watches
                            .stop_contact(&followed.scope, &mcp_task_id, contact)
                            .is_none()
                        {
                            return CallRace::Settled(
                                Ok(McpToolCallEnd::ConnectionClosed),
                                CommandOutcome::Unknown,
                            );
                        }
                        let ending =
                            pin!(end_at_session_close(&followed, generation, &mcp_task_id));
                        // The cancel and one read of the task: two requests' bounds at most.
                        let end = wait_within(ending, 2 * ORDINARY_REQUEST_TIMEOUT, None)
                            .await
                            .unwrap_or_else(|| {
                                tracing::warn!(
                                    server = followed.scope.server_name.as_str(),
                                    "a closing session's tool server task was not read in time; \
                                     its end is unknown"
                                );
                                None
                            });
                        let end = Ok(end.unwrap_or(McpToolCallEnd::ConnectionClosed));
                        let outcome = outcome_of(&end);
                        CallRace::Settled(end, outcome)
                    }
                };
            }
            cancel = &mut caller_cancel, if !is_cancel_sent => match cancel {
                CallerCancel::Unaccepted => return CallRace::Canceled,
                CallerCancel::Confirmed if sink.stop_after_cancel => {
                    return CallRace::Ended(Ok(McpToolCallEnd::Canceled));
                }
                CallerCancel::Confirmed => is_cancel_sent = true,
                CallerCancel::Sent { .. } if sink.stop_after_cancel => return CallRace::Canceled,
                CallerCancel::Sent { is_refused } => {
                    is_cancel_sent = true;
                    is_cancel_refused = is_refused;
                }
            },
        }
    }
}

impl CallHandleSink<'_> {
    fn held_handle(&self) -> Option<(McpTaskGeneration, String)> {
        lock(&self.handle).clone()
    }
}

impl McpTaskHandleSink for CallHandleSink<'_> {
    fn record(&self, observation: McpTaskHandleObservation) -> BoxFuture<'_, ()> {
        if let Some(claimed) = self.claimed {
            claimed.accept_task();
        }
        *lock(&self.handle) = Some((
            observation.mcp_task_generation,
            observation.mcp_task_id.clone(),
        ));
        let Some(claimed) = self.claimed else {
            return self.recorder.record(observation);
        };
        Box::pin(async move {
            let outcome = self.recorder.store(&observation).await;
            claimed.record_handle(observation.endpoint.is_address(), outcome);
        })
    }
}

// Fails with the first mark set: the client's stop, the session's close, then the caller's cancel.
fn read_marks(
    standing: &McpStandingConnection,
    cancellation: &CancellationToken,
) -> Result<(), McpToolDispatchError> {
    if standing.is_stopping() || standing.is_closed() {
        return Err(closed_error(standing));
    }
    if cancellation.is_cancelled() {
        return Err(McpToolDispatchError::Canceled);
    }
    Ok(())
}

// The error of a closed standing connection: the stop when the client stops, since its stop
// closes every session, else the session's close.
fn closed_error(standing: &McpStandingConnection) -> McpToolDispatchError {
    if standing.is_stopping() {
        McpToolDispatchError::ClientStopping
    } else {
        McpToolDispatchError::SessionClosed
    }
}

/// Requests cancellation while following the task. Returns the server’s response, or
/// `None` when no answer arrived and the stop must survive a reconnect.
async fn cancel_followed_task(
    connection: &McpServerConnection,
    generation: McpTaskGeneration,
    mcp_task_id: &str,
    contact: &watch::Sender<McpTaskContact>,
) -> Option<CallerCancel> {
    let owner =
        connection
            .scope
            .task_watches
            .stop_contact(&connection.scope, mcp_task_id, contact)?;
    match connection.cancel_task(generation, mcp_task_id).await {
        Ok(McpTaskCancelOutcome::Taken) => Some(match generation {
            McpTaskGeneration::V1 => CallerCancel::Confirmed,
            McpTaskGeneration::V2 => CallerCancel::Sent { is_refused: false },
        }),
        Ok(McpTaskCancelOutcome::Refused) => {
            owner.write_standing(McpTaskContact::CancelRefused { is_from_stop: true });
            Some(CallerCancel::Sent { is_refused: true })
        }
        Err(error) => {
            if is_ended_task(&error) {
                tracing::debug!(
                    server = connection.scope.server_name.as_str(),
                    "a canceled tool server task had ended already; its follow reads its end"
                );
            } else {
                tracing::warn!(
                    error = &error as &(dyn std::error::Error + 'static),
                    server = connection.scope.server_name.as_str(),
                    "a canceled tool server task was not canceled on its server; its follow goes on"
                );
            }
            match error.poll_failure() {
                PollFailure::ConnectionClosed
                | PollFailure::NoAnswer
                | PollFailure::SignInRefused => None,
                PollFailure::ErrorAnswer
                | PollFailure::Permanent { .. }
                | PollFailure::TaskIdRejected { .. } => {
                    Some(CallerCancel::Sent { is_refused: false })
                }
            }
        }
    }
}

// Whether a cancel failed with `-32602`: the task ended already, or the server no longer knows it.
fn is_ended_task(error: &McpToolCallError) -> bool {
    matches!(error.poll_failure(), PollFailure::TaskIdRejected { .. })
}

/// The end of task `mcp_task_id` when its session closes: the task is canceled on the still-open
/// connection. A 2025-11-25 server's ack means it was canceled; a 2026-07-28 ack, or a `-32602`
/// on either for a task that ended or that the server no longer knows, is followed by one read of
/// the task. A transport failure returns `None` so a pending stop can wait for a reconnect.
async fn end_at_session_close(
    connection: &McpServerConnection,
    generation: McpTaskGeneration,
    mcp_task_id: &str,
) -> Option<McpToolCallEnd> {
    let is_read = match connection.cancel_task(generation, mcp_task_id).await {
        Ok(McpTaskCancelOutcome::Taken) => match generation {
            McpTaskGeneration::V1 => return Some(McpToolCallEnd::Canceled),
            McpTaskGeneration::V2 => true,
        },
        Ok(McpTaskCancelOutcome::Refused) => false,
        Err(error) if is_ended_task(&error) => {
            tracing::debug!(
                server = connection.scope.server_name.as_str(),
                "a closing session's tool server task had ended already; it is read once"
            );
            true
        }
        Err(error) => {
            tracing::warn!(
                error = &error as &(dyn std::error::Error + 'static),
                server = connection.scope.server_name.as_str(),
                "a closing session's tool server task was not canceled"
            );
            if matches!(
                error.poll_failure(),
                PollFailure::ConnectionClosed | PollFailure::NoAnswer | PollFailure::SignInRefused
            ) {
                return None;
            }
            false
        }
    };
    let end = if is_read {
        connection.read_task_end(generation, mcp_task_id).await
    } else {
        None
    };
    Some(end.unwrap_or(McpToolCallEnd::ConnectionClosed))
}

// Whether the server answered the call: an end it gave, or an error it answered with.
fn has_server_answer(end: &Result<McpToolCallEnd, McpToolCallError>) -> bool {
    match end {
        Ok(McpToolCallEnd::ConnectionClosed) => false,
        Ok(
            McpToolCallEnd::Answered { .. }
            | McpToolCallEnd::Failed { .. }
            | McpToolCallEnd::Canceled
            | McpToolCallEnd::TaskUnknown { .. }
            | McpToolCallEnd::InvalidResult
            | McpToolCallEnd::InputLost,
        ) => true,
        Err(error) => !matches!(
            error.poll_failure(),
            PollFailure::ConnectionClosed | PollFailure::NoAnswer
        ),
    }
}

// The receipt's outcome for a call's end: completed when the server answered its result; failed
// when the task failed or was canceled, or the server refused the call or asked what the call
// cannot give; unknown otherwise, the call never run again.
fn outcome_of(end: &Result<McpToolCallEnd, McpToolCallError>) -> CommandOutcome {
    match end {
        Ok(McpToolCallEnd::Answered { result }) => {
            if result.get("isError").and_then(serde_json::Value::as_bool) == Some(true) {
                CommandOutcome::Failed
            } else {
                CommandOutcome::Completed
            }
        }
        Ok(McpToolCallEnd::Failed { .. } | McpToolCallEnd::Canceled)
        | Err(
            McpToolCallError::Request(McpRequestError::Refused { .. })
            | McpToolCallError::Service(ServiceError::McpError(_))
            | McpToolCallError::UnsupportedInputRequest
            | McpToolCallError::InputRoundsExceeded { .. },
        ) => CommandOutcome::Failed,
        Ok(
            McpToolCallEnd::TaskUnknown { .. }
            | McpToolCallEnd::InvalidResult
            | McpToolCallEnd::ConnectionClosed
            | McpToolCallEnd::InputLost,
        )
        | Err(
            McpToolCallError::Request(_)
            | McpToolCallError::Service(_)
            | McpToolCallError::AcceptanceWithoutHandle
            | McpToolCallError::UnexpectedResult,
        ) => CommandOutcome::Unknown,
    }
}

#[cfg(test)]
mod tests;
