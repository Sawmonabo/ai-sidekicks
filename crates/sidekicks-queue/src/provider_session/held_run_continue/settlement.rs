//! Exact hand ownership across the driver call, cancellation and late evidence.

use std::collections::HashMap;
use std::error::Error;

use sidekicks_contracts::provider::driver::runtime_binding::RuntimeBindingId;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::queue::QueueItemId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_provider::driver::ports::ContinueGivenBackListener;
use sidekicks_provider::driver::session_control::held_run_continue::{
    ContinueAdmission, ContinueDispatch, HeldRunContinue,
};
use sidekicks_session::run::engine::settle::WaitingReceipts;
use sidekicks_std::mutex_lock::lock;

use super::{
    ClaimedContinue, ContinueGivenBack, ContinuedWait, HandedContinue, KeptMessages, PendingMarks,
    ProviderSessions,
};

/// Reservations owned by outstanding continuations. Only the lead's
/// messages can have crossed the provider boundary.
#[derive(Default)]
pub struct HeldContinueMessages(HashMap<QueueItemId, (RunId, Option<bool>)>);

impl HeldContinueMessages {
    /// This queue id must stay out of ordinary provider lookups and retries.
    pub fn contains(&self, id: &QueueItemId) -> bool {
        self.0.contains_key(id)
    }

    /// At shutdown, merge only the original run's evidence. A confirmed
    /// refusal can return to the draft. Unconfirmed writes cannot.
    pub fn add_at_stop(&self, run: RunId, receipts: &mut WaitingReceipts) {
        for (&id, &(owner, taken)) in &self.0 {
            if owner != run {
                continue;
            }
            match taken {
                Some(true) => receipts.taken.push(id),
                None => receipts.unreadable.push(id),
                Some(false) => {}
            }
        }
    }
}

impl ProviderSessions {
    /// Snapshot membership and disposition together. The driver's exact
    /// receipt can precede the task that records the hand in the queue.
    pub(crate) fn held_continue_messages(&self, session_id: SessionId) -> HeldContinueMessages {
        let mut messages = HashMap::new();
        let handed = lock(&self.continues.handed);
        for held in handed.values().filter(|held| held.session_id == session_id) {
            let taken = held
                .taken
                .then_some(true)
                .or_else(|| held.admission.as_ref().and_then(ContinueAdmission::settled));
            for (run, ids) in &held.continued_messages {
                let receipt = if *run == held.lead_run_id {
                    taken
                } else {
                    Some(false)
                };
                messages.extend(ids.iter().map(|id| (*id, (*run, receipt))));
            }
        }
        HeldContinueMessages(messages)
    }

    // A fresh proposed binding identifies this attempt, including in-place restarts.
    pub(in crate::provider_session) fn hand_continue(
        &self,
        hand: &RuntimeBindingId,
        session_id: SessionId,
        held: &mut HeldRunContinue,
        mut claimed: ClaimedContinue,
    ) -> Option<ContinueAdmission> {
        let lead_run_id = held.lead_run_id;
        held.dispatch = self.continues.listener.get().map(|listener| {
            ContinueDispatch::new(session_id, lead_run_id, hand.clone(), listener.clone())
        });
        // Observing progress must not keep an abandoned dispatch alive.
        let admission = held.dispatch.as_ref().map(ContinueDispatch::admission);
        lock(&self.continues.handed).insert(
            hand.clone(),
            HandedContinue {
                session_id,
                lead_run_id,
                claims: std::mem::take(&mut claimed.claims.marks),
                taken: false,
                admission: admission.clone(),
                answered_runs: claimed.answered_runs,
                continued_messages: claimed.continued_messages,
                waits: claimed.waits,
            },
        );
        admission
    }

    /// A timed-out hand can still be taken. Never restore it on uncertainty.
    pub(in crate::provider_session) fn pending_continue(
        &self,
        hand: &RuntimeBindingId,
    ) -> Option<RunId> {
        lock(&self.continues.handed)
            .get(hand)
            .filter(|held| !held.taken)
            .map(|held| held.lead_run_id)
    }

    /// A successful provider write must never be repeated after a local
    /// failure. Resume only the missing moves and deliveries for this lead.
    pub(super) async fn settle_prior_continue(
        &self,
        session_id: SessionId,
        run_id: RunId,
        messages: Option<&dyn KeptMessages>,
    ) -> Result<bool, Box<dyn Error + Send + Sync>> {
        let pending = lock(&self.continues.handed)
            .iter()
            .find(|(_, held)| held.session_id == session_id && held.lead_run_id == run_id)
            .map(|(hand, held)| (hand.clone(), held.taken));
        if let Some((hand, taken)) = pending {
            if taken {
                let delivery = self
                    .continues
                    .listener
                    .get()
                    .and_then(|listener| listener.queue.upgrade())
                    .map(|queue| queue.delivery());
                let queue = delivery
                    .as_ref()
                    .map(|delivery| delivery as &dyn KeptMessages);
                self.confirm_continue(&hand, messages.or(queue)).await?;
            }
            // These words were read before settlement. Never send a stale copy.
            return Ok(true);
        }
        Ok(false)
    }

    // Only a refusal can return a dispatched hand's marks to the release path.
    pub(in crate::provider_session) fn take_handed_continue(
        &self,
        hand: &RuntimeBindingId,
    ) -> PendingMarks {
        lock(&self.continues.handed)
            .remove(hand)
            .map_or_default(|held| self.pending_marks(held.session_id, held.claims))
    }

    /// Consume the hand once, whether its confirmation arrived in the RPC
    /// result or in a later user item. The caller holds the session transition.
    pub(in crate::provider_session) async fn confirm_continue(
        &self,
        hand: &RuntimeBindingId,
        messages: Option<&dyn KeptMessages>,
    ) -> Result<(), Box<dyn Error + Send + Sync>> {
        let (lead_run_id, runs) = {
            let mut handed = lock(&self.continues.handed);
            let Some(held) = handed.get_mut(hand) else {
                return Ok(());
            };
            held.taken = true;
            (held.lead_run_id, held.answered_runs.clone())
        };
        if !runs.is_empty() {
            self.deps
                .resumed_runs
                .require_port()?
                .continue_answered_runs(runs)
                .await?;
            if let Some(held) = lock(&self.continues.handed).get_mut(hand) {
                held.answered_runs.clear();
            }
        }
        loop {
            let next = lock(&self.continues.handed)
                .get(hand)
                .and_then(|held| held.continued_messages.last().cloned());
            let Some((run_id, ids)) = next else {
                break;
            };
            let Some(messages) = messages else {
                return Err("kept continuation messages require their queue".into());
            };
            if run_id == lead_run_id {
                messages.deliver_carried(run_id, ids).await?;
            } else {
                // The lead resumed. Reconciliation can now try the helper's
                // own driver, which alone can acknowledge this message.
                messages.release_helper(run_id, &ids);
            }
            if let Some(held) = lock(&self.continues.handed).get_mut(hand) {
                held.continued_messages.pop();
            }
        }
        if let Some(held) = lock(&self.continues.handed).remove(hand) {
            let mut delivered = lock(&self.continues.delivered);
            let runs = delivered.entry(held.session_id).or_default();
            for wait in held.waits {
                if matches!(
                    wait.waiting,
                    sidekicks_provider::run::state_entry::RunStateEntry::Paused
                ) {
                    runs.insert(wait.run_id, wait.version);
                }
            }
        }
        Ok(())
    }

    /// Settle a late provider receipt after its original relaunch has returned.
    /// No driver call waits for this task while holding the transition.
    pub(crate) async fn settle_late_continue(
        &self,
        session_id: SessionId,
        lead_run_id: RunId,
        hand: &RuntimeBindingId,
        taken: bool,
        messages: &dyn KeptMessages,
    ) -> Result<Option<Vec<ContinuedWait>>, Box<dyn Error + Send + Sync>> {
        let _hold = self.deps.transition_lock.acquire(session_id).await;
        if !lock(&self.continues.handed).get(hand).is_some_and(|held| {
            held.session_id == session_id
                && held.lead_run_id == lead_run_id
                && (taken || !held.taken)
        }) {
            return Ok(None);
        }
        if taken {
            self.confirm_continue(hand, Some(messages)).await?;
            return Ok(Some(Vec::new()));
        }
        let Some(held) = lock(&self.continues.handed).remove(hand) else {
            return Ok(None);
        };
        self.release_marks(self.pending_marks(session_id, held.claims))
            .await?;
        Ok(Some(held.waits))
    }
}

impl ContinueGivenBackListener for ContinueGivenBack {
    fn continue_taken(&self, session_id: SessionId, lead_run_id: RunId, hand: &RuntimeBindingId) {
        self.settle(session_id, lead_run_id, hand, true);
    }

    fn continue_given_back(
        &self,
        session_id: SessionId,
        lead_run_id: RunId,
        hand: &RuntimeBindingId,
    ) {
        self.settle(session_id, lead_run_id, hand, false);
    }
}

impl ContinueGivenBack {
    fn settle(
        &self,
        session_id: SessionId,
        lead_run_id: RunId,
        hand: &RuntimeBindingId,
        taken: bool,
    ) {
        let Some(queue) = self.queue.upgrade() else {
            return;
        };
        let hand = hand.clone();
        self.releases.spawn(async move {
            queue
                .settle_late_continue(session_id, lead_run_id, &hand, taken)
                .await;
        });
    }
}
