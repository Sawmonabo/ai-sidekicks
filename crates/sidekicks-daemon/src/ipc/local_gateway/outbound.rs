//! The calls the daemon sends a client on that client's own connection. Their ids are the daemon's
//! own, apart from the client's: every reply a client sends answers one of them, since the daemon
//! answers the client's requests and never replies to its own. At most `MAX_CALLS_IN_FLIGHT` wait
//! at once, and the connection's close fails every one still waiting with one error.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use bytes::Bytes;
use serde_json::value::RawValue;
use sidekicks_contracts::jsonrpc::message::{
    JsonRpcError, JsonRpcId, JsonRpcMessage, MAX_CALLS_IN_FLIGHT,
};
use sidekicks_std::mutex_lock::lock;
use tokio::sync::{Semaphore, oneshot};

use super::writer::{MessageEncodeError, Outbox, encode_message};

/// A client's answer to a call the daemon sent: its result with the result's attachments, or the
/// error it answered with.
pub(crate) type OutboundAnswer = Result<OutboundResult, JsonRpcError>;

/// The result a client answered a daemon's call with.
pub(crate) struct OutboundResult {
    /// The result's JSON, read by the method's contract.
    pub(crate) result: Box<RawValue>,
    /// The binary members the result's JSON points at.
    pub(crate) attachments: Vec<Bytes>,
}

/// Why a call the daemon sent a client got no result.
#[derive(Debug, thiserror::Error)]
pub(crate) enum OutboundCallError {
    /// The connection closed before the client answered, or had closed already.
    #[error("the connection closed before the client answered")]
    ConnectionClosed,
    /// The client answered with an error.
    #[error("the client answered with an error: {}", .0.message)]
    Answered(JsonRpcError),
    /// The caller withdrew the request while waiting for a free slot.
    #[error(transparent)]
    Refused(Box<dyn std::error::Error + Send + Sync>),
    /// The request could not be written for the wire.
    #[error(transparent)]
    Encode(#[from] MessageEncodeError),
}

/// The calls the daemon has sent one connection and not yet had answered.
pub(crate) struct OutboundCalls {
    outbox: Arc<Outbox>,
    /// One permit per call waiting; closed as the connection closes.
    in_flight: Arc<Semaphore>,
    state: Mutex<OutboundState>,
}

/// The daemon's id space on one connection and the calls waiting under it.
#[derive(Default)]
struct OutboundState {
    next_id: u64,
    pending: HashMap<u64, oneshot::Sender<OutboundAnswer>>,
    is_closed: bool,
}

/// Takes a call out of the waiting table when its caller stops waiting, so a dropped call holds
/// no entry; a reply that comes after is dropped.
struct PendingEntry<'calls> {
    calls: &'calls OutboundCalls,
    id: u64,
}

impl OutboundCalls {
    /// The calls of a connection whose messages go out through `outbox`, none sent yet.
    pub(crate) fn new(outbox: Arc<Outbox>) -> Self {
        Self {
            outbox,
            in_flight: Arc::new(Semaphore::new(MAX_CALLS_IN_FLIGHT)),
            state: Mutex::new(OutboundState::default()),
        }
    }

    /// Sends `method` with `params` and their attachments to the client under the daemon's next id
    /// and waits for its answer; past `MAX_CALLS_IN_FLIGHT` waiting calls it waits for one to end
    /// first. Fails once the connection closes, when the client answers with an error, or when the
    /// request cannot be written.
    pub(crate) async fn call(
        &self,
        method: &str,
        params: Box<RawValue>,
        attachments: Vec<Bytes>,
        check: impl FnOnce() -> Result<(), OutboundCallError> + Send,
    ) -> Result<OutboundResult, OutboundCallError> {
        let Ok(_in_flight) = Arc::clone(&self.in_flight).acquire_owned().await else {
            return Err(OutboundCallError::ConnectionClosed);
        };
        let (sender, receiver) = oneshot::channel();
        let entry = {
            let mut state = lock(&self.state);
            if state.is_closed {
                return Err(OutboundCallError::ConnectionClosed);
            }
            let id = state.next_id;
            state.next_id += 1;
            state.pending.insert(id, sender);
            PendingEntry { calls: self, id }
        };
        let request = JsonRpcMessage::Request {
            machine_route: None,
            id: JsonRpcId::Number(entry.id.into()),
            method: method.to_owned(),
            params: Some(params),
            protocol_version: None,
        };
        let message = encode_message(&request, attachments)?;
        check()?;
        self.outbox.push_reply(message, None, None);
        let answer = receiver.await;
        drop(entry);
        match answer {
            Ok(Ok(result)) => Ok(result),
            Ok(Err(error)) => Err(OutboundCallError::Answered(error)),
            // Every sender is dropped unsent only as the connection's close takes the table.
            Err(_closed) => Err(OutboundCallError::ConnectionClosed),
        }
    }

    /// Hands a client's reply to the daemon's call waiting under `id`. A reply to a call the
    /// daemon issued but stopped waiting for is dropped and counts as settled, since an error
    /// under that id would read to the client as the answer to its own call of the same number.
    /// Answers `false` only for an id the daemon never issued, which the reader refuses as before.
    pub(crate) fn settle(&self, id: &JsonRpcId, answer: OutboundAnswer) -> bool {
        let JsonRpcId::Number(number) = id else {
            return false;
        };
        let Some(key) = number.as_u64() else {
            return false;
        };
        let sender = {
            let mut state = lock(&self.state);
            match state.pending.remove(&key) {
                Some(sender) => sender,
                None if key < state.next_id => {
                    tracing::debug!("A client answered a daemon's call no caller waits for");
                    return true;
                }
                None => return false,
            }
        };
        if sender.send(answer).is_err() {
            tracing::debug!("A client answered a daemon's call its caller stopped waiting for");
        }
        true
    }

    /// Fails every call still waiting with one error and refuses every later one; the
    /// connection's close runs it once its reading ends.
    pub(crate) fn fail_all(&self) {
        self.in_flight.close();
        let pending = {
            let mut state = lock(&self.state);
            state.is_closed = true;
            std::mem::take(&mut state.pending)
        };
        // Dropping each sender wakes its caller with `ConnectionClosed`.
        drop(pending);
    }
}

impl Drop for PendingEntry<'_> {
    fn drop(&mut self) {
        lock(&self.calls.state).pending.remove(&self.id);
    }
}
