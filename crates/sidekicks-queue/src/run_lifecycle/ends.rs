//! What a run's end leaves of its place at the memory gate and of the lead's messages still
//! waiting for it: the place parked for an interrupted run that rests for its continue, else
//! released, and the messages moved on to the run before it resting again, else a next run queued
//! for them on the account the ended run was admitted against; a lead run opened since, such as a
//! turn its provider started, takes them instead.

use std::sync::Arc;

use crate::delivery::run_end::failed_delivery;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::queue::QueueItemDeliveryFailureCause;
use sidekicks_contracts::run::queued::ChildRunProvenance;
use sidekicks_contracts::run::state::RunState;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_session::queue_store::{CurrentLeadRun, QueueItemReader, QueueItemRecord};
use sidekicks_session::run::agent::RunAgentReader;
use sidekicks_session::run::read::RunStateReader;
use sidekicks_std::keyed_lock::KeyHold;
use sidekicks_store::database::connection::read_pool::ReadLength;

use super::{MovedLeftovers, QueueRunLifecycle};
use crate::admission::next_lead_run::NextLeadRun;
use crate::error::QueueError;
use crate::recorder::RetargetRun;

impl QueueRunLifecycle {
    // Under `hold`: what a run's end leaves of its place and its waiting messages.
    pub(super) async fn settle_end(
        self: &Arc<Self>,
        hold: &KeyHold<'_, SessionId>,
        run_id: RunId,
    ) -> Result<(), QueueError> {
        let session_id = *hold.key();
        let Some(run) = self
            .deps
            .pool
            .read(ReadLength::Short, move |reader| {
                Ok::<_, QueueError>(RunStateReader::new(reader).read_run_parentage(&run_id)?)
            })
            .await?
        else {
            return Ok(());
        };
        // A run continued since is handed its messages as it runs.
        if !run.state.is_terminal() {
            return Ok(());
        }
        // A child owns its opening even across a restart. It never becomes a lead send.
        if let Some(parent) = run.parent_run_id {
            let delivery = &self.deps.delivery;
            delivery.settle(session_id).await;
            delivery.end_run(session_id, run_id);
            self.deps.admission.settle_opening(run_id).await?;
            let waiting: Vec<_> = self
                .read_waiting(run_id)
                .await?
                .into_iter()
                .filter(|item| !item.goes_to_lead())
                .collect();
            if run.reached_by == Some(ChildRunProvenance::BridgeRun) {
                self.deps.admission.close_child(run_id).await?;
                if !waiting.is_empty() && run.state == RunState::Interrupted {
                    self.deps
                        .admission
                        .start_child(session_id, run_id, parent, None);
                    return Ok(());
                }
            } else if !waiting.is_empty()
                && run.state == RunState::Interrupted
                && run.reached_by == Some(ChildRunProvenance::ProviderSubagent)
                && self.deps.admission.has_held_helper(run_id).await?
            {
                self.deps
                    .engine
                    .continue_run_with_kept_messages(run_id)
                    .await?;
                return Ok(());
            }
            for item in waiting {
                delivery.forget(&[item.id]);
                self.deps
                    .recorder
                    .record_outcome(
                        &item,
                        failed_delivery(QueueItemDeliveryFailureCause::RunStopped, None),
                        &WireInstant::now(),
                    )
                    .await?;
            }
            return Ok(());
        }
        {
            let mut state = self.lock();
            if state.resting_run_by_session.get(&session_id) == Some(&run_id) {
                state.resting_run_by_session.remove(&session_id);
            }
            // Messages moved on to this run went with it, beyond an interrupt of the run they
            // left.
            state
                .moved_leftovers_by_run
                .retain(|_, moved| moved.to_run_id != run_id);
        }
        let current = self
            .deps
            .pool
            .read(ReadLength::Short, move |reader| {
                Ok::<_, QueueError>(
                    QueueItemReader::new(reader).read_current_lead_run(&session_id)?,
                )
            })
            .await?;
        // Only the session's current lead run rests interrupted for a continue; an older one's
        // messages go on as any ended run's do.
        let is_resting = run.state == RunState::Interrupted
            && current
                .as_ref()
                .is_some_and(|current| current.run_id == run_id);
        let admission = &self.deps.admission;
        if is_resting {
            admission.park_interrupted(session_id, run_id);
        } else {
            admission.release(run_id);
        }
        // An opening an undo reserved goes with the run's leftovers, never admitted.
        admission.drop_reservation(run_id);
        admission.settle_opening(run_id).await?;
        let delivery = &self.deps.delivery;
        delivery.settle(session_id).await;
        delivery.end_run(session_id, run_id);
        // A turn too long for the context window goes back to the person before the rest moves,
        // whether the run failed on it or ended another way first, a Stop's end among them.
        if run.state != RunState::Completed {
            self.settle_hand_back(hold, run_id).await;
        }
        if is_resting {
            self.rest(session_id, run_id);
            return self.continue_interrupted_run(hold, run_id, false).await;
        }
        // A message the provider's process keeps for its next turn is not sent again.
        let waiting: Vec<QueueItemRecord> = self
            .read_waiting(run_id)
            .await?
            .into_iter()
            .filter(|item| item.goes_to_lead() && !delivery.is_handed(&item.id))
            .collect();
        self.move_leftovers(hold, run_id, current, waiting).await
    }

    // The ended run's leftovers go to the run before it resting interrupted again, else a next
    // run queued for them; a lead run that opened before that run's write takes them as a live one.
    async fn move_leftovers(
        self: &Arc<Self>,
        hold: &KeyHold<'_, SessionId>,
        run_id: RunId,
        current: Option<CurrentLeadRun>,
        waiting: Vec<QueueItemRecord>,
    ) -> Result<(), QueueError> {
        let session_id = *hold.key();
        let now = WireInstant::now();
        let recorder = &self.deps.recorder;
        // A lead run newer than the current one failed to start: the interrupted run before it is
        // current again, so it rests for its continue once more and takes this run's messages.
        let resting_again = current
            .filter(|current| current.state == RunState::Interrupted && current.run_id < run_id)
            .map(|current| current.run_id);
        if let Some(resting_again) = resting_again {
            if self.lock().resting_run_by_session.get(&session_id) != Some(&resting_again) {
                self.rest(session_id, resting_again);
            }
            if !waiting.is_empty() {
                recorder
                    .record_retarget(RetargetRun::Interrupted(resting_again), &waiting, &now)
                    .await?;
                self.note_moved(session_id, run_id, resting_again, &waiting);
            }
            return self
                .continue_interrupted_run(hold, resting_again, false)
                .await;
        }
        if waiting.is_empty() {
            return Ok(());
        }
        // The messages go on in the session the ended run ran in, so on the account it ran on.
        let provider_account_id = self
            .deps
            .pool
            .read(ReadLength::Short, move |reader| {
                Ok::<_, QueueError>(
                    RunAgentReader::new(reader).read_admitted_account(&session_id, &run_id)?,
                )
            })
            .await?;
        let admission = &self.deps.admission;
        match admission
            .queue_next_lead_run(hold, &waiting, provider_account_id)
            .await?
        {
            NextLeadRun::Queued(next_run_id) => {
                self.note_moved(session_id, run_id, next_run_id, &waiting);
                admission.start(session_id, next_run_id);
            }
            NextLeadRun::Live(live_run_id) => {
                self.note_moved(session_id, run_id, live_run_id, &waiting);
            }
        }
        Ok(())
    }

    fn note_moved(
        &self,
        session_id: SessionId,
        from_run_id: RunId,
        to_run_id: RunId,
        moved: &[QueueItemRecord],
    ) {
        self.lock().moved_leftovers_by_run.insert(
            from_run_id,
            MovedLeftovers {
                session_id,
                to_run_id,
                item_ids: moved.iter().map(|item| item.id).collect(),
            },
        );
    }
}
