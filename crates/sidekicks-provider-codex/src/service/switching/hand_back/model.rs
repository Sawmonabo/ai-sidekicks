//! Codex acknowledges a key without sending it to the model. Pair a failed request hook
//! with its turn's final typed error. Retry notifications and the hook's error text
//! cannot identify a rejected login.

use std::sync::Arc;

use serde::Deserialize;
use serde_json::Value;
use serde_json::value::RawValue;
use sidekicks_provider::driver::contract::account::FirstRequestAfterMove;
use sidekicks_std::mutex_lock::lock;
use tokio_util::sync::CancellationToken;

use super::{CarriedSignIn, CodexService, CodexSwitchingAccount};
use crate::app_server_protocol::{ERROR_METHOD, TURN_COMPLETED_METHOD};
use crate::delivery::memory::is_codex_http_unauthorized;
use crate::service::supervisor::running_turns::CodexRequestAttempt;
use crate::transport::connection::read_codex_object;

/// Evidence delivered in admission order under the service's routing lock.
#[derive(Clone, Copy)]
pub(in crate::service) enum KeyRequest<'a> {
    /// A foreground attempt admitted on the built-in `OpenAI` provider.
    Started(&'a CodexRequestAttempt),
    /// The matching post-hook and its status.
    Finished(&'a CodexRequestAttempt, Option<&'a str>),
    /// A turn error or completion on the same provider.
    Turn {
        thread: &'a str,
        method: &'a str,
        params: &'a RawValue,
    },
    /// The thread unloaded or its effective provider changed.
    Lost(&'a str),
}

pub(super) struct KeyCheck {
    superseded: CancellationToken,
    settled: CancellationToken,
    attempt: Option<CodexRequestAttempt>,
    failed: bool,
}

enum Outcome {
    Ran,
    Refused,
    Unobserved,
}

impl KeyCheck {
    pub(super) fn new(superseded: CancellationToken) -> Self {
        Self {
            superseded,
            settled: CancellationToken::new(),
            attempt: None,
            failed: false,
        }
    }

    pub(super) fn watch(&self) -> (CancellationToken, CancellationToken) {
        (self.settled.clone(), self.superseded.clone())
    }

    fn observe(&mut self, evidence: KeyRequest<'_>) -> Option<Outcome> {
        match evidence {
            KeyRequest::Started(attempt) => {
                if let Some(first) = &self.attempt {
                    if first.thread_id != attempt.thread_id {
                        return None;
                    }
                    // A different request on this thread makes a subsequent error ambiguous.
                    if !attempt.retries(first) {
                        return Some(Outcome::Unobserved);
                    }
                }
                self.attempt = Some(attempt.clone());
                self.failed = false;
                None
            }
            KeyRequest::Finished(attempt, status) => {
                if self.attempt.as_ref()? != attempt {
                    return None;
                }
                match status {
                    Some("completed") => Some(Outcome::Ran),
                    Some("failed") => {
                        self.failed = true;
                        None
                    }
                    _ => Some(Outcome::Unobserved),
                }
            }
            KeyRequest::Turn {
                thread,
                method,
                params,
            } => {
                let attempt = self.attempt.as_ref()?;
                if attempt.thread_id != thread {
                    return None;
                }
                let error = match method {
                    ERROR_METHOD => {
                        let frame = read_codex_object::<RequestError>(params.get())?;
                        if frame.turn_id != attempt.turn_id || frame.will_retry {
                            return None;
                        }
                        frame.error
                    }
                    TURN_COMPLETED_METHOD => {
                        let turn = read_codex_object::<Completion>(params.get())?.turn;
                        if turn.id != attempt.turn_id {
                            return None;
                        }
                        if turn.status.as_deref() != Some("failed") {
                            return Some(Outcome::Unobserved);
                        }
                        turn.error
                    }
                    _ => return None,
                };
                Some(
                    if self.failed && is_codex_http_unauthorized(error.as_ref()) {
                        Outcome::Refused
                    } else {
                        Outcome::Unobserved
                    },
                )
            }
            KeyRequest::Lost(thread) => {
                (self.attempt.as_ref()?.thread_id == thread).then_some(Outcome::Unobserved)
            }
        }
    }
}

impl Drop for KeyCheck {
    fn drop(&mut self) {
        self.settled.cancel();
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RequestError {
    turn_id: String,
    will_retry: bool,
    error: Option<Value>,
}

#[derive(Deserialize)]
struct Completion {
    turn: CompletedTurn,
}

#[derive(Deserialize)]
struct CompletedTurn {
    id: String,
    status: Option<String>,
    error: Option<Value>,
}

impl CodexSwitchingAccount {
    /// Claim the same window that admitted the request. Only the first definitive outcome
    /// can start a hand-back, even when Codex repeats the error on turn completion.
    pub(in crate::service) fn observe_key_request(
        &self,
        service: &CodexService,
        evidence: KeyRequest<'_>,
    ) {
        let Ok(connection) = service.connection() else {
            return;
        };
        if !self.serves_connection(service, &connection) {
            return;
        }
        let (window, outcome, superseded) = {
            let mut carried = lock(&self.carried);
            let Some(login) = carried.as_mut() else {
                return;
            };
            if !matches!(login.sign_in, CarriedSignIn::ApiKey) {
                return;
            }
            let mut slot = lock(&self.windows.0);
            let Some(window) = slot.open.as_mut() else {
                return;
            };
            if window.to != login.provider_account_id
                || !std::ptr::eq(window.service.as_ptr(), service)
                || !window.connection.ptr_eq(&Arc::downgrade(&connection))
            {
                return;
            }
            let Some(check) = &mut window.model else {
                return;
            };
            let Some(outcome) = check.observe(evidence) else {
                return;
            };
            if check.superseded.is_cancelled() {
                return;
            }
            if matches!(outcome, Outcome::Refused) {
                login.rejected = true;
            }
            let superseded = check.superseded.clone();
            let window = slot.open.take().expect("the checked window is still held");
            (window, outcome, superseded)
        };
        match outcome {
            Outcome::Ran => window.settle(FirstRequestAfterMove::Ran),
            Outcome::Unobserved => window.settle(FirstRequestAfterMove::Unobserved),
            Outcome::Refused => {
                if let Some(restore) = self.queue_hand_back(window, superseded) {
                    restore();
                }
            }
        }
    }
}
