//! A hook answer is delivered when the same process replays that answer. Never wait for
//! this on the session task: the echo and a withdrawal can both race the stdin write.

use std::sync::{Arc, Mutex};

use serde::Deserialize;
use sidekicks_provider::port::session_message_reading_publisher::{
    NoteEcho, NoteProof, NoteReceipt,
};
use sidekicks_std::mutex_lock::lock;

use super::ClaudeControlOutcome;
use crate::session::arrivals::{ClaudeArrivalSender, ClaudeSessionArrival};

/// Shared only by the reader and the answer to this occurrence of a request id.
#[derive(Clone, Default)]
pub(crate) struct ClaudeNoteEcho(Arc<Mutex<EchoState>>);

#[derive(Default)]
struct EchoState {
    closed: bool,
    pending: Option<PendingEcho>,
}

struct PendingEcho {
    event: &'static str,
    digest: String,
    arrivals: ClaudeArrivalSender,
    settle: NoteEcho,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct HookAnswer {
    hook_specific_output: Context,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Context {
    hook_event_name: String,
    additional_context: String,
}

impl ClaudeNoteEcho {
    /// Register the proof before writing any bytes. A retired request cannot take a new batch.
    pub(crate) fn expect(
        &self,
        arrivals: &ClaudeArrivalSender,
        event: &'static str,
        words: &str,
        settle: NoteEcho,
    ) -> bool {
        let mut state = lock(&self.0);
        if state.closed || state.pending.is_some() {
            return false;
        }
        state.pending = Some(PendingEcho {
            event,
            digest: NoteProof::digest(words),
            arrivals: arrivals.clone(),
            settle,
        });
        true
    }

    /// The writer knows no bytes left the driver. Even an already queued withdrawal loses.
    pub(crate) fn unsent(&self) {
        lock(&self.0).pending = None;
    }

    /// Retire this occurrence on echo, replacement, cancellation or exit, before the session's exit.
    pub(crate) fn close(&self, outcome: Option<&ClaudeControlOutcome>) {
        let mut state = lock(&self.0);
        state.closed = true;
        let Some(pending) = state.pending.as_ref() else {
            return;
        };
        let receipt = if let Some(ClaudeControlOutcome::Success(answer)) = outcome
            && let Some(raw) = &answer.response
            && let Ok(answer) = serde_json::from_str::<HookAnswer>(raw.get())
            && answer.hook_specific_output.hook_event_name == pending.event
            && NoteProof::digest(&answer.hook_specific_output.additional_context) == pending.digest
        {
            NoteReceipt::Accepted
        } else {
            NoteReceipt::Unconfirmed
        };
        // The task handles this only after it finishes writing the answer and checking for
        // a definitive zero-byte failure. The reader remains free to take other replies.
        let echo = self.clone();
        pending
            .arrivals
            .push(ClaudeSessionArrival::NoteEcho(Box::pin(async move {
                let pending = lock(&echo.0).pending.take();
                if let Some(pending) = pending {
                    (pending.settle)(receipt).await;
                }
            })));
    }
}
