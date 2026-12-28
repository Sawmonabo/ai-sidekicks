//! A transfer or an uncommitted hand-over can freeze a conversation while other sessions move.
//! Only a switch that skipped actual conversations can retry them on release.

use std::collections::HashMap;
use std::error::Error;
use std::sync::Arc;

use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::transfer::SessionTransferPlan;
use sidekicks_contracts::trust_statement::DeviceId;
use sidekicks_provider::driver::contract::account::MoveTarget;
use sidekicks_std::keyed_lock::read_write::KeyReadHold;
use sidekicks_std::mutex_lock::lock;
use sidekicks_store::events::session::ownership::SESSION_WRITES;
use tokio::sync::watch;

use super::follow::MoveIntent;
use super::{AccountSwitch, MoveSource, SwitchPlan};

// The pending signal belongs to the registration, never to the task that can
// remain alive after settlement to observe the first request.
pub(super) struct FrozenTargets {
    pending: Arc<DeferredMove>,
    pub(super) targets: HashMap<MoveTarget, ProviderAccountId>,
    settled: watch::Sender<()>,
}

impl FrozenTargets {
    pub(super) fn pending_move(&self, target: MoveTarget) -> Option<watch::Receiver<()>> {
        self.targets
            .contains_key(&target)
            .then(|| self.settled.subscribe())
    }
}

pub(super) struct DeferredMove {
    to: ProviderAccountId,
    actor: DeviceId,
    pub(super) intent: MoveIntent,
    arrival: i64,
}

impl AccountSwitch {
    /// Exclude provider changes between reading an unpinned payer and publishing the session.
    /// Acquire before the session transition and remote grant.
    pub(crate) async fn hold_transfer_activation(
        &self,
        plan: &SessionTransferPlan,
    ) -> Option<KeyReadHold<'_, ProviderId>> {
        if !plan.follow_current {
            return None;
        }
        Some(self.locks.read(plan.provider.clone()).await)
    }

    // The provider writer serializes this change with both new choices and thawed moves.
    pub(super) fn defer_frozen_moves(
        self: &Arc<Self>,
        plan: &mut SwitchPlan,
        actor: &DeviceId,
        intent: &MoveIntent,
    ) {
        let mut held = lock(&self.held_moves);
        // A health check can follow the same choice once the original batch
        // finishes. Its actor owns only work the person did not already request.
        let previous: HashMap<_, _> = held
            .frozen
            .extract_if(|(_, provider), _| *provider == plan.provider)
            .collect();
        plan.followers.retain(|follower| {
            let target = follower.conversation.target;
            let key = (target.session_id, plan.provider.clone());
            let previous_move = previous.get(&key).and_then(|groups| {
                groups.iter().find(|group| {
                    let prior = &group.pending;
                    !intent.owns_choice()
                        && prior.intent.choice().ptr_eq(intent.choice())
                        && prior.to == plan.to
                        && prior.arrival == follower.arrival
                        && group.targets.contains_key(&target)
                })
            });
            // If the automatic read raced a thaw, resume the original request
            // under its own actor even when ownership is already available.
            if previous_move.is_none() && follower.ownership.is_some() {
                return true;
            }
            let initiator = previous_move.filter(|group| group.pending.intent.owns_choice());
            let (actor, intent) = initiator.map_or((actor, intent), |group| {
                (&group.pending.actor, &group.pending.intent)
            });
            let groups = held.frozen.entry(key).or_default();
            if let Some(group) = groups
                .iter_mut()
                .find(|group| group.pending.intent.owns_choice() == intent.owns_choice())
            {
                group.targets.insert(target, follower.account.clone());
            } else {
                let pending = Arc::new(DeferredMove {
                    to: plan.to.clone(),
                    actor: actor.clone(),
                    intent: intent.clone(),
                    arrival: follower.arrival,
                });
                // Capture or hand-over may have ended between the read and registration.
                self.retry_deferred(
                    target.session_id,
                    plan.provider.clone(),
                    Arc::clone(&pending),
                );
                groups.push(FrozenTargets {
                    pending,
                    targets: HashMap::from([(target, follower.account.clone())]),
                    settled: watch::channel(()).0,
                });
            }
            false
        });
    }

    /// A failed brief leaves the old provider committed. Only a successful
    /// settlement can expose an eligible destination on the next follower read.
    pub(super) fn finish_hand_over(self: &Arc<Self>, session: SessionId) {
        let mut held = lock(&self.held_moves);
        let Some(destination) = held.hand_overs.remove(&session) else {
            return;
        };
        let key = (session, destination.binding.provider_name);
        if let Some(groups) = held.frozen.get(&key) {
            for frozen in groups {
                self.retry_deferred(session, key.1.clone(), Arc::clone(&frozen.pending));
            }
        }
    }

    /// Revisit only work deferred for this transfer. The original switch owns the actor.
    pub(crate) fn follow_after_thaw(self: &Arc<Self>, session: SessionId) {
        for ((id, provider), groups) in &lock(&self.held_moves).frozen {
            if *id == session {
                for frozen in groups {
                    self.retry_deferred(session, provider.clone(), Arc::clone(&frozen.pending));
                }
            }
        }
    }

    fn retry_deferred(
        self: &Arc<Self>,
        session: SessionId,
        provider: ProviderId,
        pending: Arc<DeferredMove>,
    ) {
        let switch = Arc::clone(self);
        tokio::spawn(async move {
            if let Err(error) = switch
                .resume_deferred(session, provider.clone(), &pending)
                .await
            {
                switch.finish_deferred(&(session, provider), &pending);
                tracing::warn!(
                    %session, error = &*error, "could not resume a deferred account move"
                );
            }
        });
    }

    pub(super) fn finish_deferred(
        &self,
        key: &(SessionId, ProviderId),
        pending: &Arc<DeferredMove>,
    ) {
        let mut held = lock(&self.held_moves);
        if let Some(groups) = held.frozen.get_mut(key) {
            groups.retain(|group| !Arc::ptr_eq(&group.pending, pending));
            if groups.is_empty() {
                held.frozen.remove(key);
            }
        }
    }

    async fn resume_deferred(
        self: &Arc<Self>,
        session: SessionId,
        provider: ProviderId,
        pending: &Arc<DeferredMove>,
    ) -> Result<(), Box<dyn Error + Send + Sync>> {
        let key = (session, provider.clone());
        let guard = self.wait_for_account(&pending.to).await?;
        // Only the brief local admission check takes this exclusive lock. Remote work
        // retains a durable freeze, which the ordinary follower read checks separately.
        let ownership = Arc::new(SESSION_WRITES.read(session).await);
        let hold = self.locks.write(provider.clone()).await;
        let targets = lock(&self.held_moves)
            .frozen
            .get(&key)
            .and_then(|groups| {
                groups
                    .iter()
                    .find(|entry| Arc::ptr_eq(&entry.pending, pending))
            })
            .map(|entry| entry.targets.clone());
        let Some(targets) = targets else {
            self.let_go_in_flight(Some(guard));
            return Ok(());
        };
        let mut followers = self
            .read_current_followers(
                provider.clone(),
                pending.to.clone(),
                &pending.intent,
                Some((session, ownership)),
            )
            .await
            .unwrap_or_default();
        followers.retain(|candidate| {
            candidate.arrival == pending.arrival
                && targets.contains_key(&candidate.conversation.target)
        });
        if followers
            .iter()
            .any(|candidate| candidate.ownership.is_none())
        {
            self.let_go_in_flight(Some(guard));
            return Ok(());
        }
        if followers.is_empty() {
            self.finish_deferred(&key, pending);
            self.let_go_in_flight(Some(guard));
            return Ok(());
        }
        let plan = SwitchPlan {
            provider,
            to: pending.to.clone(),
            followers,
        };
        let watches = self
            .carry_out(
                plan,
                pending.actor.clone(),
                Some(guard),
                hold,
                MoveSource::Thaw {
                    session,
                    pending: Arc::clone(pending),
                },
            )
            .await;
        watches.await;
        Ok(())
    }
}
