//! A person's new order of a queue's waiting messages, answered as written.

use sidekicks_contracts::agent::tree::ChildHandle;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::queue::refusals::AgentQueueItemChangeRefusedReason;
use sidekicks_contracts::run::queue::summary::{AgentQueueItemListResponse, QueueItemSummary};
use sidekicks_contracts::run::queue::{AgentQueueItemReorderRequest, QueueItemState};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_session::queue_store::QueueItemRecord;
use sidekicks_session::queue_store::order::new_order_records;
use sidekicks_session::queue_store::summary::read_queue_item_summaries;
use sidekicks_std::cleanup_failures::CleanupFailures;
use sidekicks_std::keyed_lock::KeyHold;

use super::RunQueue;
use crate::delivery::QueueWithdrawal;
use crate::error::QueueError;
use crate::refusals::change_refused;

impl RunQueue {
    /// Puts a queue's waiting messages in the order `queue_item_ids` names and answers them in it;
    /// a message a `Send now` marked that the order puts after another loses the mark and goes in
    /// its place. Refuses a list that is not exactly the waiting items; a message the agent takes
    /// meanwhile keeps its place. The answer is read before the order is written, so a written
    /// order is always answered; a failed hand of what was taken back after it is logged, and its
    /// messages wait.
    pub async fn reorder(
        &self,
        request: AgentQueueItemReorderRequest,
    ) -> Result<AgentQueueItemListResponse, QueueError> {
        let AgentQueueItemReorderRequest {
            session_id,
            child_handle,
            queue_item_ids,
        } = request;
        let hold = self.session_lock.hold_checked(session_id).await?;
        let waiting = self
            .read_queue(
                session_id,
                child_handle.clone(),
                Some(QueueItemState::Queued),
            )
            .await?;
        let requested = queue_item_ids.as_slice();
        let is_waiting_set = requested.len() == waiting.len()
            && requested
                .iter()
                .all(|id| waiting.iter().any(|item| item.id == *id));
        if !is_waiting_set {
            return Err(change_refused(
                AgentQueueItemChangeRefusedReason::OrderMismatch,
                "The new order does not name exactly the waiting messages",
            )
            .into());
        }
        if waiting
            .iter()
            .zip(requested)
            .any(|(item, requested_id)| item.body.is_hand_off_seed() && item.id != *requested_id)
        {
            return Err(change_refused(
                AgentQueueItemChangeRefusedReason::HandOffSeed,
                "A hand-off's seed must keep its place",
            )
            .into());
        }
        let withdrawals = self.delivery.take_back(&hold, &waiting, None).await?;
        let movable: Vec<QueueItemRecord> = waiting
            .iter()
            .filter(|item| withdrawals.get(&item.id) == Some(&QueueWithdrawal::Returned))
            .cloned()
            .collect();
        let ordered: Vec<QueueItemRecord> = requested
            .iter()
            .filter_map(|id| movable.iter().find(|item| item.id == *id).cloned())
            .collect();
        let now = WireInstant::now();
        let answered = self
            .read_new_order(session_id, child_handle, &ordered, &now)
            .await;
        let recorded = match answered {
            Ok(items) if ordered.is_empty() => Ok(items),
            Ok(items) => self
                .recorder
                .record_order(&ordered, &now)
                .await
                .map(|()| items)
                .map_err(QueueError::from),
            Err(unread) => Err(unread),
        };
        // What was taken back goes again, in the new order or the old.
        let handed = self.hand_lead_runs(&hold, &movable).await;
        drop(hold);
        match (recorded, handed) {
            (Ok(items), handed) => {
                if let Err(error) = handed {
                    tracing::error!(
                        session_id = %session_id,
                        error = &error as &(dyn std::error::Error + 'static),
                        "handing the reordered messages again failed; they wait"
                    );
                }
                Ok(AgentQueueItemListResponse { items })
            }
            (Err(failure), Ok(())) => Err(failure),
            (Err(failure), Err(hand)) => Err(QueueError::Unsettled(Box::new(
                CleanupFailures::new(failure, vec![hand], "reordering the queue"),
            ))),
        }
    }

    // The pending rows of the queue's waiting items once `ordered`, those the take-back returned,
    // are written in that order at `now`, in the queue's order: read after the take-back, which
    // ends the items it did not return. Fails as the read of the items or their files fails.
    async fn read_new_order(
        &self,
        session_id: SessionId,
        child_handle: Option<ChildHandle>,
        ordered: &[QueueItemRecord],
        now: &WireInstant,
    ) -> Result<Vec<QueueItemSummary>, QueueError> {
        let moved = new_order_records(ordered, now);
        let waiting = self
            .read_queue(session_id, child_handle, Some(QueueItemState::Queued))
            .await?;
        let mut items: Vec<QueueItemRecord> = waiting
            .iter()
            .map(|item| {
                moved
                    .iter()
                    .find(|placed| placed.id == item.id)
                    .unwrap_or(item)
                    .clone()
            })
            .collect();
        items.sort_by_key(|item| item.position);
        Ok(read_queue_item_summaries(
            self.attachments.as_ref(),
            &session_id,
            items,
            &self.admission.compacting_items(),
        )
        .await?)
    }

    // Hands each lead run among `items` what waits for it, after a change took messages back.
    async fn hand_lead_runs(
        &self,
        hold: &KeyHold<'_, SessionId>,
        items: &[QueueItemRecord],
    ) -> Result<(), QueueError> {
        let mut run_ids: Vec<RunId> = Vec::new();
        for run_id in items.iter().filter_map(|item| item.target_run_id) {
            if !run_ids.contains(&run_id) {
                run_ids.push(run_id);
            }
        }
        for run_id in run_ids {
            self.lifecycle.hand_or_continue(hold, run_id).await?;
        }
        Ok(())
    }
}
