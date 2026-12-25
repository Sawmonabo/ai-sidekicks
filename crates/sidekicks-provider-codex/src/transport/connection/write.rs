//! Delivery on one serialized WebSocket writer. A queued message may reach the
//! service even when its flush fails, times out or loses the waiting caller.

use std::future::{pending, poll_fn};
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::Poll;
use std::time::Duration;

use sidekicks_contracts::jsonrpc::message::JsonRpcId;
use sidekicks_contracts::run::id::RunId;
use tokio::sync::MutexGuard;
use tokio::time::Instant;

use super::{CODEX_REQUEST_TIMEOUT, ConnectionShared, ServiceMessageWriter};
use crate::session::errors::{CodexError, CodexUnansweredCause};

/// An outbound frame's reservation, completed under the same lock as the write.
#[derive(Clone, Copy)]
pub(super) enum Outgoing<'a> {
    Notification,
    Request {
        id: u64,
        turn: Option<(RunId, &'a AtomicBool)>,
    },
    Held(&'a str),
    Automatic(&'a JsonRpcId),
}

struct Delivery<'a> {
    connection: &'a ConnectionShared,
    queued: AtomicBool,
    writer: MutexGuard<'a, Option<Box<dyn ServiceMessageWriter>>>,
}

impl Drop for Delivery<'_> {
    fn drop(&mut self) {
        // A later flush could deliver the previous message. Retire the socket
        // and its held questions before any other writer can use it.
        if self.queued.load(Ordering::Relaxed) {
            self.writer.take();
            self.connection
                .handle_socket_closed("The Codex connection closed during delivery of a message.");
        }
    }
}

impl ConnectionShared {
    /// Sends an answer before the request deadline, checking any held delivery
    /// under the writer lock. Fails if the service or the caller withdrew it.
    pub(super) async fn write_answer(
        &self,
        method: &str,
        text: String,
        reply: Outgoing<'_>,
    ) -> Result<(), CodexError> {
        let deadline = Instant::now() + CODEX_REQUEST_TIMEOUT;
        self.send_text(method, text, reply, deadline, CODEX_REQUEST_TIMEOUT)
            .await
    }

    /// Writes one message. Transport failures before queueing leave an ask
    /// available for another answer. Uncertain delivery is never replayed.
    pub(super) async fn send_text(
        &self,
        method: &str,
        text: String,
        outgoing: Outgoing<'_>,
        deadline: Instant,
        timeout: Duration,
    ) -> Result<(), CodexError> {
        let closed = || CodexError::Transport {
            detail: format!("Cannot send \"{method}\". {}", self.close_reason()),
            cause: None,
        };
        let late = || CodexError::Transport {
            detail: format!("The deadline for sending \"{method}\" passed before it was sent."),
            cause: None,
        };
        let withdrawn = || CodexError::Transport {
            detail: "Codex withdrew the request before the answer was sent.".to_owned(),
            cause: None,
        };
        let lifetime = match outgoing {
            Outgoing::Held(key) => {
                let state = self.lock_state();
                Some(state.held.get(key).ok_or_else(withdrawn)?.withdrawn.clone())
            }
            _ => None,
        };
        let withdrawal = async {
            match &lifetime {
                Some(token) => token.cancelled().await,
                None => pending().await,
            }
        };
        tokio::pin!(withdrawal);
        if Instant::now() >= deadline {
            return Err(late());
        }
        let writer = tokio::select! {
            biased;
            () = self.retired.cancelled() => return Err(closed()),
            () = &mut withdrawal => return Err(withdrawn()),
            () = tokio::time::sleep_until(deadline) => return Err(late()),
            writer = self.writer.lock() => writer,
        };
        let mut delivery = Delivery {
            connection: self,
            queued: AtomicBool::new(false),
            writer,
        };
        let writer = delivery.writer.as_mut().ok_or_else(closed)?;
        let cause = {
            let mut send = writer.send_text(method, text, &delivery.queued);
            // A replacement reserves its delivery under this same lock. Check and poll as
            // one operation, never holding the lock while a slow flush is pending.
            let write = poll_fn(|context| {
                let mut state = self.lock_state();
                if Instant::now() >= deadline
                    || state.close_reason.is_some()
                    || self.retired.is_cancelled()
                    || matches!(outgoing, Outgoing::Held(key) if !state.held.contains_key(key))
                {
                    return Poll::Ready(None);
                }
                if let Outgoing::Request {
                    turn: Some((run_id, stop)),
                    ..
                } = outgoing
                    && !delivery.queued.load(Ordering::Relaxed)
                    && stop.load(Ordering::Acquire)
                {
                    return Poll::Ready(Some(Err(CodexError::TurnWithdrawn { run_id })));
                }
                let result = send.as_mut().poll(context);
                let sent = matches!(result, Poll::Ready(Ok(())));
                let queued = delivery.queued.load(Ordering::Relaxed);
                match outgoing {
                    Outgoing::Request { id, .. } if sent || queued => {
                        let written = state.written + 1;
                        if let Some(request) = state.pending.get_mut(&id)
                            && request.sent_at.is_none()
                        {
                            request.sent_at = Some((written, Instant::now()));
                            state.written = written;
                        }
                    }
                    Outgoing::Automatic(id) if sent => {
                        state.automatic.remove(id);
                    }
                    Outgoing::Held(key) if sent => {
                        let completed = state.held.remove(key);
                        drop(state);
                        drop(completed);
                    }
                    Outgoing::Held(key) if queued => {
                        if let Some(ask) = state.held.get_mut(key) {
                            ask.flushing = true;
                        }
                    }
                    _ => {}
                }
                result.map(Some)
            });
            tokio::select! {
                biased;
                () = self.retired.cancelled() => CodexUnansweredCause::ConnectionClosed {
                    reason: self.close_reason(),
                },
                () = &mut withdrawal => CodexUnansweredCause::ConnectionClosed {
                    reason: "Codex withdrew the request while the answer was being sent.".to_owned(),
                },
                () = tokio::time::sleep_until(deadline) => CodexUnansweredCause::Deadline { timeout },
                result = write => match result {
                    Some(result) => return result,
                    None if Instant::now() >= deadline => CodexUnansweredCause::Deadline { timeout },
                    None => CodexUnansweredCause::ConnectionClosed {
                        reason: "The Codex request is no longer open.".to_owned(),
                    },
                },
            }
        };
        if delivery.queued.load(Ordering::Relaxed) {
            Err(CodexError::Unanswered {
                method: method.to_owned(),
                cause,
            })
        } else if self.retired.is_cancelled() {
            Err(closed())
        } else if lifetime.as_ref().is_some_and(|token| token.is_cancelled()) {
            Err(withdrawn())
        } else {
            Err(late())
        }
    }
}
