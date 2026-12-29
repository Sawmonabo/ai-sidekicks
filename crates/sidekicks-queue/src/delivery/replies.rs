//! The queue reserves a physical id for each write and accepts provider replies
//! on the session's chain. The first write can use the queue item id. After a
//! withdrawal, the next hand needs a fresh id even within the same turn.

use std::collections::hash_map::Entry;
use std::error::Error;
use std::sync::Arc;

use futures::future::BoxFuture;
use rusqlite::OptionalExtension;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::queue::{
    QueueItemDeliveryFailureCause, QueueItemId, QueueItemNotDeliveredReason,
};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::message_handing::MessageHanding;
use sidekicks_provider::driver::native_helpers::{HelperHand, IdleHelperReceipt};
use sidekicks_provider::driver::ports::{
    MessageDispatch, MessageGivenBackListener, MessageReceipt, MessageRefusedListener,
    MessageTakenListener, PreparedMessage,
};
use sidekicks_provider::driver::run_control::{RunToolBoundary, SteerTurnEndedError};
use sidekicks_session::queue_store::{QueueItemOutcome, QueueItemReader, QueueItemRecord};
use sidekicks_store::database::connection::read_pool::ReadLength;
use tracing::Instrument as _;

use super::chain::ChainJob;
use super::run_end::failed_delivery;
use super::state::{HandReply, HandRoute, PendingReceipt};
use super::{DeliveryError, QueueDelivery};

// The actor can disappear after the opening is claimed but before the
// response crosses its channel. Losing the callback leaves delivery uncertain.
struct OpeningHand {
    delivery: QueueDelivery,
    session: SessionId,
    run: RunId,
    item_id: QueueItemId,
    number: u64,
    receipt: MessageReceipt,
}

impl OpeningHand {
    fn finish(mut self, receipt: MessageReceipt) {
        self.receipt = receipt;
    }
}

impl Drop for OpeningHand {
    fn drop(&mut self) {
        let reply = match self.receipt {
            MessageReceipt::Taken(target) if target == self.run => HandReply::Taken(target),
            MessageReceipt::Taken(_) | MessageReceipt::Unanswered { .. } => {
                HandReply::OpeningUnanswered
            }
            MessageReceipt::Refused | MessageReceipt::Returned => HandReply::Refused(
                failed_delivery(QueueItemDeliveryFailureCause::StartFailed, None),
            ),
        };
        self.delivery.push(
            self.session,
            ChainJob::Reply {
                item_id: self.item_id,
                expected: Some(self.number),
                reply,
                provider_id: Some(self.item_id),
            },
        );
    }
}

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

    /// A direct opening is already inside the provider call. Track its one
    /// receipt across interruptions and failed writes like a claimed hook.
    pub(crate) fn claim_idle_opening(
        &self,
        item: &QueueItemRecord,
        run: RunId,
        handing: MessageHanding,
    ) -> Option<IdleHelperReceipt> {
        let item_id = item.id;
        let session = item.session_id;
        let number = {
            let mut state = self.lock_state();
            if state.receipts_closed || state.hand_of(&item_id).is_some() {
                return None;
            }
            let number = state.mark_handed(
                std::slice::from_ref(item),
                run,
                HandRoute::Driver(handing),
                None,
            );
            state.dispatch_hand(item_id, number);
            state.bind_dispatch(item_id, number, item_id);
            state.claim_helper(item_id, number)?;
            number
        };
        let hand = OpeningHand {
            delivery: self.clone(),
            session,
            run,
            item_id,
            number,
            receipt: MessageReceipt::Unanswered { priority: false },
        };
        Some(Box::new(move |answer| {
            hand.finish(answer);
            Box::pin(std::future::ready(Ok(())))
        }))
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
    ) -> Result<PreparedMessage, DriverError> {
        let stale = || DriverError::Internal("the message's hand has changed".into());
        let (number, grant) = {
            let state = self.lock_state();
            match state.hand_of(&item_id) {
                Some(hand) => {
                    if !hand.dispatched || hand.session_id != session_id || hand.is_confirmed() {
                        return Err(stale());
                    }
                    if let Some(provider_id) = hand.provider_id {
                        return Ok(PreparedMessage {
                            dispatch: MessageDispatch {
                                item_id,
                                provider_id,
                            },
                            grant: hand.grant.clone(),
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
                    (Some(hand.hand_number), hand.grant.clone())
                }
                None => (None, None),
            }
        };
        let previous = self
            .shared
            .deps
            .pool
            .read(ReadLength::Short, move |reader| {
                Ok::<_, DeliveryError>(
                    QueueItemReader::new(reader)
                        .dispatch(session_id, item_id)
                        .optional()?,
                )
            })
            .await
            .map_err(|error| DriverError::Internal(Box::new(error)))?;
        let Some(previous) = previous else {
            if number.is_some() {
                return Err(stale());
            }
            return Ok(PreparedMessage {
                dispatch: MessageDispatch {
                    item_id,
                    provider_id: item_id,
                },
                grant,
            });
        };
        let provider_id = if let Some(id) = previous.provider_id
            && previous.retry_used == Some(false)
        {
            id
        } else if previous.provider_id.is_some() {
            QueueItemId::try_from(mint_uuid_v7()).expect("a minted UUID is a queue item id")
        } else {
            item_id
        };
        self.shared
            .deps
            .recorder
            .record_dispatch(vec![previous.change(
                session_id,
                item_id,
                provider_id,
                (previous.retry_used == Some(false)).then_some(true),
            )])
            .await
            .map_err(|error| DriverError::Internal(Box::new(error)))?;
        if let Some(number) = number
            && !self
                .lock_state()
                .bind_dispatch(item_id, number, provider_id)
        {
            return Err(stale());
        }
        Ok(PreparedMessage {
            dispatch: MessageDispatch {
                item_id,
                provider_id,
            },
            grant,
        })
    }

    /// Authorize a single resend after the provider has confirmed absence and stopped
    /// taking the original input. A crash after authorization cannot renew a spent retry.
    pub async fn allow_delivery_retry(
        &self,
        session_id: SessionId,
        item_id: QueueItemId,
    ) -> Result<bool, DeliveryError> {
        let previous = self
            .shared
            .deps
            .pool
            .read(ReadLength::Short, move |reader| {
                Ok::<_, DeliveryError>(
                    QueueItemReader::new(reader)
                        .dispatch(session_id, item_id)
                        .optional()?,
                )
            })
            .await?;
        // Peer messages and a standalone brief have no queue row.
        let Some(previous) = previous else {
            return Ok(true);
        };
        let Some(provider_id) = previous.provider_id else {
            return Ok(true);
        };
        if let Some(used) = previous.retry_used {
            return Ok(!used);
        }
        self.shared
            .deps
            .recorder
            .record_dispatch(vec![previous.change(
                session_id,
                item_id,
                provider_id,
                Some(false),
            )])
            .await?;
        Ok(true)
    }

    // The queue ids in one native input share only its actual opener. Commit
    // the complete membership before the provider can see any of the words.
    async fn reserve_input(
        &self,
        session_id: SessionId,
        items: Vec<QueueItemId>,
    ) -> Result<Vec<sidekicks_provider::driver::callback_tool::BridgeGrant>, DriverError> {
        let Some(&opener) = items.first() else {
            return Ok(Vec::new());
        };
        let mut grants = Vec::new();
        let stale = || DriverError::Internal("the message's hand has changed".into());
        let mut hands = Vec::new();
        {
            let state = self.lock_state();
            for &id in &items {
                if let Some(hand) = state.hand_of(&id) {
                    if !hand.dispatched
                        || hand.session_id != session_id
                        || hand.is_confirmed()
                        || hand.provider_id.is_some()
                    {
                        return Err(stale());
                    }
                    grants.extend(hand.grant.clone());
                    hands.push((id, hand.hand_number));
                }
            }
        }
        let writes = self
            .shared
            .deps
            .pool
            .read(ReadLength::Short, move |reader| {
                let queue = QueueItemReader::new(reader);
                let mut writes = Vec::new();
                for item in items {
                    let Some(previous) = queue.dispatch(session_id, item).optional()? else {
                        continue;
                    };
                    if previous.retry_used.is_some()
                        && (previous.retry_used == Some(true)
                            || previous.provider_id != Some(opener))
                    {
                        return Ok(None);
                    }
                    writes.push(previous.change(
                        session_id,
                        item,
                        opener,
                        previous.retry_used.map(|_| true),
                    ));
                }
                Ok::<_, DeliveryError>(Some(writes))
            })
            .await
            .map_err(|error| DriverError::Internal(Box::new(error)))?
            .ok_or_else(|| {
                DriverError::Internal("the queued message cannot be retried under this id".into())
            })?;
        if !writes.is_empty() {
            self.shared
                .deps
                .recorder
                .record_dispatch(writes)
                .await
                .map_err(|error| DriverError::Internal(Box::new(error)))?;
        }
        let mut state = self.lock_state();
        for (id, number) in hands {
            if !state.bind_input(id, number, opener) {
                return Err(stale());
            }
        }
        Ok(grants)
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
                let mut messages = Vec::new();
                for item_id in items {
                    let provider_id = match queue.dispatch(session_id, item_id).optional()? {
                        Some(write) => {
                            let Some(id) = write.provider_id else {
                                continue;
                            };
                            id
                        }
                        None => item_id,
                    };
                    messages.push(MessageDispatch {
                        item_id,
                        provider_id,
                    });
                }
                Ok::<_, DeliveryError>(messages)
            })
            .await
            .map_err(|error: DeliveryError| DriverError::Internal(Box::new(error)))
    }

    fn push_reply(&self, session_id: SessionId, item_id: QueueItemId, reply: &HandReply) {
        let mut state = self.lock_state();
        if state.receipts_closed {
            return;
        }
        let mut matching: Vec<_> = state
            .hands()
            .filter(|(id, hand)| {
                (**id == item_id
                    || (hand.write_key == item_id && hand.provider_id == Some(item_id)))
                    && hand.dispatched
                    && hand.session_id == session_id
                    && !hand.is_confirmed()
                    && !matches!(reply, HandReply::Taken(id) if *id != hand.run_id)
            })
            .map(|(id, hand)| (hand.hand_number, *id))
            .collect();
        matching.sort_unstable_by_key(|(number, _)| *number);
        for (number, id) in matching {
            let job = ChainJob::Reply {
                item_id: id,
                expected: Some(number),
                reply: reply.clone(),
                provider_id: None,
            };
            self.push_job(&mut state, session_id, job);
        }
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
        if let Some(hand) = hand {
            if hand.session_id != session_id || hand.provider_id != Some(provider_id) {
                return;
            }
            if hand.is_confirmed() {
                let MessageReceipt::Taken(run) = outcome else {
                    return;
                };
                if !hand.awaits_opening_echo(run, provider_id) {
                    return;
                }
            }
        }
        let reply = match outcome {
            MessageReceipt::Unanswered { priority } => {
                state.keep_unanswered(item_id, priority);
                return;
            }
            MessageReceipt::Taken(run) => HandReply::Taken(run),
            MessageReceipt::Returned | MessageReceipt::Refused if hand.is_none() => return,
            MessageReceipt::Returned => HandReply::GivenBack,
            MessageReceipt::Refused => refused_hand(hand.expect("refusal requires a hand").route),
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
                    .dispatch(session_id, item_id)
                    .optional()?;
                Ok(current.is_some_and(|write| write.provider_id == Some(expected)))
            })
            .await
    }
}

fn refused_hand(route: HandRoute) -> HandReply {
    let cause = match route {
        HandRoute::Continue { .. } => QueueItemDeliveryFailureCause::ContinueFailed,
        HandRoute::Driver(_) => QueueItemDeliveryFailureCause::HandFailed,
    };
    HandReply::Refused(failed_delivery(cause, None))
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
        self.push_reply(session_id, item_id, &HandReply::Taken(run_id));
    }

    fn helper_hand(
        self: Arc<Self>,
        session_id: SessionId,
        run_id: RunId,
        item_id: QueueItemId,
    ) -> Result<HelperHand, DriverError> {
        let state = self.lock_state();
        // A hook can claim earlier messages while a dispatched steer reads its files.
        // Leave this row queued for the same run's next hand.
        if state.holds_followers(run_id) {
            return Err(SteerTurnEndedError { run_id }.into());
        }
        let hand = state
            .hand_of(&item_id)
            .filter(|hand| {
                hand.session_id == session_id
                    && hand.run_id == run_id
                    && hand.dispatched
                    && !hand.is_confirmed()
            })
            .ok_or_else(|| DriverError::Internal("the message's hand has changed".into()))?;
        let number = hand.hand_number;
        let shared = Arc::downgrade(&self.shared);
        let owner = shared.clone();
        let mut released: Option<tokio::sync::watch::Receiver<()>> = None;
        Ok(HelperHand {
            grant: hand.grant.clone(),
            claim: Box::new(move || {
                if let Some(end) = &released {
                    return matches!(end.has_changed(), Ok(false));
                }
                released = owner.upgrade().and_then(|shared| {
                    let delivery = QueueDelivery { shared };
                    let mut state = delivery.lock_state();
                    state.claim_helper(item_id, number)?;
                    Some(state.follow_hand_end(item_id))
                });
                released.is_some()
            }),
            settle: Box::new(move |receipt| {
                let Some(shared) = shared.upgrade() else {
                    return;
                };
                let delivery = QueueDelivery { shared };
                let mut state = delivery.lock_state();
                if state.receipts_closed {
                    return;
                }
                let Some(hand) = state
                    .hand_of(&item_id)
                    .filter(|hand| hand.hand_number == number)
                else {
                    return;
                };
                let reply = match receipt {
                    MessageReceipt::Taken(target) if target == run_id => HandReply::Taken(run_id),
                    MessageReceipt::Taken(_) => HandReply::Refused(failed_delivery(
                        QueueItemDeliveryFailureCause::NotReturned,
                        None,
                    )),
                    MessageReceipt::Returned => HandReply::GivenBack,
                    MessageReceipt::Refused => refused_hand(hand.route),
                    // The provider stores no hook id to check after a partial write.
                    MessageReceipt::Unanswered { .. } => HandReply::Refused(failed_delivery(
                        QueueItemDeliveryFailureCause::ProviderRecordUnreadable,
                        None,
                    )),
                };
                delivery.push_job(
                    &mut state,
                    session_id,
                    ChainJob::Reply {
                        item_id,
                        expected: Some(number),
                        reply,
                        provider_id: None,
                    },
                );
            }),
        })
    }

    fn prepare_message(
        &self,
        session_id: SessionId,
        item_id: QueueItemId,
    ) -> BoxFuture<'_, Result<PreparedMessage, DriverError>> {
        Box::pin(self.prepare_dispatch(session_id, item_id))
    }

    fn prepare_input(
        &self,
        session_id: SessionId,
        items: Vec<QueueItemId>,
    ) -> BoxFuture<
        '_,
        Result<Vec<sidekicks_provider::driver::callback_tool::BridgeGrant>, DriverError>,
    > {
        Box::pin(self.reserve_input(session_id, items))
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
        self.push_reply(session_id, item_id, &reply);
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
        self.push_reply(session_id, item_id, &HandReply::GivenBack);
    }
}
