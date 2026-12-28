//! Only the provider that still holds the previous run can supply this
//! continuation. Its new run must own the queued opening before any input.
use std::sync::Arc;

use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::queue::{MessageContent, QueueItemDeliveryFailureCause, QueueItemId};
use sidekicks_contracts::run::state::RunState;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::native_helpers::{IdleHelperMessage, IdleHelperReceipt};
use sidekicks_provider::driver::ports::MessageReceipt;
use sidekicks_provider::driver::run_control::{HelperAdmission, NativeHelperStart};
use sidekicks_session::agent_tree::discussion::{Discussion, Participant};
use sidekicks_session::queue_store::{
    NewQueueItem, QueueItemOutcome, QueueItemReader, QueueItemRecord,
};
use sidekicks_session::run::read::{RunStateReader, read_run_through};
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::events::log_service::admission::AppendCancellation;

use super::{RunQueue, SendKey, discussion_item};
use crate::delivery::run_end::failed_delivery;
use crate::error::QueueError;
use crate::recorder::SendRoute;

impl RunQueue {
    pub(super) async fn message_idle_helper(
        &self,
        target: Discussion,
        key: SendKey,
        content: MessageContent,
        cancel: AppendCancellation,
    ) -> Result<QueueItemId, QueueError> {
        let Participant::Native(helper) = &target.participant else {
            return Err(QueueError::Canceled);
        };
        let session_id = target.agent.session_id;
        let provider = &target.agent.binding.provider_name;
        let driver = self.providers.lookup(provider)?;
        if !read_run_through::<QueueError>(&self.pool, helper.parent)
            .await?
            .is_some_and(|parent| {
                parent.session_id == session_id && parent.state == RunState::Running
            })
        {
            return Err(QueueError::Canceled);
        }
        self.lost_folders
            .refuse_lost_folder(session_id, None)
            .await?;
        if self.admission.reached_limit(session_id).await?.is_some() {
            return Err(QueueError::Canceled);
        }
        let item = discussion_item(&target, key.clone(), content);
        let words = item
            .body
            .as_message()
            .ok_or(QueueError::Canceled)?
            .provider_words();
        let item_id = item.id;
        let place = self
            .admission
            .reserve_helper(NativeHelperStart {
                session_id,
                parent: Some(helper.parent),
                call_id: item_id.to_string(),
                recipient: Some((provider.clone(), helper.subagent_id.as_str().to_owned())),
                exempt_from_parallel_limit: false,
            })
            .await?;
        QueueError::check_admission(Some(&cancel))?;
        // Select the carrier's live payer only after the admission waits.
        let send = driver
            .idle_helper(helper.clone())
            .await
            .ok_or(QueueError::Canceled)?;
        let queue = self.this.upgrade().ok_or(QueueError::Stopped)?;
        let expected = target.clone();
        let sent = send(IdleHelperMessage {
            item_id,
            words: words.as_str().to_owned(),
            authority: cancel.clone(),
            admit: Box::new(move |run| {
                Box::pin(async move {
                    // The helper has entered the tree. Its own run now counts.
                    drop(place);
                    queue
                        .claim_helper_opening(expected, item, run, cancel)
                        .await
                        .map_err(driver_error)
                })
            }),
        })
        .await;
        match sent {
            Ok(()) => Ok(item_id),
            // Even a lost answer belongs to the original send. Return the
            // committed queue result instead of opening another turn.
            Err(error) => self
                .discussion_receipt(&target, &key)
                .await?
                .ok_or(QueueError::Driver(error)),
        }
    }

    async fn claim_helper_opening(
        self: Arc<Self>,
        mut expected: Discussion,
        mut item: NewQueueItem,
        run: RunId,
        cancel: AppendCancellation,
    ) -> Result<IdleHelperReceipt, QueueError> {
        let session_id = item.session_id;
        let hold = self.session_lock.hold_checked(session_id).await?;
        QueueError::check_admission(Some(&cancel))?;
        self.refuse_unchangeable(session_id).await?;
        let Participant::Native(helper) = &mut expected.participant else {
            return Err(QueueError::Canceled);
        };
        let parent = helper.parent;
        // Only the own run may change. Check the same pin, carrier, actor,
        // provider and message address against the committed session tree.
        helper.previous = run;
        expected.run_id = run;
        expected.state = RunState::Running;
        self.check_discussion(&expected).await?;
        let ready = self
            .pool
            .read(ReadLength::Short, move |reader| {
                let snapshot = reader.unchecked_transaction()?;
                let runs = RunStateReader::new(&snapshot);
                Ok::<_, QueueError>(
                    runs.read_run_parentage(&parent)?.is_some_and(|row| {
                        row.session_id == session_id && row.state == RunState::Running
                    }) && runs.read_run_parentage(&run)?.is_some_and(|row| {
                        row.parent_run_id == Some(parent) && row.state == RunState::Running
                    }) && QueueItemReader::new(&snapshot)
                        .list_waiting_for_run(&run)?
                        .is_empty(),
                )
            })
            .await?;
        if !ready || self.admission.reached_limit(session_id).await?.is_some() {
            return Err(QueueError::Canceled);
        }
        item.target_run_id = run;
        let id = item.id;
        let saved = self
            .sends
            .send_child(&hold, item, None, SendRoute::LiveRun, None, Some(cancel))
            .await?;
        if saved.id != id {
            return Err(QueueError::Canceled);
        }
        self.admission.reserve_opening(run, id);
        drop(hold);
        Ok(Box::new(move |answer| {
            Box::pin(async move {
                self.settle_helper_opening(saved, run, answer)
                    .await
                    .map_err(driver_error)
            })
        }))
    }

    async fn settle_helper_opening(
        &self,
        item: QueueItemRecord,
        run: RunId,
        answer: MessageReceipt,
    ) -> Result<(), QueueError> {
        let _hold = self.session_lock.hold_checked(item.session_id).await?;
        let outcome = match answer {
            MessageReceipt::Taken(run_id) if run == run_id => QueueItemOutcome::Admitted { run_id },
            MessageReceipt::Unanswered { .. } | MessageReceipt::Taken(_) => {
                failed_delivery(QueueItemDeliveryFailureCause::NotReturned, None)
            }
            MessageReceipt::Refused | MessageReceipt::Returned => {
                failed_delivery(QueueItemDeliveryFailureCause::StartFailed, None)
            }
        };
        self.recorder
            .record_outcome(&item, outcome, &WireInstant::now())
            .await?;
        self.admission.drop_reservation_naming(run, item.id);
        Ok(())
    }
}

fn driver_error(error: QueueError) -> DriverError {
    DriverError::Internal(Box::new(error))
}
