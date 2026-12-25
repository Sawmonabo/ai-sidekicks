//! The queue reserves a physical id for each write and accepts provider replies
//! on the session's chain. The first write can use the queue item id. After a
//! withdrawal, the next hand needs a fresh id even within the same turn.

use std::collections::hash_map::Entry;
use std::error::Error;

use futures::future::BoxFuture;
use rusqlite::OptionalExtension;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::queue::{
    QueueItemDeliveryFailureCause, QueueItemId, QueueItemNotDeliveredReason,
};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::ports::{
    MessageDispatch, MessageGivenBackListener, MessageReceipt, MessageRefusedListener,
    MessageTakenListener,
};
use sidekicks_provider::driver::run_control::{RunToolBoundary, SteerTurnEndedError};
use sidekicks_session::queue_store::{QueueItemOutcome, QueueItemReader};
use sidekicks_store::database::connection::read_pool::ReadLength;
use tracing::Instrument as _;

use super::chain::ChainJob;
use super::run_end::failed_delivery;
use super::state::{HandReply, HandRoute, PendingReceipt};
use super::{DeliveryError, QueueDelivery};

impl QueueDelivery {
    /// At the queue's final idle check, either a receipt already has a
    /// tracked drain, or its provider's record will settle it on restart.
    pub(crate) fn close_receipts_if_idle(&self) -> bool {
        let mut state = self.lock_state();
        if !self.shared.tasks.is_empty() {
            return false;
        }
        state.receipts_closed = true;
        true
    }

    /// The run cannot pass its queue on until these receipts settle.
    pub(crate) fn has_pending_receipt(&self, run_id: RunId) -> bool {
        self.lock_state()
            .hands()
            .any(|(_, hand)| hand.run_id == run_id && hand.awaits_receipt())
    }

    /// Serialize a retry or cancellation with late admissions. A confirmed message
    /// is already taken, even while its admission write is waiting for a retry.
    pub(crate) async fn change_undelivered<T>(
        &self,
        session_id: SessionId,
        item_id: QueueItemId,
        change: impl Future<Output = T>,
    ) -> Option<T> {
        self.run_between_hands(session_id, async {
            let taken = {
                let state = self.lock_state();
                state.checking_late(session_id, item_id)
                    || state.hand_of(&item_id).is_some_and(|hand| {
                        matches!(
                            hand.receipt,
                            Some(
                                PendingReceipt::Checking { .. }
                                    | PendingReceipt::Confirmed(HandReply::Taken(_))
                            )
                        )
                    })
            };
            if taken { None } else { Some(change.await) }
        })
        .await
    }

    /// Reserve once per hand. A run opening goes straight to the driver
    /// without a hand, and a brief sent alone has no queue row at all.
    async fn prepare_dispatch(
        &self,
        session_id: SessionId,
        item_id: QueueItemId,
    ) -> Result<MessageDispatch, DriverError> {
        let stale = || DriverError::Internal("the message's hand has changed".into());
        let number = {
            let state = self.lock_state();
            match state.hand_of(&item_id) {
                Some(hand) => {
                    if !hand.dispatched || hand.session_id != session_id || hand.is_confirmed() {
                        return Err(stale());
                    }
                    if let Some(provider_id) = hand.provider_id {
                        return Ok(MessageDispatch {
                            item_id,
                            provider_id,
                        });
                    }
                    // A held priority write may have lost its answer while
                    // this hand waited for its place in the driver.
                    if state.awaits_priority(hand.run_id) {
                        return Err(SteerTurnEndedError {
                            run_id: hand.run_id,
                        }
                        .into());
                    }
                    Some(hand.hand_number)
                }
                None => None,
            }
        };
        let previous = self
            .shared
            .deps
            .pool
            .read(ReadLength::Short, move |reader| {
                Ok::<_, DeliveryError>(
                    QueueItemReader::new(reader)
                        .dispatch_id(session_id, item_id)
                        .optional()?,
                )
            })
            .await
            .map_err(|error| DriverError::Internal(Box::new(error)))?;
        let Some(previous) = previous else {
            if number.is_some() {
                return Err(stale());
            }
            return Ok(MessageDispatch {
                item_id,
                provider_id: item_id,
            });
        };
        let provider_id = if previous.is_some() {
            QueueItemId::try_from(mint_uuid_v7()).expect("a minted UUID is a queue item id")
        } else {
            item_id
        };
        self.shared
            .deps
            .recorder
            .record_dispatch(session_id, item_id, previous, provider_id)
            .await
            .map_err(|error| DriverError::Internal(Box::new(error)))?;
        if let Some(number) = number
            && !self
                .lock_state()
                .bind_dispatch(item_id, number, provider_id)
        {
            return Err(stale());
        }
        Ok(MessageDispatch {
            item_id,
            provider_id,
        })
    }

    /// Resolve the exact write at restart. Some ids come from a peer's inbox,
    /// which has no queue row and uses its own id on the wire.
    async fn read_dispatches(
        &self,
        session_id: SessionId,
        items: Vec<QueueItemId>,
    ) -> Result<Vec<MessageDispatch>, DriverError> {
        self.shared
            .deps
            .pool
            .read(ReadLength::Short, move |reader| {
                let queue = QueueItemReader::new(reader);
                items
                    .into_iter()
                    .map(|item_id| {
                        let provider_id = queue
                            .dispatch_id(session_id, item_id)
                            .optional()?
                            .flatten()
                            .unwrap_or(item_id);
                        Ok::<_, DeliveryError>(MessageDispatch {
                            item_id,
                            provider_id,
                        })
                    })
                    .collect()
            })
            .await
            .map_err(|error: DeliveryError| DriverError::Internal(Box::new(error)))
    }

    fn push_reply(&self, session_id: SessionId, item_id: QueueItemId, reply: HandReply) {
        let mut state = self.lock_state();
        if state.receipts_closed {
            return;
        }
        let Some(hand) = state.hand_of(&item_id) else {
            return;
        };
        if !hand.dispatched
            || hand.session_id != session_id
            || hand.is_confirmed()
            || matches!(reply, HandReply::Taken(id) if id != hand.run_id)
        {
            return;
        }
        let expected = Some(hand.hand_number);
        let job = ChainJob::Reply {
            item_id,
            expected,
            reply,
            provider_id: None,
        };
        self.push_job(&mut state, session_id, job);
    }

    /// A registered prompt reports at most once. Capture and enqueue together,
    /// so a later withdrawal cannot overtake the accepted reply. The reader
    /// remains free to answer a request that is holding this chain.
    fn receive_receipt(
        &self,
        session_id: SessionId,
        message: MessageDispatch,
        outcome: MessageReceipt,
    ) {
        let MessageDispatch {
            item_id,
            provider_id,
        } = message;
        let mut state = self.lock_state();
        if state.receipts_closed {
            return;
        }
        let hand = state.hand_of(&item_id);
        if hand.is_some_and(|hand| {
            hand.session_id != session_id
                || hand.provider_id != Some(provider_id)
                || hand.is_confirmed()
        }) {
            return;
        }
        let reply = match outcome {
            MessageReceipt::Unanswered { priority } => {
                state.keep_unanswered(item_id, priority);
                return;
            }
            MessageReceipt::Taken(run) => HandReply::Taken(run),
            MessageReceipt::Returned | MessageReceipt::Refused if hand.is_none() => return,
            MessageReceipt::Returned => HandReply::GivenBack,
            MessageReceipt::Refused => {
                let cause = match hand.map(|hand| hand.route) {
                    Some(HandRoute::Continue { .. }) => {
                        QueueItemDeliveryFailureCause::ContinueFailed
                    }
                    _ => QueueItemDeliveryFailureCause::HandFailed,
                };
                HandReply::Refused(failed_delivery(cause, None))
            }
        };
        let expected = hand.map(|hand| hand.hand_number);
        let receipt = ChainJob::Reply {
            item_id,
            expected,
            reply,
            provider_id: Some(provider_id),
        };
        self.push_job(&mut state, session_id, receipt);
    }

    /// A receipt that outlived its hand still needs the original dispatch.
    pub(super) async fn matches_dispatch(
        &self,
        session_id: SessionId,
        item_id: QueueItemId,
        expected: Option<QueueItemId>,
    ) -> Result<bool, DeliveryError> {
        let Some(expected) = expected else {
            return Ok(true);
        };
        self.shared
            .deps
            .pool
            .read(ReadLength::Short, move |reader| {
                let current = QueueItemReader::new(reader)
                    .dispatch_id(session_id, item_id)
                    .optional()?;
                Ok(current.is_some_and(|id| id.unwrap_or(item_id) == expected))
            })
            .await
    }
}

/// Settles a message the provider recorded as taken by `run_id`, on the session's chain:
/// `message_id` is the provider's own, and one that is no queue item id is dropped.
impl MessageTakenListener for QueueDelivery {
    fn on_tool_boundary(&self, boundary: RunToolBoundary) {
        let mut state = self.lock_state();
        if self.shared.tasks.is_closed() {
            return;
        }
        let RunToolBoundary { session_id, run_id } = boundary;
        let key = (session_id, run_id);
        match state.boundaries.entry(key) {
            Entry::Occupied(mut active) => {
                active.insert(true);
                return;
            }
            Entry::Vacant(idle) => {
                idle.insert(false);
            }
        }
        let delivery = self.clone();
        self.shared.tasks.spawn(
            async move {
                loop {
                    if let Err(error) = delivery.hand_waiting_messages(boundary.clone()).await {
                        tracing::error!(
                            %session_id,
                            %run_id,
                            error = &error as &(dyn Error + 'static),
                            "the messages waiting for a tool boundary could not be handed"
                        );
                    }
                    let mut state = delivery.lock_state();
                    if state.boundaries.remove(&key) != Some(true) {
                        return;
                    }
                    state.boundaries.insert(key, false);
                }
            }
            .instrument(tracing::Span::current()),
        );
    }

    fn message_taken(&self, session_id: SessionId, message_id: &str, run_id: RunId) {
        let Ok(item_id) = QueueItemId::new(message_id) else {
            return;
        };
        self.push_reply(session_id, item_id, HandReply::Taken(run_id));
    }

    fn prepare_message(
        &self,
        session_id: SessionId,
        item_id: QueueItemId,
    ) -> BoxFuture<'_, Result<MessageDispatch, DriverError>> {
        Box::pin(self.prepare_dispatch(session_id, item_id))
    }

    fn written_messages(
        &self,
        session_id: SessionId,
        items: Vec<QueueItemId>,
    ) -> BoxFuture<'_, Result<Vec<MessageDispatch>, DriverError>> {
        Box::pin(self.read_dispatches(session_id, items))
    }

    fn message_receipt(
        &self,
        session_id: SessionId,
        message: MessageDispatch,
        receipt: MessageReceipt,
    ) {
        self.receive_receipt(session_id, message, receipt);
    }
}

/// Settles a message the daemon handed `session_id`'s provider and the provider then refused, on
/// the session's chain: it reads not delivered for `reason` and its hand is let go, so a retry
/// sends it again. `message_id` is the provider's own; one that is no queue item id, or names a
/// message not handed, is dropped.
impl MessageRefusedListener for QueueDelivery {
    fn message_refused(
        &self,
        session_id: SessionId,
        message_id: &str,
        reason: QueueItemNotDeliveredReason,
    ) {
        let Ok(item_id) = QueueItemId::new(message_id) else {
            return;
        };
        let reply = HandReply::Refused(QueueItemOutcome::NotDelivered { reason });
        self.push_reply(session_id, item_id, reply);
    }
}

/// Gives back a message the daemon handed `session_id`'s provider and the provider then let go
/// unsent, on the session's chain: its hand is forgotten, so it waits again, and its run is handed
/// its waiting messages again, which a provider that takes messages at once takes now; one that
/// takes them at a tool boundary has the message wait for its run's next boundary or its continue.
/// `message_id` is the provider's own; one that is no queue item id, or names a message not
/// handed, is dropped.
impl MessageGivenBackListener for QueueDelivery {
    fn message_given_back(&self, session_id: SessionId, message_id: &str) {
        let Ok(item_id) = QueueItemId::new(message_id) else {
            return;
        };
        self.push_reply(session_id, item_id, HandReply::GivenBack);
    }
}
