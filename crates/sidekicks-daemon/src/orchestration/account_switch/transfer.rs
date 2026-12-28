//! A transfer or an uncommitted hand-over can freeze a conversation while the rest of a provider moves.
//! Only a switch that skipped actual conversations can retry them on release.

use std::collections::HashSet;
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
    targets: HashSet<MoveTarget>,
    settled: watch::Sender<()>,
}

impl FrozenTargets {
    pub(super) fn pending_move(&self, target: MoveTarget) -> Option<watch::Receiver<()>> {
        self.targets
            .contains(&target)
            .then(|| self.settled.subscribe())
    }
}

struct DeferredMove {
    to: ProviderAccountId,
    actor: DeviceId,
    intent: MoveIntent,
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
        held.frozen
            .retain(|(_, provider), _| *provider != plan.provider);
        plan.followers.retain(|follower| {
            if follower.ownership.is_some() {
                return true;
            }
            let session = follower.conversation.target.session_id;
            let provider = plan.provider.clone();
            held.frozen
                .entry((session, provider.clone()))
                .or_insert_with(|| {
                    let pending = Arc::new(DeferredMove {
                        to: plan.to.clone(),
                        actor: actor.clone(),
                        intent: intent.clone(),
                        arrival: follower.arrival,
                    });
                    // Capture or hand-over may have ended between the read and registration.
                    self.retry_deferred(session, provider, Arc::clone(&pending));
                    FrozenTargets {
                        pending,
                        targets: HashSet::new(),
                        settled: watch::channel(()).0,
                    }
                })
                .targets
                .insert(follower.conversation.target);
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
        if let Some(frozen) = held.frozen.get(&key) {
            self.retry_deferred(session, key.1, Arc::clone(&frozen.pending));
        }
    }

    /// Revisit only work deferred for this transfer. The original switch owns the actor.
    pub(crate) fn follow_after_thaw(self: &Arc<Self>, session: SessionId) {
        for ((id, provider), frozen) in &lock(&self.held_moves).frozen {
            if *id == session {
                self.retry_deferred(session, provider.clone(), Arc::clone(&frozen.pending));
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
                let key = (session, provider);
                let mut held = lock(&switch.held_moves);
                if held
                    .frozen
                    .get(&key)
                    .is_some_and(|entry| Arc::ptr_eq(&entry.pending, &pending))
                {
                    held.frozen.remove(&key);
                }
                tracing::warn!(
                    %session, error = &*error, "could not resume a deferred account move"
                );
            }
        });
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
            .filter(|entry| Arc::ptr_eq(&entry.pending, pending))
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
            candidate.arrival == pending.arrival && targets.contains(&candidate.conversation.target)
        });
        if followers
            .iter()
            .any(|candidate| candidate.ownership.is_none())
        {
            self.let_go_in_flight(Some(guard));
            return Ok(());
        }
        lock(&self.held_moves).frozen.remove(&key);
        if followers.is_empty() {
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
                    is_following: pending.intent.is_following(),
                },
            )
            .await;
        watches.await;
        Ok(())
    }
}
