//! Publish a new default under the provider writer, then move its following conversations.

use std::error::Error;
use std::sync::Arc;

use sidekicks_contracts::method::Method as _;
use sidekicks_contracts::provider::account::methods::{
    ProviderAccountCurrentUpdate, ProviderAccountRegister,
};
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::trust_statement::DeviceId;
use sidekicks_ipc::registry::HandlerError;
use sidekicks_provider::account::errors::ProviderAccountRegistryError;
use sidekicks_provider::account::sign_in::SignedInAccountWatcher;
use tokio::sync::oneshot;

use super::follow::MoveIntent;
use super::{
    AccountSwitch, CurrentAccountMade, MoveSource, StartedSwitch, SwitchAnswer, SwitchEnded,
    SwitchPlan, SwitchTarget, automatic, dead_target,
};

impl AccountSwitch {
    /// Makes `target` its provider's current account for `actor`, then moves every running
    /// session of that provider not already on it. Answers once the mark has moved; the moves land
    /// after, under the provider's lock, and, for an account with a sign-in or a reset in flight,
    /// once that act has let it go. Refused `provider.account.notFound` for an account not
    /// registered or being removed, and, each with the account's remedy,
    /// `provider.account.credentialHome.unavailable` for a home that is gone and
    /// `provider.account.notAuthenticated` for a sign-in its stored reading says is gone, read
    /// again from the provider first and refused only where that answer still says so or no read
    /// could run, each with the mark unmoved and no session sent anything.
    pub(crate) async fn make_current(
        self: &Arc<Self>,
        target: SwitchTarget,
        actor: DeviceId,
    ) -> Result<CurrentAccountMade, HandlerError> {
        let (provider, account_id, automatic, is_registration, method) = match target {
            SwitchTarget::Manual(id) => (
                self.deps.accounts.read(id.clone()).await?.provider,
                id,
                None,
                false,
                ProviderAccountCurrentUpdate::DESCRIPTOR.method,
            ),
            SwitchTarget::Automatic(choice) => (
                choice.from.provider.clone(),
                choice.to.account_id.clone(),
                Some(choice),
                false,
                ProviderAccountCurrentUpdate::DESCRIPTOR.method,
            ),
            SwitchTarget::Registration {
                account_id,
                provider,
            } => (
                provider,
                account_id,
                None,
                true,
                ProviderAccountRegister::DESCRIPTOR.method,
            ),
        };
        let (answer, answered) = oneshot::channel::<SwitchAnswer>();
        let switch = Arc::clone(self);
        // A switch once begun lands whole, whether or not its caller still waits.
        let settled = tokio::spawn(async move {
            let write = switch.locks.write(provider.clone());
            let hold = if let Some(choice) = &automatic {
                let Ok(hold) = tokio::time::timeout_at(choice.deadline, write).await else {
                    let _unheard = answer.send(Err(HandlerError::Canceled));
                    return;
                };
                hold
            } else {
                write.await
            };
            match switch
                .begin(provider.clone(), account_id.clone(), automatic.as_deref())
                .await
            {
                Err(refusal) => {
                    // A refused switch leaves a registration committed. A competing removal
                    // may since have withdrawn it, or a sign-in may have renewed it.
                    if is_registration {
                        let publication = switch.deps.accounts.publication().await;
                        match publication.read(account_id.clone()).await {
                            Ok(current) => {
                                switch
                                    .deps
                                    .publisher
                                    .publish_change(method, &actor, &current);
                                switch.deps.observer.watch_signed_in(&current);
                            }
                            Err(ProviderAccountRegistryError::NotFound) => {}
                            Err(error) => {
                                switch.deps.observer.recover_watch(&account_id);
                                tracing::warn!(
                                    error = &error as &(dyn Error + 'static),
                                    "a registered account could not be read after a refused switch"
                                );
                            }
                        }
                    }
                    let _unheard = answer.send(Err(refusal));
                }
                Ok(StartedSwitch {
                    plan,
                    mark,
                    guard,
                    mut publication,
                }) => {
                    let choice = publication.choose(&provider);
                    if automatic.is_none() {
                        switch.remember_manual_choice(&provider);
                    }
                    switch.select_home(&choice, &plan);
                    // Publish before answering or releasing the lock. Losing the caller
                    // cannot suppress either half of the change.
                    if let Some(left) = &mark.left {
                        switch.deps.publisher.publish_change(method, &actor, left);
                    }
                    if mark.is_moved || is_registration {
                        switch
                            .deps
                            .publisher
                            .publish_change(method, &actor, &mark.account);
                    }
                    if is_registration {
                        switch.deps.observer.watch_signed_in(&mark.account);
                    }
                    drop(publication);
                    // A declined switch leaves media untouched. The provider writer still
                    // excludes a new start, including when the target login is deferred.
                    if mark.is_moved {
                        switch
                            .deps
                            .accounts_in_flight
                            .changed_default(&provider, &account_id)
                            .await;
                    }
                    let mut moving = plan
                        .followers
                        .iter()
                        .filter(|follower| follower.ownership.is_some())
                        .map(|follower| follower.conversation.target.session_id)
                        .collect::<Vec<_>>();
                    moving.dedup();
                    let _unheard = answer.send(Ok((mark, moving)));
                    let intent = MoveIntent::Manual(Arc::downgrade(&choice));
                    let first_requests = if let Some(in_flight_guard) = guard {
                        switch
                            .carry_out(
                                plan,
                                actor,
                                Some(in_flight_guard),
                                hold,
                                MoveSource::Batch(intent),
                            )
                            .await
                    } else {
                        drop(plan);
                        drop(hold);
                        switch
                            .carry_out_once_free(provider, account_id, actor, intent)
                            .await
                    };
                    drop(choice);
                    first_requests.await;
                }
            }
        });
        let (mark, moving_sessions) = answered
            .await
            .map_err(|_ended| HandlerError::Internal(Box::new(SwitchEnded)))??;
        Ok(CurrentAccountMade {
            mark,
            moving_sessions,
            settled,
        })
    }

    // Finish the fallible planning under the provider lock before moving the mark.
    async fn begin(
        &self,
        provider: ProviderId,
        account_id: ProviderAccountId,
        automatic: Option<&automatic::QuotaChoice>,
    ) -> Result<StartedSwitch<'_>, HandlerError> {
        let followers = self
            .read_targets(provider.clone(), account_id.clone(), None)
            .await
            .map_err(HandlerError::Internal)?;
        let mut rechecked = false;
        let mut reason = None;
        loop {
            let guard = self.hold_in_flight(&account_id)?;
            let placed = async {
                if automatic.is_some() && guard.is_none() {
                    return Err(HandlerError::Canceled);
                }
                // An open sign-in or reset defers both checks until it lets the account go.
                let account = self.deps.accounts.read(account_id.clone()).await?;
                if guard.is_some() {
                    self.check_switch_home(&account).await?;
                }
                let publication = self.deps.accounts.publication().await;
                if let Some(selection) = automatic {
                    self.check_selection(selection, &publication).await?;
                }
                let mark = self
                    .deps
                    .accounts
                    .make_current(
                        &account_id,
                        &provider,
                        guard.is_none(),
                        automatic.map(|choice| (&choice.from, choice.to.credential_generation)),
                    )
                    .await?;
                if mark.is_none() && automatic.is_some() {
                    return Err(HandlerError::Canceled);
                }
                if mark.is_none() && rechecked {
                    return Err(dead_target::sign_in_gone(&account, reason.take()));
                }
                Ok(mark.map(|mark| (mark, publication)))
            }
            .await;
            match placed {
                Ok(Some((mark, publication))) => {
                    let plan = SwitchPlan {
                        provider,
                        to: account_id,
                        followers,
                    };
                    return Ok(StartedSwitch {
                        plan,
                        mark,
                        guard,
                        publication,
                    });
                }
                Err(error) => {
                    self.let_go_in_flight(guard);
                    return Err(error);
                }
                Ok(None) => {
                    // Only an actual lost login in the write reaches here. The observer
                    // skips accounts in flight, so let it take the home before trying again.
                    self.let_go_in_flight(guard);
                    reason = self.read_sign_in_again(&account_id).await;
                    rechecked = true;
                }
            }
        }
    }
}
