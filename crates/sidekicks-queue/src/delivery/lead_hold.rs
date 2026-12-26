//! The holds on a session's lead: while an undo stops the session's work, cuts its conversation and
//! puts its files back, or a compaction runs, nothing of the session is handed, and every hand,
//! start and continue of its lead reads the hold. Each hold has an id of its own, so two holds of
//! one session hold it until both let go, and the last release closes the signal a start that
//! waits to read its opening waits on. An undo's provider calls never overlap a compaction's: a
//! compaction takes its hold only once no other stands, and an undo's hold waits out a compaction
//! already inside its provider calls. The one hand a hold lets through is the compaction's own,
//! once its command holds the session's turn: the items waiting behind it for a queued run, to a
//! provider that keeps them out of the command's turn and runs them right after it, while no
//! other hold stands.

use std::sync::Arc;

use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::state::RunState;
use sidekicks_contracts::session::controls::methods::SessionReviewTarget;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_provider::driver::contract::ProviderDriver;
use sidekicks_provider::driver::message_handing::NextTurnHandMoment;
use sidekicks_session::queue_store::QueueItemBody;
use sidekicks_std::keyed_lock::KeyHold;
use sidekicks_std::retry::waits::RETRY_WAITS;
use tokio::sync::watch;

use crate::delivery::chain::ChainJob;
use crate::delivery::lead_hand::after_turn_hands;
use crate::delivery::state::{HandRoute, LeadHoldId};
use crate::delivery::{DeliveryError, QueueDelivery};
use crate::error::QueueError;
use crate::session_lock::QueueSessionLock;

/// The compactions of a session inside their provider calls as an undo took its lead hold, which
/// the undo waits out once it has let the queue's session lock go, its hold already keeping every
/// send and start of the lead back.
pub(crate) struct CompactionsInCall(watch::Receiver<usize>);

/// A compaction's stay inside its provider calls, from its hold's start: an undo's hold waits it
/// out, and its drop, whenever it comes, ends it.
#[must_use = "an undo waits on the session until the compaction's call is ended"]
pub(crate) struct CompactionCall {
    delivery: QueueDelivery,
    session_id: SessionId,
    // Whether the compaction was counted in, so the drop takes back only what it counted.
    is_counted: bool,
}

impl QueueDelivery {
    /// A fresh id for a hold of a session's lead, minted before the hold is taken so a guard that
    /// lets it go exists before it goes in.
    pub(crate) fn mint_lead_hold_id(&self) -> LeadHoldId {
        self.lock_state().mint_lead_hold_id()
    }

    /// Holds back every hand of the session `hold` holds under the undo's lead hold `hold_id`
    /// until its [`QueueDelivery::release_lead_hold`], and waits out a hand of the session already
    /// inside its driver call, never the jobs queued on the chain, which find the hold and send
    /// nothing; answers the session's compactions inside their provider calls, for the undo to
    /// wait out off the lock. Called under `hold`.
    pub(crate) async fn hold_lead(
        &self,
        hold: &KeyHold<'_, SessionId>,
        hold_id: LeadHoldId,
    ) -> CompactionsInCall {
        CompactionsInCall(
            self.hold_lead_while(hold, hold_id, watch::Sender::<usize>::subscribe)
                .await,
        )
    }

    /// Holds the lead of the session `hold` holds for a compaction under `hold_id`, as
    /// [`QueueDelivery::hold_lead`] holds it, marking the compaction inside its provider calls
    /// until the answer is dropped; waits out a hand already inside its driver call. Taken only
    /// while no other hold on the session's lead stands. Called under `hold`.
    pub(crate) async fn hold_lead_for_compaction(
        &self,
        hold: &KeyHold<'_, SessionId>,
        hold_id: LeadHoldId,
    ) -> CompactionCall {
        // Made first, so a hold canceled while it waits out a hand still takes its count back.
        let mut call = CompactionCall {
            delivery: self.clone(),
            session_id: *hold.key(),
            is_counted: false,
        };
        // Counted under the state's lock with the hold, so an undo that holds next waits it out.
        self.hold_lead_while(hold, hold_id, |compactions_in_call| {
            compactions_in_call.send_modify(|count| *count += 1);
            call.is_counted = true;
        })
        .await;
        call
    }

    /// Hands `driver` the lead items waiting for the queued run `run_id` behind the compaction that
    /// holds the session's lead under `hold_id`, once its command holds the session's turn: for
    /// after that turn, in the queue's order, as a hand for after a turn takes them. Nothing goes
    /// where the provider keeps no item out of a turn, the run is no longer queued, another hold
    /// stands, or another compaction waits, which would run between them. Called under `hold`;
    /// fails as a read fails.
    pub(crate) async fn hand_behind_compaction(
        &self,
        hold: &KeyHold<'_, SessionId>,
        run_id: RunId,
        hold_id: LeadHoldId,
        driver: &Arc<dyn ProviderDriver>,
    ) -> Result<(), DeliveryError> {
        let handing = driver.message_handing();
        if handing.hands_next_turn_at != NextTurnHandMoment::DuringTurn
            || self
                .read_run(run_id)
                .await?
                .is_none_or(|run| run.state != RunState::Queued)
        {
            return Ok(());
        }
        let session_id = *hold.key();
        let process = self.shared.deps.processes.process_identity(&session_id);
        let (lead_waiting, mut state) = self.lead_waiting_under_lock(run_id).await?;
        let is_compaction_behind = lead_waiting
            .iter()
            .any(|item| matches!(item.body, QueueItemBody::Compaction {}));
        if is_compaction_behind
            || state.is_lead_held_beyond(session_id, Some(hold_id))
            || state.interrupt_holds.contains_key(&run_id)
        {
            return Ok(());
        }
        let items: Vec<_> = after_turn_hands(lead_waiting, &state)
            .into_iter()
            // The queued run has no admitted checkout yet. Keep the branch review and
            // everything behind it in order for the run's own start after compaction.
            .take_while(|hand| {
                !matches!(
                    hand.item.body,
                    QueueItemBody::Review {
                        target: SessionReviewTarget::Branch
                    }
                )
            })
            .filter(|hand| state.hand_of(&hand.item.id).is_none())
            .collect();
        if items.is_empty() {
            return Ok(());
        }
        let first = state.mark_handed(&items, run_id, HandRoute::Driver(handing), process);
        let job = ChainJob::Hand {
            first,
            run_id,
            driver: Arc::clone(driver),
            items,
            behind_hold: Some(hold_id),
        };
        self.push_job(&mut state, session_id, job);
        Ok(())
    }

    /// Takes the session's queue lock from `session_lock` once no hold on `session_id`'s lead
    /// stands. An opening also waits for its own run's pending interrupt choices. Every
    /// wait lets go of the session lock so the holder can settle, then checks again.
    pub(crate) async fn hold_session_with_lead_free<'lock>(
        &self,
        session_lock: &'lock QueueSessionLock,
        session_id: SessionId,
        opening: Option<RunId>,
    ) -> Result<KeyHold<'lock, SessionId>, QueueError> {
        let mut waits = RETRY_WAITS.into_iter();
        loop {
            let (hold, settled) = session_lock.hold_settled(session_id).await;
            let blocked = match settled {
                Ok(()) => opening,
                // A delivery elsewhere in this session may still own an earlier choice.
                Err(QueueError::SettlementPending(run_id)) if opening.is_some() => Some(run_id),
                Err(error) if opening.is_none() || matches!(error, QueueError::Stopped) => {
                    return Err(error);
                }
                Err(error) => {
                    // No provider start was attempted. Retry this settlement on the
                    // shared schedule, then wait for the session's next successful hold.
                    tracing::warn!(
                        %session_id,
                        error = &error as &(dyn std::error::Error + 'static),
                        "an earlier queue choice deferred the run opening"
                    );
                    let mut next = session_lock.next_settlement(&hold);
                    drop(hold);
                    if self.shared.tasks.is_closed() {
                        return Err(QueueError::Stopped);
                    }
                    if let Some(delay) = waits.next() {
                        tokio::select! {
                            _ = next.changed() => {}
                            () = tokio::time::sleep(delay) => {}
                        }
                    } else {
                        drop(next.changed().await);
                    }
                    continue;
                }
            };
            let release = self.lead_release(session_id).or_else(|| {
                let state = self.lock_state();
                let held = state.interrupt_holds.get(&blocked?)?.values().next()?;
                Some(held.released.subscribe())
            });
            let Some(mut release) = release else {
                return Ok(hold);
            };
            if self.shared.tasks.is_closed() {
                return Err(QueueError::Stopped);
            }
            // The release takes the same lock, so it is let go before the wait.
            drop(hold);
            drop(release.changed().await);
        }
    }

    /// Ends the lead hold `hold_id` on `session_id`. Once the session's last hold went, its
    /// messages may be handed again, a start waiting on [`QueueDelivery::lead_release`] goes on,
    /// and the answer is the runs whose resume the holds held back, in the order their resumes
    /// came; `None` while another hold stands, and for a second release of one hold, which changes
    /// nothing.
    pub(crate) fn release_lead_hold(
        &self,
        session_id: SessionId,
        hold_id: LeadHoldId,
    ) -> Option<Vec<RunId>> {
        let mut state = self.lock_state();
        let holders = state.lead_holds.get_mut(&session_id)?;
        if !holders.holds.remove(&hold_id) || !holders.holds.is_empty() {
            return None;
        }
        // Dropping the holders closes their signal.
        state
            .lead_holds
            .remove(&session_id)
            .map(|holders| holders.owed_resumes)
    }

    /// Whether an undo or a compaction holds the lead of `session_id`.
    pub(crate) fn is_lead_held(&self, session_id: SessionId) -> bool {
        self.lock_state().lead_holds.contains_key(&session_id)
    }

    /// The signal of the holds on the lead of `session_id`, which sends nothing and closes once
    /// the last of them let go; `None` when none holds it.
    pub(crate) fn lead_release(&self, session_id: SessionId) -> Option<watch::Receiver<()>> {
        self.lock_state()
            .lead_holds
            .get(&session_id)
            .map(|holders| holders.released.subscribe())
    }

    /// Waits until no hold on the lead of `session_id` stands; at once when none does.
    pub(crate) async fn wait_out_lead_holds(&self, session_id: SessionId) {
        while let Some(mut release) = self.lead_release(session_id) {
            // The signal sends nothing, so its wait ends as it closes.
            drop(release.changed().await);
        }
    }

    // Puts the hold `hold_id` on the lead of the session `hold` holds, reading the holds' count of
    // compactions in their calls with `with_count` in the same lock, then waits out a hand of the
    // session inside its driver call. Called under `hold`.
    async fn hold_lead_while<Answer>(
        &self,
        hold: &KeyHold<'_, SessionId>,
        hold_id: LeadHoldId,
        with_count: impl FnOnce(&watch::Sender<usize>) -> Answer,
    ) -> Answer {
        let session_id = *hold.key();
        let mut answer = None;
        self.hold_and_wait_out(
            hold,
            |state| {
                let holders = state.lead_holds.entry(session_id).or_default();
                holders.holds.insert(hold_id);
                answer = Some(with_count(&holders.compactions_in_call));
            },
            Option::is_none,
        )
        .await;
        answer.expect("the hold is taken before the wait")
    }
}

impl CompactionsInCall {
    /// Waits until none of the session's compactions is inside its provider calls. Called with no
    /// lock held, since a compaction's call may run long.
    pub(crate) async fn wait_out(mut self) {
        // The undo's own hold keeps the count's sender until its release, so the wait ends as the
        // count reads zero, never as the sender goes.
        drop(self.0.wait_for(|count| *count == 0).await);
    }
}

impl Drop for CompactionCall {
    fn drop(&mut self) {
        if !self.is_counted {
            return;
        }
        let state = self.delivery.lock_state();
        state
            .lead_holds
            .get(&self.session_id)
            .expect("a counted compaction's own lead hold stands until its call ends")
            .compactions_in_call
            .send_modify(|count| *count -= 1);
    }
}
