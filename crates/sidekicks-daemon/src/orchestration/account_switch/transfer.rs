//! A transfer can freeze a local session while the rest of a provider moves.
//! Only a switch that skipped actual conversations can retry them on release.

use std::error::Error;
use std::sync::Arc;

use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::transfer::SessionTransferPlan;
use sidekicks_contracts::trust_statement::DeviceId;
use sidekicks_provider::driver::CurrentProviderAccount;
use sidekicks_std::keyed_lock::read_write::KeyReadHold;
use sidekicks_std::mutex_lock::lock;
use sidekicks_store::events::session::ownership::SESSION_WRITES;

use super::{AccountSwitch, MoveSource, SwitchPlan};

pub(super) struct DeferredMove {
    to: ProviderAccountId,
    actor: DeviceId,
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
    pub(super) fn defer_transfers(self: &Arc<Self>, plan: &mut SwitchPlan, actor: &DeviceId) {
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
                    });
                    // Capture may already have ended between the read and this registration.
                    self.retry_transfer(session, provider, Arc::clone(&pending));
                    pending
                });
            false
        });
    }

    /// Revisit only work deferred for this transfer. The original switch owns the actor.
    pub(crate) fn follow_after_thaw(self: &Arc<Self>, session: SessionId) {
        for ((id, provider), pending) in &lock(&self.held_moves).frozen {
            if *id == session {
                self.retry_transfer(session, provider.clone(), Arc::clone(pending));
            }
        }
    }

    fn retry_transfer(
        self: &Arc<Self>,
        session: SessionId,
        provider: ProviderId,
        pending: Arc<DeferredMove>,
    ) {
        let switch = Arc::clone(self);
        tokio::spawn(async move {
            if let Err(error) = switch.resume_transfer(session, provider, &pending).await {
                tracing::warn!(
                    %session, error = &*error, "could not resume a deferred account move"
                );
            }
        });
    }

    async fn resume_transfer(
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
        let active = lock(&self.held_moves)
            .frozen
            .get(&key)
            .is_some_and(|selected| Arc::ptr_eq(selected, pending));
        if !active {
            self.let_go_in_flight(Some(guard));
            return Ok(());
        }
        let current = self
            .deps
            .account_reader
            .current_account(provider.clone())
            .await?;
        let chosen = matches!(
            current,
            CurrentProviderAccount::Current(ref id) if id == &pending.to
        );
        let followers = if chosen {
            self.read_targets(
                provider.clone(),
                pending.to.clone(),
                Some((session, ownership)),
            )
            .await?
        } else {
            Vec::new()
        };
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
                MoveSource::Thaw,
            )
            .await;
        watches.await;
        Ok(())
    }
}
