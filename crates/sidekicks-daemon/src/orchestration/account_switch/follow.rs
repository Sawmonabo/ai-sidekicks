//! The follow of a provider's current account: each lead that follows the current account and
//! stands on another moves onto it through the switch's own move, as a switch onto that account
//! would move it, so its next run starts there. It runs after every removal, each time the
//! account notices show the current account able to run (a sign-in on it succeeded, or its health
//! crossed into signed in), at each signed-in reading of it while a move of its last follow
//! failed, and after a pasted token or key leaves the current account able to run. A removal
//! first records the removed account's home, which it leaves on disk, as the one holding each
//! lead's conversation there, before its marking write while the account still resolves and once
//! more after it, so every later move or resume finds the conversation.

use std::collections::HashMap;
use std::error::Error;
use std::sync::Arc;

use sidekicks_contracts::provider::account::record::{
    ObservedHealthState, ProviderAccount, ProviderAccountId, ProviderAccountNotification,
    ProviderSignInOutcome,
};
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::trust_statement::DeviceId;
use sidekicks_provider::account::errors::ProviderAccountRegistryError;
use sidekicks_provider::account::registry::removal::MarkedRemoval;
use sidekicks_provider::account::resolver::credential_home_folders;
use sidekicks_provider::driver::contract::account::SessionToMove;
use sidekicks_provider::driver::{CurrentProviderAccount, ProviderAccountFolders};
use sidekicks_std::mutex_lock::lock;
use tokio::sync::broadcast;
use tokio::sync::broadcast::error::RecvError;
use tokio::task::JoinHandle;

use super::{AccountSwitch, LeadsToRead};

// The home of an account being removed, with its provider.
struct RemovedAccountHome {
    provider: ProviderId,
    account_id: ProviderAccountId,
    folders: ProviderAccountFolders,
}

impl AccountSwitch {
    /// Has the driver of `account_id`'s provider record the account's home as the one holding the
    /// conversation of each lead that follows the current account and stands on it, before its
    /// removal, while it still resolves. Nothing is recorded where the account is not registered,
    /// which its removal then refuses; a failed read and a lead not kept are logged, the record
    /// after the removal's marking write covering them.
    pub(crate) async fn keep_homes_before_removal(&self, account_id: &ProviderAccountId) {
        let provider = match self.deps.accounts.read(account_id.clone()).await {
            Ok(account) => account.provider,
            Err(ProviderAccountRegistryError::NotFound) => return,
            Err(error) => {
                tracing::warn!(
                    error = &error as &(dyn Error + 'static),
                    "an account being removed could not be read, so its sessions' conversations \
                     are recorded in its home only after its removal is marked"
                );
                return;
            }
        };
        let folders = match self
            .deps
            .account_reader
            .resolve_account_folders(account_id.clone())
            .await
        {
            Ok(folders) => folders,
            Err(error) => {
                tracing::warn!(
                    error = &error as &(dyn Error + 'static),
                    "the home of an account being removed could not be read, so its sessions' \
                     conversations are recorded there only after its removal is marked"
                );
                return;
            }
        };
        self.keep_homes(&RemovedAccountHome {
            provider,
            account_id: account_id.clone(),
            folders,
        })
        .await;
    }

    /// Follows the current account of the provider whose account `account_id` the removal
    /// `marked`, for `actor`, on a task of its own, first recording the removed account's home,
    /// built from the removal's own answer, in each lead that follows the current account and
    /// still stands on it. Answers the task, which ends as
    /// [`AccountSwitch::follow_current_account`]'s does.
    pub(crate) fn follow_removal(
        self: &Arc<Self>,
        account_id: ProviderAccountId,
        marked: &MarkedRemoval,
        actor: DeviceId,
    ) -> JoinHandle<()> {
        let home = RemovedAccountHome {
            provider: marked.provider.clone(),
            account_id,
            folders: credential_home_folders(
                self.deps.accounts.provider_descriptor(&marked.provider),
                &marked.credential_home,
            ),
        };
        let switch = Arc::clone(self);
        tokio::spawn(async move {
            switch.keep_homes(&home).await;
            switch.follow_current(home.provider, actor).await;
        })
    }

    /// Moves each of `provider`'s leads that follows its current account and stands on another
    /// onto it, for `actor`, on a task of its own: once no sign-in or reset holds the current
    /// account, under the provider's lock, and only while it still holds the mark, whether or not
    /// it can run. Nothing moves where the provider has no current account. Answers the task,
    /// which ends once every move has landed and each moved lead's first request has settled.
    pub(crate) fn follow_current_account(
        self: &Arc<Self>,
        provider: ProviderId,
        actor: DeviceId,
    ) -> JoinHandle<()> {
        let switch = Arc::clone(self);
        tokio::spawn(async move { switch.follow_current(provider, actor).await })
    }

    /// Follows, for `actor`, the current account of a provider each time `notices` show it able
    /// to run: a sign-in on it succeeded, or its health crossed into signed in from any other state
    /// (an account first seen since the start counts as crossing), and at each signed-in reading
    /// of it while the provider's last follow saw a move fail; never on a reading that leaves it
    /// as it was otherwise. Where notices were missed, every provider's current account is
    /// followed. Ends when the broadcast closes; an account a sign-in names that cannot be read is
    /// logged.
    pub(crate) async fn follow_accounts_able_to_run(
        self: Arc<Self>,
        mut notices: broadcast::Receiver<ProviderAccountNotification>,
        actor: DeviceId,
    ) {
        // Whether each account's last health published was signed in, one entry per account seen.
        let mut is_signed_in: HashMap<ProviderAccountId, bool> = HashMap::new();
        loop {
            match notices.recv().await {
                Ok(ProviderAccountNotification::SignInCompleted {
                    account_id,
                    outcome: ProviderSignInOutcome::Succeeded,
                    ..
                }) => match self.deps.accounts.read(account_id).await {
                    Ok(account) if account.is_default => {
                        drop(self.follow_current_account(account.provider, actor.clone()));
                    }
                    Ok(_) | Err(ProviderAccountRegistryError::NotFound) => {}
                    Err(error) => tracing::warn!(
                        error = &error as &(dyn Error + 'static),
                        "an account signed in could not be read, so the sessions following its \
                         provider's current account stay where they are"
                    ),
                },
                Ok(ProviderAccountNotification::AccountChanged { account }) => {
                    let (provider, is_now_signed_in) = match &account {
                        ProviderAccount::Observed(observed) => (
                            &observed.provider,
                            observed.health_state == ObservedHealthState::Authenticated,
                        ),
                        ProviderAccount::Undecided(undecided) => (&undecided.provider, false),
                    };
                    let was_signed_in =
                        is_signed_in.insert(account.account_id().clone(), is_now_signed_in);
                    let is_crossing = was_signed_in != Some(true);
                    if is_now_signed_in
                        && account.is_default()
                        && (is_crossing || lock(&self.follows_owed).contains_key(provider))
                    {
                        drop(self.follow_current_account(provider.clone(), actor.clone()));
                    }
                }
                Ok(ProviderAccountNotification::AccountRemoved { account_id }) => {
                    is_signed_in.remove(&account_id);
                }
                Ok(
                    ProviderAccountNotification::SignInCompleted { .. }
                    | ProviderAccountNotification::SignInCodeRequested { .. }
                    | ProviderAccountNotification::UsageWindowUpdated { .. },
                ) => {}
                // A change it missed may have left a current account able to run; a follow with
                // nothing to move moves none.
                Err(RecvError::Lagged(_)) => {
                    for provider in self.deps.switch_legs.keys() {
                        drop(self.follow_current_account(provider.clone(), actor.clone()));
                    }
                }
                Err(RecvError::Closed) => return,
            }
        }
    }

    // The follow of `provider`'s current account, read as it runs; a failed read is logged and
    // moves nothing.
    async fn follow_current(self: &Arc<Self>, provider: ProviderId, actor: DeviceId) {
        let current = self
            .deps
            .account_reader
            .current_account(provider.clone())
            .await;
        let to = match current {
            Ok(CurrentProviderAccount::Current(to)) => to,
            Ok(CurrentProviderAccount::NoneRegistered) => return,
            Err(error) => {
                tracing::warn!(
                    error = &*error as &(dyn Error + 'static),
                    "a provider's current account could not be read, so the sessions following it \
                     stay where they are"
                );
                return;
            }
        };
        let first_requests = self.carry_out_once_free(provider, to, actor, true).await;
        first_requests.await;
    }

    // Has the driver record `home` as the one holding the conversation of each lead on its
    // account that follows the current account, where the lead's binding names none yet, logging
    // each lead not kept.
    async fn keep_homes(&self, home: &RemovedAccountHome) {
        let Some(legs) = self.deps.switch_legs.get(&home.provider) else {
            return;
        };
        let leads = match self
            .read_leads(
                home.provider.clone(),
                LeadsToRead::On(home.account_id.clone()),
            )
            .await
        {
            Ok(leads) => leads,
            Err(error) => {
                tracing::warn!(
                    error = &*error as &(dyn Error + 'static),
                    "the sessions on an account being removed could not be read, so their \
                     conversations are not recorded in its home"
                );
                return;
            }
        };
        if leads.is_empty() {
            return;
        }
        let sessions = leads
            .into_iter()
            .map(|lead| SessionToMove {
                session_id: lead.landing.session_id,
                binding_id: lead.binding_id,
            })
            .collect();
        let unkept = legs
            .keep_conversation_homes(home.folders.clone(), sessions)
            .await;
        for (session_id, error) in unkept {
            tracing::warn!(
                %session_id,
                error = &error as &(dyn Error + 'static),
                "the home of a session's conversation was not recorded for its account's removal"
            );
        }
    }
}
