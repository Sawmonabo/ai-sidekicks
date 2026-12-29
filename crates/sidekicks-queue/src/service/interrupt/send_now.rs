//! Both paths for Send now share the same public queue, seed and run eligibility.
//! A priority hand records its mark with the order. An interrupt reserves the
//! selection through its provider answer and the matching turn's settlement.

use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::intervention::InterventionId;
use sidekicks_contracts::run::queue::QueueItemId;
use sidekicks_contracts::run::queue::refusals::AgentQueueItemChangeRefusedReason;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_provider::driver::run_control::SteerRank;
use sidekicks_session::interventions::interrupt_queue::{
    SendNow, SendNowGuard, SendNowOrder, SendNowOutcome,
};
use sidekicks_session::interventions::store::run_at_version_statement;
use sidekicks_session::queue_store::send_now::{
    SentNow, mark_sent_now_statement, record_sent_now_statement,
};
use sidekicks_session::queue_store::{
    QueueItemBody, QueueItemReader, QueueItemRecord, RecordedQueueItemState, placement_statements,
};
use sidekicks_session::run::read::{RunStateReader, read_run_through, safe_run_version};
use sidekicks_session::run::refusals::RunRefusal;
use sidekicks_std::cleanup_failures::CleanupFailures;
use sidekicks_std::keyed_lock::KeyHold;
use sidekicks_store::database::connection::read_pool::ReadLength;

use super::RunQueue;
use crate::delivery::{
    LeadHand, QueueDelivery, QueueWithdrawal, accepts_steer, movable_first, needs_speed_opening,
    reordered_of,
};
use crate::error::QueueError;
use crate::read;
use crate::refusals::{
    UnreturnedReason, change_refused, left_queue_refusal, queue_item_not_found, unreturned_refusal,
};

fn require_movable(waiting: &[QueueItemRecord], item: QueueItemId) -> Result<(), DomainError> {
    if movable_first(waiting, item).is_some() {
        return Ok(());
    }
    if !waiting.iter().any(|row| row.id == item) {
        return Err(queue_item_not_found(item));
    }
    Err(change_refused(
        AgentQueueItemChangeRefusedReason::HandOffSeed,
        "A hand-off's seed must keep its place",
    ))
}

// These items must go first after the interrupt, including ahead of provider-held words.
fn requires_interrupt(item: &QueueItemRecord) -> bool {
    matches!(item.body, QueueItemBody::Compaction {}) || needs_speed_opening(item)
}

impl RunQueue {
    /// Validate the chosen row and reserve it until the interrupt settles.
    pub(super) async fn reserve_order(
        &self,
        run_id: RunId,
        intervention_id: InterventionId,
        first_id: QueueItemId,
        version: SafeInt<0>,
    ) -> Result<SendNowOrder, QueueError> {
        let session_id = self.session_of_run(run_id).await?;
        let hold = self.session_lock.hold_checked(session_id).await?;
        if read_run_through::<QueueError>(&self.pool, run_id)
            .await?
            .is_none_or(|run| safe_run_version(run.version) != version)
        {
            return Ok(SendNowOrder::Expired);
        }
        let Some(item) = self.send_now_item(session_id, run_id, first_id).await? else {
            return Ok(SendNowOrder::Refused(queue_item_not_found(first_id)));
        };
        if item.state != RecordedQueueItemState::Queued {
            return Ok(SendNowOrder::Refused(left_queue_refusal(&item)));
        }
        if item.target_run_id != Some(run_id) {
            return Ok(SendNowOrder::Refused(queue_item_not_found(first_id)));
        }
        if self.delivery.is_opening(&item)
            || self.delivery.interrupt_session(run_id, intervention_id) != Some(session_id)
            || self.delivery.has_other_choice(run_id, intervention_id)
        {
            return Ok(SendNowOrder::Refused(unreturned_refusal(
                first_id,
                UnreturnedReason::Taken,
            )));
        }
        let waiting = self.send_now_queue(run_id, &item).await?;
        if let Err(error) = require_movable(&waiting, first_id) {
            return Ok(SendNowOrder::Refused(error));
        }
        // A helper can already have its messages waiting at a hook. Only a
        // confirmed withdrawal permits ordering those messages and handing
        // them again. Releasing this interrupt also re-hands on refusal.
        if item.child_handle.is_some() {
            let withdrawals = self
                .delivery
                .take_back(&hold, &waiting, Some(intervention_id))
                .await?;
            if let Some(QueueWithdrawal::Unreturned(reason)) = withdrawals.get(&first_id) {
                return Ok(SendNowOrder::Refused(unreturned_refusal(first_id, *reason)));
            }
        }
        // Admission receipts on the delivery chain can settle a row without
        // taking this session lock. Read and claim in one turn of that chain.
        self.delivery
            .run_between_hands(session_id, async {
                let waiting = self.send_now_queue(run_id, &item).await?;
                let takes_back = requires_interrupt(&item)
                    && waiting.iter().any(|row| self.delivery.is_handed(&row.id));
                let movable = self.delivery.send_now_waiting(
                    run_id,
                    item.child_handle.is_some(),
                    first_id,
                    waiting,
                );
                if !movable.iter().any(|row| row.id == first_id)
                    || !self
                        .delivery
                        .select_for_interrupt(run_id, intervention_id, first_id)
                {
                    return Ok(SendNowOrder::Refused(unreturned_refusal(
                        first_id,
                        UnreturnedReason::Taken,
                    )));
                }
                Ok(
                    if takes_back || movable.first().is_none_or(|row| row.id != first_id) {
                        SendNowOrder::Reorder
                    } else {
                        SendNowOrder::First
                    },
                )
            })
            .await
    }

    // Both delivery modes take the same public message under its session hold. A lead's
    // priority message can move on to the next lead, but a child's must name its own run.
    async fn send_now_item(
        &self,
        session_id: SessionId,
        run_id: RunId,
        item_id: QueueItemId,
    ) -> Result<Option<QueueItemRecord>, QueueError> {
        self.pool
            .read(ReadLength::Short, move |reader| {
                let items = QueueItemReader::new(reader);
                let child = RunStateReader::new(reader)
                    .read_run_parentage(&run_id)?
                    .is_some_and(|run| run.parent_run_id.is_some());
                let item = if child {
                    items
                        .get(&item_id)?
                        .filter(|item| QueueDelivery::is_send_now_target(run_id, true, item))
                } else {
                    items.get_in_queue(&item_id, None)?
                };
                Ok(item.filter(|item| item.session_id == session_id))
            })
            .await
    }

    // A forwarded helper keeps its queue positions even when the lead delivers its words.
    async fn send_now_queue(
        &self,
        run_id: RunId,
        item: &QueueItemRecord,
    ) -> Result<Vec<QueueItemRecord>, QueueError> {
        let mut waiting = read::public_waiting::<QueueError>(&self.pool, run_id).await?;
        waiting.retain(|row| {
            row.child_handle == item.child_handle
                && QueueDelivery::is_send_now_target(run_id, item.child_handle.is_some(), row)
        });
        Ok(waiting)
    }

    // A person's `Send now` under the session's hold. Every lead row waiting for the message's run
    // is taken back, and the message is marked, put first and recorded under the request's key on
    // the run in one write. A run that takes a message now, a person's card open among them, is
    // handed it first with priority and the rest after; any other run keeps it first and marked
    // for its next hand. A message a `Send now` marked before, under this key or another, keeps
    // that mark and answers its id, which the key records too: as sent while its provider holds
    // it, else after it goes first again. Every error after the take-back hands the rows again
    // first.
    pub(super) async fn send_now_under_hold(
        &self,
        send: SendNow,
    ) -> Result<SendNowOutcome, QueueError> {
        let SendNow {
            run_id,
            guard,
            reason,
            item_id,
            key,
            intervention_id,
        } = send;
        let session_id = self.session_of_run(run_id).await?;
        let hold = self.session_lock.hold_checked(session_id).await?;
        let Some(run) = read_run_through::<QueueError>(&self.pool, run_id).await? else {
            return Err(RunRefusal::NotFound { run_id }.into());
        };
        let expire = async || {
            if guard == SendNowGuard::SavedMark {
                return Ok(SendNowOutcome::Sent { intervention_id });
            }
            let saved = SentNow {
                item_id,
                intervention_id,
                reason: reason.clone(),
                is_expired: true,
            };
            self.writer
                .write(vec![record_sent_now_statement(
                    &run_id,
                    &key,
                    &saved,
                    &WireInstant::now(),
                )])
                .await?;
            Ok(SendNowOutcome::Expired)
        };
        if let SendNowGuard::Version(version) = guard
            && safe_run_version(run.version) != version
        {
            return expire().await;
        }
        let reading = self.send_now_item(session_id, run_id, item_id).await?;
        if guard == SendNowGuard::SavedMark {
            // Only a dropped hand still bearing this mark can reclaim its priority.
            // A successor takes its own queue in order without withdrawing anything.
            let sent = SendNowOutcome::Sent { intervention_id };
            let Some(item) = reading.as_ref() else {
                return Ok(sent);
            };
            let Some(target) = item.target_run_id else {
                return Ok(sent);
            };
            if item.state != RecordedQueueItemState::Queued
                || item.sent_now_id != Some(intervention_id)
                || self.delivery.is_handed(&item.id)
                || self.delivery.is_reserved(item)
                || self.delivery.is_held_for_interrupt(target)
            {
                return Ok(sent);
            }
            if target != run_id || !accepts_steer(run.state) {
                self.delivery.hand_waiting(&hold, target).await?;
                return Ok(sent);
            }
        }
        let Some(item) = reading else {
            return Ok(SendNowOutcome::Refused(queue_item_not_found(item_id)));
        };
        if item.state != RecordedQueueItemState::Queued {
            return Ok(SendNowOutcome::Refused(left_queue_refusal(&item)));
        }
        if item.target_run_id != Some(run_id) {
            return Ok(SendNowOutcome::Refused(queue_item_not_found(item.id)));
        }
        if self.delivery.is_reserved(&item)
            || self.delivery.has_other_choice(run_id, intervention_id)
        {
            return Ok(SendNowOutcome::Refused(unreturned_refusal(
                item.id,
                UnreturnedReason::Taken,
            )));
        }
        let waiting = self.send_now_queue(run_id, &item).await?;
        if let Err(error) = require_movable(&waiting, item_id) {
            return Ok(SendNowOutcome::Refused(error));
        }
        if requires_interrupt(&item) {
            return Ok(SendNowOutcome::Interrupts);
        }
        let marked_id = item.sent_now_id;
        let sent = SentNow {
            item_id: item.id,
            intervention_id: marked_id.unwrap_or(intervention_id),
            reason: reason.clone(),
            is_expired: false,
        };
        if marked_id.is_some() && self.delivery.is_handed(&item.id) {
            if let Err(error) = self
                .writer
                .write(vec![
                    run_at_version_statement(&run_id, run.version),
                    record_sent_now_statement(&run_id, &key, &sent, &WireInstant::now()),
                ])
                .await
            {
                if error.refused_statement_index() == Some(0) {
                    return expire().await;
                }
                return Err(error.into());
            }
            return Ok(SendNowOutcome::Sent {
                intervention_id: sent.intervention_id,
            });
        }
        // Only a person's message takes the priority hand directly. A build instruction still
        // needs the driver's normal check, and a review still waits behind the turn.
        let takes_now = accepts_steer(run.state) && !self.delivery.is_held_for_interrupt(run_id);
        let withdrawals = match self.delivery.take_back(&hold, &waiting, None).await {
            Ok(withdrawals) => withdrawals,
            Err(error) => {
                return Err(self
                    .restore_after_failure(&hold, run_id, error.into())
                    .await);
            }
        };
        let returned: Vec<QueueItemRecord> = waiting
            .into_iter()
            .filter(|waiting| withdrawals.get(&waiting.id) == Some(&QueueWithdrawal::Returned))
            .collect();
        let Some(ordered) = reordered_of(&returned, Some(item.id)) else {
            let reason = match withdrawals.get(&item.id) {
                Some(QueueWithdrawal::Unreturned(reason)) => *reason,
                Some(QueueWithdrawal::Returned) | None => UnreturnedReason::Taken,
            };
            // What was taken back goes again in its order.
            self.delivery.hand_waiting(&hold, run_id).await?;
            return Ok(SendNowOutcome::Refused(unreturned_refusal(item.id, reason)));
        };
        let now = WireInstant::now();
        let mut statements = vec![run_at_version_statement(&run_id, run.version)];
        if marked_id.is_none() {
            statements.push(mark_sent_now_statement(
                &item.id,
                &sent.intervention_id,
                &now,
            ));
        }
        statements.push(record_sent_now_statement(&run_id, &key, &sent, &now));
        statements.extend(placement_statements(&ordered, &now));
        if let Err(error) = self.writer.write(statements).await {
            if error.refused_statement_index().is_none() {
                return Err(self
                    .restore_after_failure(&hold, run_id, error.into())
                    .await);
            }
            self.delivery.hand_waiting(&hold, run_id).await?;
            if error.refused_statement_index() == Some(0) {
                return expire().await;
            }
            // The message left the queue.
            return Ok(SendNowOutcome::Refused(
                match read::item::<QueueError>(&self.pool, item.id).await? {
                    Some(left) => left_queue_refusal(&left),
                    None => queue_item_not_found(item.id),
                },
            ));
        }
        self.recorder.raise_committed(&ordered, true);
        let marked = QueueItemRecord {
            sent_now_id: Some(sent.intervention_id),
            ..item
        };
        let first = takes_now
            .then(|| LeadHand::of(marked, SteerRank::Priority))
            .flatten();
        let handed = match first {
            Some(first) => self.delivery.hand_first(&hold, run_id, first).await,
            None => self.delivery.hand_waiting(&hold, run_id).await,
        };
        if let Err(error) = handed {
            return Err(self
                .restore_after_failure(&hold, run_id, error.into())
                .await);
        }
        Ok(SendNowOutcome::Sent {
            intervention_id: sent.intervention_id,
        })
    }

    async fn restore_after_failure(
        &self,
        hold: &KeyHold<'_, SessionId>,
        run_id: RunId,
        error: QueueError,
    ) -> QueueError {
        match self.delivery.hand_waiting(hold, run_id).await {
            Ok(()) => error,
            Err(hand) => QueueError::Unsettled(Box::new(CleanupFailures::new(
                error,
                vec![QueueError::from(hand)],
                "sending a message now",
            ))),
        }
    }
}
