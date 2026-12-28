//! The follow of a provider's current account: each lead that follows the current account and
//! stands on another moves onto it through the switch's own move, as a switch onto that account
//! would move it, so its next run starts there. It runs after every removal, each time the
//! account notices show the current account able to run (a sign-in on it succeeded, or its health
//! crossed into signed in), at each signed-in reading of it while a move of its last follow
//! failed, after a pasted token or key leaves the current account able to run, and after a resume
//! failed on an account no longer registered. Each lead's
//! binding names the home its conversation was written into from its start, so a lead moved off a
//! removed account still finds its conversation in that account's home, which the removal leaves
//! on disk. A session's start waits on the switch's own hold of the account it starts on, as a
//! switch's move does, so none starts while a sign-in or a reset holds it.

use std::collections::{HashMap, HashSet};
use std::error::Error;
use std::sync::{Arc, Weak};

use futures::FutureExt as _;
use futures::future::BoxFuture;
use sidekicks_contracts::agent::definition::binding::AgentProviderBinding;
use sidekicks_contracts::provider::account::record::readiness::ProviderReadiness;
use sidekicks_contracts::provider::account::record::{
    ObservedHealthState, ProviderAccount, ProviderAccountId, ProviderAccountNotification,
};
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::trust_statement::DeviceId;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_ipc::registry::HandlerError;
use sidekicks_provider::account::errors::ProviderAccountRegistryError;
use sidekicks_provider::account::readiness::derive_account_readiness;
use sidekicks_provider::account::registry::publication::{AccountUpdate, DefaultChoice};
use sidekicks_provider::account::registry::removal::RemovalChoice;
use sidekicks_provider::account::sign_in::InFlightGuard;
use sidekicks_provider::driver::CurrentProviderAccount;
use sidekicks_provider::driver::contract::account::MoveTarget;
use sidekicks_queue::provider_session::account_starts::{HandOverFollow, SessionAccountStarts};
use sidekicks_session::run::agent::SessionLead;
use sidekicks_session::run::agent::followers::{Follower, MoveOwnership};
use sidekicks_std::keyed_lock::read_write::KeyedReadWriteLock;
use sidekicks_std::mutex_lock::lock;
use tokio::sync::broadcast::error::RecvError;
use tokio::sync::{broadcast, watch};
use tokio::task::JoinHandle;

use super::{AccountSwitch, SwitchPlan};

/// A person's choice owns the moves until they land. An automatic follow may only act
/// on the choice that was current when asked, and only once its owner has let go.
#[derive(Clone)]
pub(super) enum MoveIntent {
    /// Recover a missed selection on daemon start.
    Startup(Weak<DefaultChoice>),
    /// A switch held up by a reset or a sign-in.
    Manual(Weak<DefaultChoice>),
    /// Follow after removal, even when the account now current needs repair.
    Removal(Weak<DefaultChoice>),
    /// A successful sign-in or a health crossing, only while still signed in.
    Login(Weak<DefaultChoice>),
    /// A resume that found its account gone.
    Resume(Weak<DefaultChoice>),
}

impl MoveIntent {
    /// The choice that must still be current after waiting for the account.
    pub(super) fn choice(&self) -> &Weak<DefaultChoice> {
        match self {
            Self::Manual(choice)
            | Self::Removal(choice)
            | Self::Login(choice)
            | Self::Resume(choice)
            | Self::Startup(choice) => choice,
        }
    }

    pub(super) fn is_following(&self) -> bool {
        !matches!(self, Self::Manual(_))
    }

    /// Removal uses the automatic retry policy. The deleting device still
    /// owns the choice when a later health check finds the same work.
    pub(super) fn owns_choice(&self) -> bool {
        matches!(self, Self::Manual(_) | Self::Removal(_))
    }
}

/// The switch as each session's start reaches it, its follows made for this machine's own device;
/// it holds the switch weakly, since the switch holds the provider sessions that hold it.
pub(crate) struct SwitchAccountStarts {
    switch: Weak<AccountSwitch>,
    locks: Arc<KeyedReadWriteLock<ProviderId>>,
    machine_device_id: DeviceId,
}

impl SwitchAccountStarts {
    /// Over `switch`, following for `machine_device_id`.
    pub(crate) fn new(switch: &Arc<AccountSwitch>, machine_device_id: DeviceId) -> Self {
        Self {
            switch: Arc::downgrade(switch),
            locks: Arc::clone(&switch.locks),
            machine_device_id,
        }
    }
}

// A provider's place among the follows a failed resume asked, let go as it drops.
struct AskedFollow<'follow> {
    switch: &'follow AccountSwitch,
    provider: &'follow ProviderId,
}

impl Drop for AskedFollow<'_> {
    fn drop(&mut self) {
        lock(&self.switch.follows_asked).remove(self.provider);
    }
}

// A press can publish the mark before the new home is free. Its wait does not
// replace an earlier move still in a driver, whose heading matters on a switch back.
pub(super) struct WaitingHome {
    choice: Weak<DefaultChoice>,
    // Keep each payer so a removal returning to it releases that target at once.
    targets: HashMap<MoveTarget, ProviderAccountId>,
    settled: watch::Sender<()>,
}

impl WaitingHome {
    fn new(choice: &Arc<DefaultChoice>, targets: HashMap<MoveTarget, ProviderAccountId>) -> Self {
        Self {
            choice: Arc::downgrade(choice),
            targets,
            settled: watch::channel(()).0,
        }
    }
}

/// Keeps the removal's choice through cleanup and the move, including when
/// cleanup fails. Cancellation or an unreadable current account releases its wait.
pub(crate) struct RemovalFollow {
    switch: Arc<AccountSwitch>,
    provider: ProviderId,
    choice: Arc<DefaultChoice>,
}

impl RemovalFollow {
    /// Follow the removal's mark after cleanup. A later choice supersedes it.
    pub(crate) fn start(self, actor: DeviceId) -> JoinHandle<()> {
        tokio::spawn(async move {
            let first = self
                .switch
                .follow_current(
                    self.provider.clone(),
                    actor,
                    MoveIntent::Removal(Arc::downgrade(&self.choice)),
                )
                .await;
            drop(self);
            first.await;
        })
    }
}

impl Drop for RemovalFollow {
    fn drop(&mut self) {
        self.switch
            .finish_home_wait(&self.provider, &Arc::downgrade(&self.choice));
    }
}

impl AccountSwitch {
    // Publish every explicit choice under the same hold as its mark.
    pub(super) fn select_home(&self, choice: &Arc<DefaultChoice>, plan: &SwitchPlan) {
        let targets = plan
            .followers
            .iter()
            .map(|follower| (follower.conversation.target, follower.account.clone()))
            .collect();
        let mut held = lock(&self.held_moves);
        held.frozen.retain(|(_, id), _| id != &plan.provider);
        held.waiting_home
            .insert(plan.provider.clone(), WaitingHome::new(choice, targets));
    }

    /// Transfer only already deferred conversations to the successor at publication.
    /// A thaw during cleanup or sign-in must observe the new wait before it can start.
    pub(crate) fn select_removal(
        self: &Arc<Self>,
        provider: &ProviderId,
        change: RemovalChoice,
    ) -> Option<RemovalFollow> {
        let (choice, successor) = match change {
            RemovalChoice::Unchanged => return None,
            RemovalChoice::Cleared => {
                let mut held = lock(&self.held_moves);
                held.waiting_home.remove(provider);
                held.frozen.retain(|(_, id), _| id != provider);
                return None;
            }
            RemovalChoice::Follow { choice, successor } => (choice, successor),
        };
        let mut held = lock(&self.held_moves);
        let mut targets = held
            .waiting_home
            .remove(provider)
            .map_or_else(HashMap::new, |prior| prior.targets);
        for (_, groups) in held.frozen.extract_if(|(_, id), _| id == provider) {
            for group in groups {
                targets.extend(group.targets);
            }
        }
        if let Some(to) = successor {
            // Only a settled payer can rule out a move. The follow will read
            // the binding again if a driver still owns an earlier handoff.
            targets.retain(|target, payer| {
                *payer != to
                    || held
                        .targets
                        .get(target)
                        .is_some_and(|pending| pending.provider == *provider)
            });
        }
        if !targets.is_empty() {
            held.waiting_home
                .insert(provider.clone(), WaitingHome::new(&choice, targets));
        }
        Some(RemovalFollow {
            switch: Arc::clone(self),
            provider: provider.clone(),
            choice,
        })
    }

    pub(super) fn finish_home_wait(&self, provider: &ProviderId, choice: &Weak<DefaultChoice>) {
        let mut held = lock(&self.held_moves);
        if held
            .waiting_home
            .get(provider)
            .is_some_and(|home| home.choice.ptr_eq(choice))
        {
            held.waiting_home.remove(provider);
        }
    }

    /// Follow the account whose login was established only while that choice is current.
    pub(crate) fn follow_login(
        self: &Arc<Self>,
        provider: ProviderId,
        to: ProviderAccountId,
        actor: DeviceId,
        after: Weak<DefaultChoice>,
    ) {
        let switch = Arc::clone(self);
        tokio::spawn(async move {
            let first_requests = switch
                .carry_out_once_free(provider, to, actor, MoveIntent::Login(after))
                .await;
            first_requests.await;
        });
    }

    /// Follows, for `actor`, the current account of a provider each time `notices` show it able
    /// to run: a sign-in on it succeeded, or its health crossed into signed in from any other state
    /// (an account first seen since the start counts as crossing), and at each signed-in reading
    /// of it while the provider's last follow saw a move fail; never on a reading that leaves it
    /// as it was otherwise. Where notices were missed, every provider's current account is
    /// checked. Quota readings and missed notices also wake capacity checks. Ends when the
    /// broadcast closes.
    pub(crate) async fn follow_accounts_able_to_run(
        self: Arc<Self>,
        mut notices: broadcast::Receiver<AccountUpdate>,
        actor: DeviceId,
    ) {
        let mut seen = HashSet::new();
        loop {
            match notices.recv().await {
                Ok(AccountUpdate::Health {
                    account,
                    established_login,
                    after,
                }) => {
                    let (provider, is_now_signed_in) = match &account {
                        ProviderAccount::Observed(observed) => (
                            &observed.provider,
                            observed.health_state == ObservedHealthState::Authenticated,
                        ),
                        ProviderAccount::Undecided(undecided) => (&undecided.provider, false),
                    };
                    let first = seen.insert(account.account_id().clone());
                    if is_now_signed_in
                        && account.is_default()
                        && (established_login
                            || first
                            || lock(&self.follows_owed).contains_key(provider))
                        && let Some(after) = after
                    {
                        self.follow_login(
                            provider.clone(),
                            account.account_id().clone(),
                            actor.clone(),
                            after,
                        );
                    }
                }
                Ok(AccountUpdate::Event(ProviderAccountNotification::AccountChanged {
                    account,
                })) => {
                    // A mark, rename or usage edit cannot establish a login.
                    seen.insert(account.account_id().clone());
                }
                Ok(AccountUpdate::Event(ProviderAccountNotification::AccountRemoved {
                    account_id,
                })) => {
                    seen.remove(&account_id);
                }
                Ok(AccountUpdate::Event(
                    ProviderAccountNotification::SignInCompleted { .. }
                    | ProviderAccountNotification::SignInCodeRequested { .. },
                )) => {}
                Ok(AccountUpdate::Event(ProviderAccountNotification::UsageWindowUpdated {
                    window,
                    ..
                })) => self.windows_changed(&window, &actor),
                // A change it missed may have left a current account able to run; a follow with
                // nothing to move moves none.
                Ok(AccountUpdate::Resync) | Err(RecvError::Lagged(_)) => {
                    seen.clear();
                    self.resync_quota(&actor);
                    for provider in self.deps.switch_legs.keys() {
                        let Some(after) =
                            self.deps.accounts.publication().await.automatic(provider)
                        else {
                            continue;
                        };
                        let switch = Arc::clone(&self);
                        let provider = provider.clone();
                        let actor = actor.clone();
                        tokio::spawn(async move {
                            let requests = switch
                                .follow_current(provider, actor, MoveIntent::Login(after))
                                .await;
                            requests.await;
                        });
                    }
                }
                Err(RecvError::Closed) => return,
            }
        }
    }

    // The follow of `provider`'s current account, read as it runs; a failed read is logged and
    // moves nothing.
    async fn follow_current(
        self: &Arc<Self>,
        provider: ProviderId,
        actor: DeviceId,
        intent: MoveIntent,
    ) -> BoxFuture<'static, ()> {
        let current = self
            .deps
            .account_reader
            .current_account(provider.clone())
            .await;
        let to = match current {
            Ok(CurrentProviderAccount::Current(to)) => to,
            Ok(CurrentProviderAccount::NoneRegistered) => {
                return futures::future::ready(()).boxed();
            }
            Err(error) => {
                tracing::warn!(
                    error = &*error as &(dyn Error + 'static),
                    "a provider's current account could not be read, so the sessions following it \
                     stay where they are"
                );
                return futures::future::ready(()).boxed();
            }
        };
        self.carry_out_once_free(provider, to, actor, intent).await
    }

    // Only the latest choice can move followers. A change while waiting for the home may have
    // invalidated either its mark or its login.
    pub(super) async fn read_current_followers(
        &self,
        provider: ProviderId,
        to: ProviderAccountId,
        intent: &MoveIntent,
        thawed: Option<(SessionId, MoveOwnership)>,
    ) -> Option<Vec<Follower>> {
        if !self
            .deps
            .accounts
            .publication()
            .await
            .is_latest(&provider, intent.choice())
        {
            return None;
        }
        let account = match self.deps.accounts.read(to.clone()).await {
            Ok(account) if account.is_default => account,
            Ok(_) | Err(ProviderAccountRegistryError::NotFound) => return None,
            Err(error) => {
                tracing::warn!(
                    error = &error as &(dyn Error + 'static),
                    "an account made current while it was in use could not be read, so its \
                     sessions stay where they are"
                );
                return None;
            }
        };
        let checked = match intent {
            MoveIntent::Startup(_) | MoveIntent::Removal(_) | MoveIntent::Resume(_) => Ok(()),
            MoveIntent::Login(_)
                if !matches!(
                    derive_account_readiness(&account),
                    ProviderReadiness::Authenticated { .. }
                ) =>
            {
                return None;
            }
            MoveIntent::Manual(_) | MoveIntent::Login(_) => self.refuse_dead_target(&account).await,
        };
        match checked {
            Ok(()) => {}
            // The mark stays where the press put it, and no session is sent onto an account that
            // cannot run.
            Err(HandlerError::Refused(_)) => return None,
            Err(error @ (HandlerError::Internal(_) | HandlerError::Canceled)) => {
                tracing::warn!(
                    error = &error as &(dyn Error + 'static),
                    "an account made current while it was in use could not be checked, so its \
                     sessions stay where they are"
                );
                return None;
            }
        }
        match self.read_targets(provider, to, thawed).await {
            Ok(followers) => Some(followers),
            Err(error) => {
                tracing::warn!(
                    error = &*error as &(dyn Error + 'static),
                    "the sessions to move onto an account made current while it was in use could \
                     not be read, so they stay where they are"
                );
                None
            }
        }
    }
}

impl SessionAccountStarts for SwitchAccountStarts {
    fn check_capacity(
        &self,
        session: SessionId,
        binding: &AgentProviderBinding,
    ) -> Option<BoxFuture<'static, ()>> {
        self.switch
            .upgrade()?
            .before_opening(session, binding, &self.machine_device_id)
    }

    fn provider_locks(&self) -> &KeyedReadWriteLock<ProviderId> {
        &self.locks
    }

    fn watch_hand_over(
        &self,
        session: SessionId,
        destination: &SessionLead,
    ) -> Option<HandOverFollow> {
        let switch = self.switch.upgrade()?;
        // The lead's switch lock serializes enrollment through settlement. The provider's
        // own lock covers each follower read and its registration for delayed delivery.
        lock(&switch.held_moves)
            .hand_overs
            .insert(session, destination.clone());
        Some(HandOverFollow::new(move || {
            switch.finish_hand_over(session);
        }))
    }

    fn pending_move(
        &self,
        target: MoveTarget,
        provider: &ProviderId,
    ) -> Option<tokio::sync::watch::Receiver<()>> {
        let switch = self.switch.upgrade()?;
        let held = lock(&switch.held_moves);
        if let Some(home) = held.waiting_home.get(provider)
            && home.targets.contains_key(&target)
        {
            return Some(home.settled.subscribe());
        }
        if let Some(wait) = held
            .frozen
            .get(&(target.session_id, provider.clone()))
            .and_then(|groups| groups.iter().find_map(|group| group.pending_move(target)))
        {
            return Some(wait);
        }
        held.targets
            .get(&target)
            .filter(|pending| pending.provider == *provider)
            .map(|pending| pending.settled.subscribe())
    }

    fn hold_account_free(
        &self,
        provider_account_id: ProviderAccountId,
    ) -> BoxFuture<'_, Result<Option<Arc<InFlightGuard>>, DomainError>> {
        let switch = self.switch.upgrade();
        async move {
            let Some(switch) = switch else {
                return Ok(None);
            };
            switch
                .wait_for_account(&provider_account_id)
                .await
                .map(Some)
        }
        .boxed()
    }

    fn follow_if_account_gone(&self, provider: ProviderId, provider_account_id: ProviderAccountId) {
        let Some(switch) = self.switch.upgrade() else {
            return;
        };
        let actor = self.machine_device_id.clone();
        drop(tokio::spawn(async move {
            match switch.deps.accounts.read(provider_account_id).await {
                Err(ProviderAccountRegistryError::NotFound) => {}
                Ok(_) => return,
                Err(error) => {
                    tracing::warn!(
                        error = &error as &(dyn Error + 'static),
                        "the account a resume failed on could not be read, so its provider's \
                         current account is not followed again"
                    );
                    return;
                }
            }
            if !lock(&switch.follows_asked).insert(provider.clone()) {
                return;
            }
            // Let go however the follow ends, an abort among them, so a later failed resume asks
            // again.
            let _asked = AskedFollow {
                switch: &switch,
                provider: &provider,
            };
            let Some(after) = switch
                .deps
                .accounts
                .publication()
                .await
                .automatic(&provider)
            else {
                return;
            };
            let requests = switch
                .follow_current(provider.clone(), actor, MoveIntent::Resume(after))
                .await;
            requests.await;
        }));
    }
}
