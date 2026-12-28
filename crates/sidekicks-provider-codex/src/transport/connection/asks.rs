//! The requests a Codex service sends the daemon on one connection: each routed ask answered
//! through the responder or held for the person, a token refresh answered through the refresher,
//! every other request answered `-32601`, and the held asks answered, found and let go of by their
//! request id.

use std::error::Error;
use std::sync::{Arc, LazyLock, MutexGuard};
use std::time::Duration;

use futures::future::BoxFuture;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use serde_json::value::RawValue;
use sidekicks_contracts::jsonrpc::message::JsonRpcId;
use sidekicks_contracts::provider::driver::length_limits::PROVIDER_FAILURE_DETAIL_MAX_LEN;
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_provider::driver::contract::error::{DriverError, bound_failure_detail};
use sidekicks_std::error_description::describe_error;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::account::token_refresh::CodexTokenRefreshAnswer;
use crate::app_server_protocol::ACCOUNT_CHATGPT_AUTH_TOKENS_REFRESH_METHOD;
use crate::server_requests::{
    CODEX_OUTBOUND_ANSWER_TOO_LARGE_REASON, CodexAnswerSent, CodexInboundServerRequest,
    CodexRefresh, CodexRoutedMethod, CodexServerRequestAnswer, CodexServerRequestDecision,
    CodexUnadjudicatedAsk, compose_token_refresh_refusal, compose_unrouted_request_error,
    is_codex_server_request_method,
};
use crate::service::process::LaunchFolders;
use crate::session::errors::CodexError;
use crate::session::state::CODEX_THREAD_FRAME_ROUTER_CONFIG;
use crate::transport::connection::write::Outgoing;
use crate::transport::connection::{
    CODEX_REQUEST_TIMEOUT, CodexAppServerConnection, CodexForgottenRequest, ConnectionShared,
    ConnectionState, JSON_RPC_VERSION, read_codex_object, read_member,
};
use crate::transport::diagnostics::CodexTransportDiagnostic;
use crate::transport::socket::CODEX_MAX_RECEIVED_MESSAGE_BYTES;

/// Codex waits about ten seconds. Include both the renewal and its delivery.
const CODEX_TOKEN_REFRESH_BOUND: Duration = Duration::from_secs(8);

/// Leave room to write a refusal if the home never answers the renewing read.
const REFRESH_WRITE_RESERVE: Duration = Duration::from_secs(1);

/// Stands in for a responder failure that carries no words, as the refusal's reason.
static RESPONDER_FAILURE_FALLBACK: LazyLock<FreeFormText<PROVIDER_FAILURE_DETAIL_MAX_LEN>> =
    LazyLock::new(|| {
        FreeFormText::new("The daemon's answer to this request failed.".to_owned())
            .expect("the fallback is non-blank and within the cap")
    });

/// Bound concurrent callbacks by the pending-frame limit and the total retained
/// request data by one maximum incoming message. The reader must never wait for
/// a permit, since a later response on the same socket can unblock a callback.
pub(crate) struct RequestCapacity {
    tasks: Arc<Semaphore>,
    bytes: Arc<Semaphore>,
}

/// Capacity held while an inbound frame is pending.
pub(crate) struct Reservation {
    _task: OwnedSemaphorePermit,
    _data: OwnedSemaphorePermit,
}

impl RequestCapacity {
    /// One budget for a connection's callbacks or its detached notification reader.
    pub(crate) fn new() -> Self {
        Self {
            tasks: Arc::new(Semaphore::new(
                CODEX_THREAD_FRAME_ROUTER_CONFIG.max_pending_hold_frames,
            )),
            bytes: Arc::new(Semaphore::new(CODEX_MAX_RECEIVED_MESSAGE_BYTES)),
        }
    }

    /// Claim a frame and its retained bytes without waiting on the socket reader.
    pub(crate) fn reserve(&self, bytes: usize) -> Option<Reservation> {
        Some(Reservation {
            _task: Arc::clone(&self.tasks).try_acquire_owned().ok()?,
            _data: Arc::clone(&self.bytes)
                .try_acquire_many_owned(u32::try_from(bytes).ok()?)
                .ok()?,
        })
    }
}

// The workspace is optional when Codex did not previously know one.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RefreshRequest {
    reason: String,
    previous_account_id: Option<String>,
}

/// A routed ask reserved before handing it to the session.
pub(super) struct HeldServerRequest {
    _reservation: Arc<Reservation>,
    /// The service's id, echoed as sent.
    id: Arc<RawValue>,
    /// The routed method.
    method: CodexRoutedMethod,
    /// The ask's params as sent.
    params: Box<RawValue>,
    /// True only after intake has attributed the ask to its run.
    ready: bool,
    /// Cancels a pending write even if the service reuses the same wire id.
    pub(super) withdrawn: CancellationToken,
    /// True while an answer can still be flushed by either WebSocket half.
    pub(super) flushing: bool,
    /// Present until a write succeeds or the ask is withdrawn.
    on_sent: Option<CodexAnswerSent>,
}

impl Drop for HeldServerRequest {
    fn drop(&mut self) {
        self.withdrawn.cancel();
    }
}

// The members of a held ask's params that name its conversation and turn.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct AskConversation {
    thread_id: Option<Box<RawValue>>,
    turn_id: Option<Box<RawValue>>,
}

#[derive(Serialize)]
struct OutboundResult<'message, Answer: ?Sized> {
    jsonrpc: &'static str,
    id: &'message RawValue,
    result: &'message Answer,
}

#[derive(Serialize)]
struct OutboundError<'message> {
    jsonrpc: &'static str,
    id: &'message RawValue,
    error: &'message Value,
}

/// A held ask whose answer is being sent: once sent the ask is let go of, otherwise it stays
/// held for another answer.
struct AnsweringHeldRequest<'connection> {
    shared: &'connection ConnectionShared,
    request_id: &'connection str,
    on_sent: Option<CodexAnswerSent>,
}

impl CodexAppServerConnection {
    /// Answers an ask held for the person with `answer`, in the asking method's own shape. Fails
    /// with `CodexError::Transport` when no ask is held under `request_id` or another answer to it
    /// is being sent, or when `answer` does not fit the ask (the ask stays held for one that
    /// does). A failure before delivery leaves the ask open. An uncertain write retires the socket.
    /// A substituted refusal closes the card and reports the undelivered answer.
    pub(crate) async fn answer_held_request(
        &self,
        request_id: &str,
        answer: &CodexServerRequestAnswer,
    ) -> Result<(), CodexError> {
        let (id, method, result, on_sent, forgotten) = {
            let mut state = self.shared.lock_state();
            let answering = state.answering.contains(request_id);
            let held = state
                .held
                .get_mut(request_id)
                .filter(|held| held.ready && !answering)
                .ok_or_else(|| CodexError::Transport {
                    detail: format!("No Codex request {request_id} is waiting for an answer."),
                    cause: None,
                })?;
            let result = held
                .method
                .compose_answer_result(&held.params, answer)
                .ok_or_else(|| CodexError::Transport {
                    detail: format!(
                        "The answer does not fit the Codex request {request_id}, which stays held."
                    ),
                    cause: None,
                })?;
            let held = (
                Arc::clone(&held.id),
                held.method,
                result,
                held.on_sent.take(),
                read_dropped_request(request_id.to_owned(), held),
            );
            state.answering.insert(request_id.to_owned());
            held
        };
        let mut answering = AnsweringHeldRequest {
            shared: &self.shared,
            request_id,
            on_sent,
        };
        let (sent, delivered) = self
            .shared
            .send_answer(request_id, &id, method, result)
            .await?;
        if !delivered {
            self.shared.events.held_requests_dropped(vec![forgotten]);
        }
        if let Some(on_sent) = answering.on_sent.take() {
            on_sent(sent);
        }
        if !delivered {
            return Err(CodexError::AnswerSubstituted);
        }
        Ok(())
    }

    /// Answers a request with nobody left to retry it. Retire this connection if a live
    /// question cannot be answered, so the service never waits on a missing card.
    pub(crate) async fn answer_final_request(
        &self,
        request_id: &str,
        answer: &CodexServerRequestAnswer,
    ) -> Result<(), CodexError> {
        let result = self.answer_held_request(request_id, answer).await;
        if result.is_err() && self.holds_request(request_id) {
            self.shared
                .handle_socket_closed("A final Codex answer could not be delivered.");
        }
        result
    }

    /// Whether the connection still holds this delivery, including during intake.
    pub(crate) fn holds_request(&self, key: &str) -> bool {
        self.shared.lock_state().held.contains_key(key)
    }

    /// Retires only this delivery, independent of any later use of the provider id.
    pub(crate) fn forget_held_request(&self, key: &str) {
        let mut state = self.shared.lock_state();
        state.answering.remove(key);
        let removed = state.held.remove(key);
        if removed.as_ref().is_some_and(|held| held.flushing) {
            self.shared.interrupt_flush(state);
        } else {
            drop(state);
        }
    }

    /// Takes the turn's asks for immediate withdrawal by its frame handler.
    pub(crate) fn forget_held_requests_of_turn(
        &self,
        thread_id: &str,
        turn_id: &str,
    ) -> Vec<CodexForgottenRequest> {
        self.shared.take_asks(thread_id, |_, names| {
            read_member::<String>(names.turn_id.as_deref()).as_deref() == Some(turn_id)
        })
    }

    /// Withdraws all of a retired thread's cards while it still has a route to its session.
    /// An elicitation need not name a turn.
    pub(crate) fn withdraw_thread_requests(&self, thread_id: &str) {
        self.shared.withdraw_asks(thread_id, |_, _| true);
    }
}

impl ConnectionShared {
    fn interrupt_flush(&self, state: MutexGuard<'_, ConnectionState>) {
        self.fail_locked(
            state,
            "Codex withdrew a request while its answer was being sent.",
        );
    }

    // A resolution or a move off a thread retires each delivery before notifying its owner.
    fn withdraw_asks(
        &self,
        thread_id: &str,
        matches: impl Fn(&RawValue, &AskConversation) -> bool,
    ) {
        let dropped = self.take_asks(thread_id, matches);
        if !dropped.is_empty() {
            self.events.held_requests_dropped(dropped);
        }
    }

    fn take_asks(
        &self,
        thread_id: &str,
        matches: impl Fn(&RawValue, &AskConversation) -> bool,
    ) -> Vec<CodexForgottenRequest> {
        let mut state = self.lock_state();
        let mut interrupted = false;
        let dropped: Vec<_> = state
            .held
            .extract_if(|_, held| {
                read_codex_object::<AskConversation>(held.params.get()).is_some_and(|names| {
                    read_member::<String>(names.thread_id.as_deref()).as_deref() == Some(thread_id)
                        && matches(&held.id, &names)
                })
            })
            .map(|(request_id, held)| {
                interrupted |= held.flushing;
                CodexForgottenRequest {
                    request_id,
                    ask_kind: held.method.classify_ask(&held.params),
                    thread_id: Some(thread_id.to_owned()),
                }
            })
            .collect();
        for ask in &dropped {
            state.answering.remove(&ask.request_id);
        }
        if interrupted {
            self.interrupt_flush(state);
        }
        dropped
    }

    // Every request shares the same id space. A refresh may wait on a credential
    // operation, so reserve its id synchronously before spawning any work.
    pub(super) fn route_automatic(
        self: &Arc<Self>,
        id: Box<RawValue>,
        method: String,
        params: &RawValue,
    ) {
        let Some(reservation) = self.requests.reserve(id.get().len()) else {
            self.handle_socket_closed("Codex sent too many outstanding requests.");
            return;
        };
        let known = is_codex_server_request_method(&method);
        let method = if known {
            method
        } else {
            "unknown request".to_owned()
        };
        let Some(key) = read_member::<JsonRpcId>(Some(&id)) else {
            self.handle_socket_closed("A Codex request had an invalid id.");
            return;
        };
        {
            let mut state = self.lock_state();
            if state.close_reason.is_some() || self.retired.is_cancelled() {
                return;
            }
            if state.held.values().any(|held| same_json(&held.id, &id))
                || !state.automatic.insert(key.clone())
            {
                self.fail_locked(state, "Codex reused a pending request id.");
                return;
            }
        }
        // Capture the login on the reader, before a subsequent switch can
        // land and make a queued refresh refer to a different account.
        let renewal = if method == ACCOUNT_CHATGPT_AUTH_TOKENS_REFRESH_METHOD {
            self.token_refresher.as_ref().map(|refresher| {
                let request = read_codex_object::<RefreshRequest>(params.get())
                    .filter(|request| request.reason == "unauthorized");
                match request {
                    Some(request) => {
                        Arc::clone(refresher).refresh_tokens(request.previous_account_id.as_deref())
                    }
                    None => Box::pin(std::future::ready(None)) as BoxFuture<'static, _>,
                }
            })
        } else {
            None
        };
        let deadline = Instant::now() + CODEX_TOKEN_REFRESH_BOUND;
        let shared = Arc::clone(self);
        tokio::spawn(async move {
            let _reservation = reservation;
            let answer = async {
                if let Some(renewal) = renewal {
                    shared
                        .answer_token_refresh(id, renewal, &key, deadline)
                        .await
                } else {
                    shared
                        .refuse_unrouted_request(id, &method, &key, known)
                        .await
                }
            };
            let sent = tokio::select! {
                biased;
                () = shared.retired.cancelled() => return,
                sent = tokio::time::timeout(CODEX_REQUEST_TIMEOUT, answer) => sent,
            };
            match sent {
                Ok(Ok(())) => {}
                Ok(Err(error)) => shared.failed_automatic_answer(&method, error),
                Err(_) => {
                    shared.handle_socket_closed("The Codex request could not be answered in time.");
                }
            }
        });
    }

    // With no caller left to retry an unsent answer the service would wait forever.
    fn failed_automatic_answer(&self, method: &str, error: CodexError) {
        self.handle_socket_closed("The daemon could not answer a Codex request.");
        report_answer_write_failure(method, error);
    }

    // Answers a request outside the routed table `-32601`, known to the protocol or not: an error
    // cannot be read as consent, and silence would hang the turn.
    async fn refuse_unrouted_request(
        &self,
        id: Box<RawValue>,
        method: &str,
        key: &JsonRpcId,
        is_in_protocol: bool,
    ) -> Result<(), CodexError> {
        CodexTransportDiagnostic::UnhandledServerRequest {
            is_in_protocol,
            method: method.to_owned(),
        }
        .report();
        let unrouted_error = compose_unrouted_request_error();
        let text = serde_json::to_string(&OutboundError {
            jsonrpc: JSON_RPC_VERSION,
            id: &id,
            error: &unrouted_error,
        })
        .map_err(encoding_failure)?;
        self.write_answer(method, text, Outgoing::Automatic(key, None))
            .await
    }

    // Answers a token refresh with the tokens `refresher` answers, or the one fixed refusal. The
    // encoded answer holds a token, so it is written and never logged; a failed write is reported
    // by the method alone.
    async fn answer_token_refresh(
        &self,
        id: Box<RawValue>,
        renewing: BoxFuture<'static, Option<CodexRefresh>>,
        key: &JsonRpcId,
        deadline: Instant,
    ) -> Result<(), CodexError> {
        let renewal = tokio::time::timeout_at(deadline - REFRESH_WRITE_RESERVE, renewing)
            .await
            .unwrap_or_else(|_elapsed| {
                tracing::warn!("a Codex token refresh was refused: its answer outlived its bound");
                None
            });
        let encoded = match renewal.as_ref().and_then(|reply| reply.tokens.as_ref()) {
            Some(tokens) => serde_json::to_string(&OutboundResult {
                jsonrpc: JSON_RPC_VERSION,
                id: &id,
                result: &CodexTokenRefreshAnswer::from(tokens),
            }),
            None => serde_json::to_string(&OutboundError {
                jsonrpc: JSON_RPC_VERSION,
                id: &id,
                error: &compose_token_refresh_refusal(),
            }),
        };
        let text = encoded.map_err(encoding_failure)?;
        let method = ACCOUNT_CHATGPT_AUTH_TOKENS_REFRESH_METHOD;
        let Some(renewal) = renewal else {
            let reply = Outgoing::Automatic(key, None);
            return self
                .send_text(method, text, reply, deadline, CODEX_TOKEN_REFRESH_BOUND)
                .await;
        };
        let folders = LaunchFolders::account(&renewal.observation.folders, None);
        let reply = Outgoing::Automatic(key, Some(&folders));
        tokio::select! {
            biased;
            () = renewal.observation.superseded.cancelled() => Err(CodexError::Transport {
                detail: "The Codex account received a newer sign-in.".to_owned(),
                cause: None,
            }),
            () = renewal.withdrawn.cancelled() => Err(CodexError::Transport {
                detail: "The Codex account changed during sign-in.".to_owned(),
                cause: None,
            }),
            () = renewal.disconnected.cancelled() => Err(CodexError::Transport {
                detail: "The Codex connection changed during sign-in.".to_owned(),
                cause: None,
            }),
            result = self.send_text(method, text, reply, deadline, CODEX_TOKEN_REFRESH_BOUND) => {
                result?;
                (renewal.delivered)();
                Ok(())
            }
        }
    }

    // Reserve the delivery before routing. A following withdrawal or turn end can now
    // find it even if the session is still attributing the request.
    pub(super) fn route_ask(
        self: &Arc<Self>,
        id: Box<RawValue>,
        method: CodexRoutedMethod,
        params: Box<RawValue>,
    ) -> BoxFuture<'static, ()> {
        let key = mint_uuid_v7().to_string();
        let routed_params = params.clone();
        let id: Arc<RawValue> = Arc::from(id);
        let withdrawn = CancellationToken::new();
        let (replaced, reservation, wire_id) = {
            let mut state = self.lock_state();
            if state.close_reason.is_some() || self.retired.is_cancelled() {
                return Box::pin(std::future::ready(()));
            }
            let Some(wire_id) = read_member::<JsonRpcId>(Some(&id)) else {
                self.fail_locked(state, "A Codex request had an invalid id.");
                return Box::pin(std::future::ready(()));
            };
            if state.automatic.contains(&wire_id) {
                self.fail_locked(state, "Codex reused a pending request id.");
                return Box::pin(std::future::ready(()));
            }
            // A resume can replay the exact same pending ask on this socket. Its existing
            // card owns the answer. A different ask reusing the id retires that delivery.
            let previous = state.held.iter().find(|(_, held)| same_json(&held.id, &id));
            if let Some((_, held)) = previous {
                if held.method == method && same_json(&held.params, &params) {
                    return Box::pin(std::future::ready(()));
                }
                if held.flushing {
                    self.interrupt_flush(state);
                    return Box::pin(std::future::ready(()));
                }
            }
            let bytes = id.get().len() + params.get().len();
            let Some(reservation) = self.requests.reserve(bytes) else {
                self.fail_locked(state, "Codex sent too many outstanding requests.");
                return Box::pin(std::future::ready(()));
            };
            let reservation = Arc::new(reservation);
            let replaced = if let Some((prior, _)) = previous {
                let prior = prior.clone();
                state.answering.remove(&prior);
                state
                    .held
                    .remove(&prior)
                    .map(|held| read_dropped_request(prior, &held))
            } else {
                None
            };
            state.held.insert(
                key.clone(),
                HeldServerRequest {
                    _reservation: Arc::clone(&reservation),
                    id: Arc::clone(&id),
                    method,
                    params,
                    ready: false,
                    withdrawn: withdrawn.clone(),
                    flushing: false,
                    on_sent: None,
                },
            );
            (replaced, reservation, wire_id)
        };
        if let Some(replaced) = replaced {
            self.events.held_requests_dropped(vec![replaced]);
        }
        let request = CodexInboundServerRequest {
            request_id: key.clone(),
            wire_id,
            method,
            ask_kind: method.classify_ask(&routed_params),
            params: routed_params,
        };
        let decision = self
            .responder
            .as_ref()
            .map(|responder| responder.answer(request));
        let shared = Arc::clone(self);
        Box::pin(async move {
            let _reservation = reservation;
            tokio::select! {
                biased;
                () = shared.retired.cancelled() => {}
                () = withdrawn.cancelled() => {}
                () = shared.answer_routed_request(key, id, method, decision) => {}
            }
        })
    }

    // A resolution belongs only to this connection and conversation. Compare JSON values
    // so the string "7" cannot withdraw numeric 7, even with alternate string escapes.
    pub(super) fn resolve_ask(&self, params: &RawValue) {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Resolution {
            thread_id: String,
            request_id: Value,
        }
        let Some(resolved) = read_codex_object::<Resolution>(params.get()) else {
            return;
        };
        self.withdraw_asks(&resolved.thread_id, |id, _| {
            read_member::<Value>(Some(id)).as_ref() == Some(&resolved.request_id)
        });
    }

    // A delayed decision cannot revive a question Codex has already resolved.
    async fn answer_routed_request(
        &self,
        key: String,
        id: Arc<RawValue>,
        method: CodexRoutedMethod,
        decision: Option<BoxFuture<'static, Result<CodexServerRequestDecision, DriverError>>>,
    ) {
        let mut observer = None;
        let result = match decision {
            None => {
                CodexTransportDiagnostic::UnroutedServerRequestRefused {
                    method: method.method().to_owned(),
                }
                .report();
                method.compose_unadjudicated_result(CodexUnadjudicatedAsk::NoResponder)
            }
            Some(decision) => match decision.await {
                Ok(CodexServerRequestDecision::Held { on_held, on_sent }) => {
                    let mut state = self.lock_state();
                    let Some(held) = state.held.get_mut(&key) else {
                        return;
                    };
                    held.on_sent = on_sent;
                    held.ready = true;
                    drop(state);
                    if let Some(on_held) = on_held {
                        on_held();
                    }
                    return;
                }
                Ok(CodexServerRequestDecision::Answer { answer, on_sent }) => {
                    observer = on_sent;
                    let result = {
                        let state = self.lock_state();
                        let Some(held) = state.held.get(&key) else {
                            return;
                        };
                        method.compose_answer_result(&held.params, &answer)
                    };
                    result.unwrap_or_else(|| {
                        refuse_undecided(
                            method,
                            "The daemon's answer does not fit this request.".into(),
                        )
                    })
                }
                Err(error) => refuse_undecided(method, Box::new(error)),
            },
        };
        match self.send_answer(&key, &id, method, result).await {
            Ok((sent, _)) => {
                if let Some(on_sent) = observer {
                    on_sent(sent);
                }
            }
            Err(error) if self.lock_state().held.contains_key(&key) => {
                self.failed_automatic_answer(method.method(), error);
            }
            Err(_) => {} // Already withdrawn or disconnected.
        }
    }

    // Sends one answer within the largest message the service takes, measured on its encoded
    // bytes. An answer past it becomes the method's refusal, never a cut answer, and a refusal
    // past it too sends nothing.
    async fn send_answer(
        &self,
        key: &str,
        id: &RawValue,
        method: CodexRoutedMethod,
        result: Value,
    ) -> Result<(Value, bool), CodexError> {
        let text = encode_answer(id, &result)?;
        let limit = self.sent_message_byte_limit;
        if text.len() <= limit {
            self.write_answer(method.method(), text, Outgoing::Held(key))
                .await?;
            return Ok((result, true));
        }
        report_oversized_answer(method, text.len(), limit);
        let refusal = method.compose_refused_result(CODEX_OUTBOUND_ANSWER_TOO_LARGE_REASON);
        let text = encode_answer(id, &refusal)?;
        if text.len() > limit {
            report_oversized_answer(method, text.len(), limit);
            return Err(CodexError::Transport {
                detail: "Even a refusal would exceed the connection's message limit.".to_owned(),
                cause: None,
            });
        }
        self.write_answer(method.method(), text, Outgoing::Held(key))
            .await?;
        Ok((refusal, false))
    }
}

/// A held ask as the connection lets go of it, with the conversation it names.
pub(super) fn read_dropped_request(
    request_id: String,
    held: &HeldServerRequest,
) -> CodexForgottenRequest {
    let thread_id = read_codex_object::<AskConversation>(held.params.get())
        .and_then(|names| read_member::<String>(names.thread_id.as_deref()));
    CodexForgottenRequest {
        request_id,
        ask_kind: held.method.classify_ask(&held.params),
        thread_id: thread_id.filter(|thread_id| !thread_id.is_empty()),
    }
}

impl Drop for AnsweringHeldRequest<'_> {
    fn drop(&mut self) {
        let mut state = self.shared.lock_state();
        if state.answering.remove(self.request_id)
            && let Some(held) = state.held.get_mut(self.request_id)
        {
            held.on_sent = self.on_sent.take();
        }
    }
}

// Most replays use identical bytes. Compare parsed JSON only for alternate spellings.
fn same_json(left: &RawValue, right: &RawValue) -> bool {
    left.get() == right.get()
        || read_member::<Value>(Some(left))
            .is_some_and(|value| read_member::<Value>(Some(right)).as_ref() == Some(&value))
}

// The method's refusal for an ask its responder did not decide, the failure reported and its
// words, bounded, the refusal's reason.
fn refuse_undecided(method: CodexRoutedMethod, error: Box<dyn Error + Send + Sync>) -> Value {
    let detail = bound_failure_detail(&describe_error(&*error), RESPONDER_FAILURE_FALLBACK.clone());
    CodexTransportDiagnostic::ServerRequestResponderFailed {
        method: method.method().to_owned(),
        error,
    }
    .report();
    method.compose_unadjudicated_result(CodexUnadjudicatedAsk::ResponderFailed {
        detail: detail.as_str(),
    })
}

fn encode_answer(id: &RawValue, result: &Value) -> Result<String, CodexError> {
    serde_json::to_string(&OutboundResult {
        jsonrpc: JSON_RPC_VERSION,
        id,
        result,
    })
    .map_err(encoding_failure)
}

fn encoding_failure(error: serde_json::Error) -> CodexError {
    CodexError::Transport {
        detail: "An answer to the Codex service could not be encoded.".to_owned(),
        cause: Some(Box::new(error)),
    }
}

fn report_answer_write_failure(method: &str, error: CodexError) {
    CodexTransportDiagnostic::ServerRequestAnswerWriteFailed {
        method: method.to_owned(),
        error: Box::new(error),
    }
    .report();
}

fn report_oversized_answer(method: CodexRoutedMethod, encoded_bytes: usize, limit: usize) {
    CodexTransportDiagnostic::ServerRequestAnswerOversized {
        method: method.method().to_owned(),
        encoded_bytes,
        limit,
    }
    .report();
}
