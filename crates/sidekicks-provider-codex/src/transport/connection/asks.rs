//! The requests a Codex service sends the daemon on one connection: each routed ask answered
//! through the responder or held for the person, a token refresh answered through the refresher,
//! every other request answered `-32601`, and the held asks answered, found and let go of by their
//! request id.

use std::error::Error;
use std::sync::{Arc, LazyLock};

use futures::future::BoxFuture;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use serde_json::value::RawValue;
use sidekicks_contracts::provider::driver::length_limits::PROVIDER_FAILURE_DETAIL_MAX_LEN;
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_provider::driver::contract::error::{DriverError, bound_failure_detail};
use sidekicks_std::error_description::describe_error;

use crate::account::token_refresh::CodexTokenRefreshAnswer;
use crate::app_server_protocol::ACCOUNT_CHATGPT_AUTH_TOKENS_REFRESH_METHOD;
use crate::server_requests::{
    CODEX_OUTBOUND_ANSWER_TOO_LARGE_REASON, CodexAnswerSent, CodexInboundServerRequest,
    CodexRoutedMethod, CodexServerRequestAnswer, CodexServerRequestDecision, CodexTokenRefresher,
    CodexUnadjudicatedAsk, compose_token_refresh_refusal, compose_unrouted_request_error,
    is_codex_server_request_method,
};
use crate::session::errors::CodexError;
use crate::transport::connection::{
    CodexAppServerConnection, CodexForgottenRequest, ConnectionShared, JSON_RPC_VERSION,
    read_codex_object, read_member,
};
use crate::transport::diagnostics::CodexTransportDiagnostic;

/// Stands in for a responder failure that carries no words, as the refusal's reason.
static RESPONDER_FAILURE_FALLBACK: LazyLock<FreeFormText<PROVIDER_FAILURE_DETAIL_MAX_LEN>> =
    LazyLock::new(|| {
        FreeFormText::new("The daemon's answer to this request failed.".to_owned())
            .expect("the fallback is non-blank and within the cap")
    });

/// A routed ask reserved before handing it to the session.
pub(super) struct HeldServerRequest {
    /// The service's id, echoed as sent.
    id: Arc<RawValue>,
    /// The routed method.
    method: CodexRoutedMethod,
    /// The ask's params as sent.
    params: Box<RawValue>,
    /// True only after intake has attributed the ask to its run.
    ready: bool,
    /// Present until a write succeeds or the ask is withdrawn.
    on_sent: Option<CodexAnswerSent>,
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
    /// does), and as a send fails otherwise, the ask staying held for another answer.
    /// A substituted refusal closes the card and reports the undelivered answer.
    pub(crate) async fn answer_held_request(
        &self,
        request_id: &str,
        answer: &CodexServerRequestAnswer,
    ) -> Result<(), CodexError> {
        let (id, method, result, on_sent) = {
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
        let held = self.shared.lock_state().held.remove(request_id);
        if !delivered && let Some(held) = held {
            self.shared
                .events
                .held_requests_dropped(vec![read_dropped_request(request_id.to_owned(), &held)]);
        }
        if let Some(on_sent) = answering.on_sent.take() {
            on_sent(sent);
        }
        if !delivered {
            return Err(CodexError::Transport {
                detail: CODEX_OUTBOUND_ANSWER_TOO_LARGE_REASON.to_owned(),
                cause: None,
            });
        }
        Ok(())
    }

    /// Whether the connection still holds this delivery, including during intake.
    pub(crate) fn holds_request(&self, key: &str) -> bool {
        self.shared.lock_state().held.contains_key(key)
    }

    /// Retires only this delivery, independent of any later use of the provider id.
    pub(crate) fn forget_held_request(&self, key: &str) {
        let mut state = self.shared.lock_state();
        state.answering.remove(key);
        state.held.remove(key);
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
        let dropped: Vec<_> = state
            .held
            .extract_if(|_, held| {
                read_codex_object::<AskConversation>(held.params.get()).is_some_and(|names| {
                    read_member::<String>(names.thread_id.as_deref()).as_deref() == Some(thread_id)
                        && matches(&held.id, &names)
                })
            })
            .map(|(request_id, held)| CodexForgottenRequest {
                request_id,
                ask_kind: held.method.classify_ask(&held.params),
                thread_id: Some(thread_id.to_owned()),
            })
            .collect();
        for ask in &dropped {
            state.answering.remove(&ask.request_id);
        }
        dropped
    }

    // Answers a request outside the routed table `-32601`, known to the protocol or not: an error
    // cannot be read as consent, and silence would hang the turn.
    pub(super) async fn refuse_unrouted_request(
        self: Arc<Self>,
        id: Box<RawValue>,
        method: String,
    ) {
        CodexTransportDiagnostic::UnhandledServerRequest {
            is_in_protocol: is_codex_server_request_method(&method),
            method: method.clone(),
        }
        .report();
        let unrouted_error = compose_unrouted_request_error();
        let sent = match serde_json::to_string(&OutboundError {
            jsonrpc: JSON_RPC_VERSION,
            id: &id,
            error: &unrouted_error,
        }) {
            Ok(text) => self.send_text(&method, text, None).await,
            Err(error) => Err(encoding_failure(error)),
        };
        if let Err(error) = sent {
            report_answer_write_failure(&method, error);
        }
    }

    // Answers a token refresh with the tokens `refresher` answers, or the one fixed refusal. The
    // encoded answer holds a token, so it is written and never logged; a failed write is reported
    // by the method alone.
    pub(super) async fn answer_token_refresh(
        self: Arc<Self>,
        id: Box<RawValue>,
        refresher: Arc<dyn CodexTokenRefresher>,
    ) {
        let encoded = match refresher.refresh_tokens().await {
            Some(tokens) => serde_json::to_string(&OutboundResult {
                jsonrpc: JSON_RPC_VERSION,
                id: &id,
                result: &CodexTokenRefreshAnswer::from(&tokens),
            }),
            None => serde_json::to_string(&OutboundError {
                jsonrpc: JSON_RPC_VERSION,
                id: &id,
                error: &compose_token_refresh_refusal(),
            }),
        };
        let sent = match encoded {
            Ok(text) => {
                self.send_text(ACCOUNT_CHATGPT_AUTH_TOKENS_REFRESH_METHOD, text, None)
                    .await
            }
            Err(error) => Err(encoding_failure(error)),
        };
        if let Err(error) = sent {
            report_answer_write_failure(ACCOUNT_CHATGPT_AUTH_TOKENS_REFRESH_METHOD, error);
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
        let request = CodexInboundServerRequest {
            request_id: key.clone(),
            method,
            ask_kind: method.classify_ask(&params),
            params: params.clone(),
        };
        let id: Arc<RawValue> = Arc::from(id);
        let replaced = {
            let mut state = self.lock_state();
            if state.close_reason.is_some() {
                return Box::pin(std::future::ready(()));
            }
            // A resume can replay the exact same pending ask on this socket. Its existing
            // card owns the answer. A different ask reusing the id retires that delivery.
            let previous = state.held.iter().find(|(_, held)| same_json(&held.id, &id));
            let replaced = if let Some((prior, held)) = previous {
                if held.method == method && same_json(&held.params, &params) {
                    return Box::pin(std::future::ready(()));
                }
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
                    id: Arc::clone(&id),
                    method,
                    params,
                    ready: false,
                    on_sent: None,
                },
            );
            replaced
        };
        if let Some(replaced) = replaced {
            self.events.held_requests_dropped(vec![replaced]);
        }
        let decision = self
            .responder
            .as_ref()
            .map(|responder| responder.answer(request));
        Box::pin(Arc::clone(self).answer_routed_request(key, id, method, decision))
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
        self: Arc<Self>,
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
        let written = self.send_answer(&key, &id, method, result).await;
        self.lock_state().held.remove(&key);
        match written {
            Ok((sent, _)) => {
                if let Some(on_sent) = observer {
                    on_sent(sent);
                }
            }
            Err(error) => report_answer_write_failure(method.method(), error),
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
            self.send_text(method.method(), text, Some(key)).await?;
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
        self.send_text(method.method(), text, Some(key)).await?;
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
