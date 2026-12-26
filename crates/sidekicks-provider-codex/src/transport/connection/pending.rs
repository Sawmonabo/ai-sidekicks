//! Reserve and settle outbound requests, including their provider file reads.

use tokio::sync::{Notify, oneshot};
use tokio::time::Instant;

use super::{
    CodexAnswerHook, CodexError, ConnectionShared, ConnectionState, PendingRequest,
    PendingRequestSlot, RequestAnswer, ThreadInputs, permits_recording,
};
use crate::session::state::CODEX_THREAD_FRAME_ROUTER_CONFIG;

impl PendingRequestSlot<'_> {
    /// A reply already accepted by the reader owns its ordered callback.
    pub(super) fn withdraw(&self) -> bool {
        self.shared
            .lock_state()
            .withdraw(self.request_id, &self.shared.abandoned_load)
    }
}

impl Drop for PendingRequestSlot<'_> {
    fn drop(&mut self) {
        self.withdraw();
    }
}

impl ConnectionShared {
    /// Assign an id to a request and its inputs until settlement or disconnect.
    pub(super) fn reserve_request(
        &self,
        method: &str,
        answer_sender: oneshot::Sender<RequestAnswer>,
        on_answered: Option<CodexAnswerHook>,
        loads_thread: bool,
        inputs: Option<ThreadInputs>,
    ) -> Result<PendingRequestSlot<'_>, CodexError> {
        let mut state = self.lock_state();
        if let Some(reason) = &state.close_reason {
            return Err(CodexError::Transport {
                detail: format!(
                    "Cannot send \"{method}\": the Codex service connection is closed: {reason}"
                ),
                cause: None,
            });
        }
        // Abandoned loads still need their input hold until Codex answers.
        // Bound retained wire ids without reserving any inbound callback slots.
        if inputs.is_some()
            && state
                .pending
                .values()
                .filter(|slot| slot.inputs.is_some())
                .count()
                >= CODEX_THREAD_FRAME_ROUTER_CONFIG.max_pending_hold_frames
        {
            return Err(CodexError::Transport {
                detail: "Too many Codex conversations are waiting to load.".to_owned(),
                cause: None,
            });
        }
        let request_id = state.next_request_id;
        state.next_request_id += 1;
        state.pending.insert(
            request_id,
            PendingRequest {
                is_private: !permits_recording(method),
                loads_thread,
                inputs,
                answer_sender,
                sent_at: None,
                on_answered,
            },
        );
        Ok(PendingRequestSlot {
            shared: self,
            request_id,
        })
    }

    /// An unrelated frame cannot extend the deadline of a sent, abandoned
    /// load. Let an ordered answer win until the instant we retire the socket.
    pub(super) async fn close_on_lost_load(&self) {
        loop {
            let deadline = {
                let state = self.lock_state();
                let next = state
                    .pending
                    .values()
                    .filter(|slot| !slot.loads_thread && slot.sent_at.is_some())
                    .filter_map(|slot| slot.inputs.as_ref().map(|inputs| inputs.deadline))
                    .min();
                if next.is_some_and(|deadline| deadline <= Instant::now()) {
                    self.fail_locked(
                        state,
                        "Codex did not finish loading a conversation in time.",
                    );
                    return;
                }
                next
            };
            if let Some(deadline) = deadline {
                tokio::select! {
                    () = self.abandoned_load.notified() => {}
                    () = tokio::time::sleep_until(deadline) => {}
                }
            } else {
                self.abandoned_load.notified().await;
            }
        }
    }

    /// Report the first expired request since the last service frame.
    pub(super) fn withdraw_timed_out(&self, request_id: u64) -> bool {
        let mut state = self.lock_state();
        if !state.pending.contains_key(&request_id) {
            return false;
        }
        if state.close_reason.is_none() && !state.is_awaiting_answer {
            state.is_awaiting_answer = true;
            let last_frame_at = state.last_frame_at;
            let silent_for = state
                .pending
                .values()
                .filter_map(|pending| pending.sent_at.map(|(_, at)| at))
                .min()
                .map_or_default(|oldest_sent_at| {
                    let silent_since = last_frame_at.map_or(oldest_sent_at, |last_frame_at| {
                        last_frame_at.max(oldest_sent_at)
                    });
                    Instant::now().saturating_duration_since(silent_since)
                });
            self.events.request_timed_out(silent_for);
        }
        state.withdraw(request_id, &self.abandoned_load)
    }
}

impl ConnectionState {
    // Once queued, a load may still be reading its files after cancellation.
    // Leave the hold with the wire id until the answer or socket close. Suppress
    // callbacks for that withdrawn request just as for an ordinary withdrawal.
    fn withdraw(&mut self, id: u64, wake: &Notify) -> bool {
        let Some(request) = self.pending.get_mut(&id) else {
            return false;
        };
        if request.inputs.is_some() && request.sent_at.is_some() {
            request.is_private = true;
            request.on_answered = None;
            if request.loads_thread {
                request.loads_thread = false;
                wake.notify_one();
            }
        } else {
            self.pending.remove(&id);
        }
        true
    }
}
