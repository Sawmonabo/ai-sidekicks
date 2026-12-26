//! A full account row is authoritative only while its publication is ordered with the other
//! reads and default changes. Keep this hold last and short, from the final database read or
//! mark change through the synchronous broadcast and schedule change. Never hold it across
//! driver or folder work.

use std::collections::HashMap;
use std::sync::{Arc, Weak};

use sidekicks_contracts::provider::account::record::{
    ProviderAccount, ProviderAccountId, ProviderAccountNotification,
};
use sidekicks_contracts::provider::id::ProviderId;
use tokio::sync::MutexGuard;

use super::{ProviderAccountRegistry, RegisteredAccount};
use crate::account::errors::ProviderAccountRegistryError;

/// A notification on the account plane's single broadcast. Only a real health observation or a
/// sign-in can start an automatic move. The cause stays local to the daemon.
#[derive(Clone)]
pub enum AccountUpdate {
    /// A wire event, including settings and default changes.
    Event(ProviderAccountNotification),
    /// An actual login or health reading, including which choice it can follow.
    Health {
        /// The registered row at publication.
        account: ProviderAccount,
        /// A successful sign-in or a reading that restored the account's login.
        established_login: bool,
        /// A pending switch or removal owns the move itself, leaving this absent.
        after: Option<Weak<DefaultChoice>>,
    },
    /// A committed change could not be read. Subscribers must take a new snapshot.
    Resync,
}

/// A switch or removal keeps its choice alive until its own moves settle. Two presses on the
/// same account have different identities even if the observed credential did not change.
pub struct DefaultChoice;

/// One identifier per provider, retained even after its owner has finished moving sessions.
pub(super) type Choices = HashMap<ProviderId, Weak<DefaultChoice>>;

/// The right to publish a current row or a removal before the next such publication.
pub struct AccountPublication<'registry> {
    registry: &'registry ProviderAccountRegistry,
    choices: MutexGuard<'registry, Choices>,
}

impl AccountUpdate {
    /// The wire event, or `None` when a new subscription and snapshot are needed.
    pub fn into_notification(self) -> Option<ProviderAccountNotification> {
        match self {
            Self::Event(event) => Some(event),
            Self::Health { account, .. } => {
                Some(ProviderAccountNotification::AccountChanged { account })
            }
            Self::Resync => None,
        }
    }
}

impl ProviderAccountRegistry {
    /// Order the final account read or mark write with its publication.
    pub async fn publication(&self) -> AccountPublication<'_> {
        AccountPublication {
            registry: self,
            choices: self.publications.lock().await,
        }
    }
}

impl AccountPublication<'_> {
    /// Supersede any earlier choice before notices can react to the new default. An explicit
    /// switch keeps the returned claim until its moves settle.
    pub fn choose(&mut self, provider: &ProviderId) -> Arc<DefaultChoice> {
        let choice = Arc::new(DefaultChoice);
        self.choices
            .insert(provider.clone(), Arc::downgrade(&choice));
        choice
    }

    /// Only the latest request can still move sessions after waiting for a home.
    pub fn is_latest(&self, provider: &ProviderId, choice: &Weak<DefaultChoice>) -> bool {
        self.choices.get(provider).map_or_else(
            || choice.ptr_eq(&Weak::new()),
            |latest| choice.ptr_eq(latest),
        )
    }

    /// A follow may act on this choice only if the person is no longer moving the sessions.
    pub fn automatic(&self, provider: &ProviderId) -> Option<Weak<DefaultChoice>> {
        let latest = self.choices.get(provider).cloned().unwrap_or_default();
        (latest.strong_count() == 0).then_some(latest)
    }

    /// Attach the move permitted at the time the login was observed.
    pub(in crate::account) fn health(
        &self,
        account: &RegisteredAccount,
        established_login: bool,
    ) -> AccountUpdate {
        AccountUpdate::Health {
            after: self.automatic(&account.provider),
            account: account.to_provider_account(),
            established_login,
        }
    }

    /// Read the changed row under the publication hold. A removal has its own notice. Any other
    /// failure tells subscribers to reload and propagates the original cause.
    pub async fn read(
        &self,
        id: ProviderAccountId,
    ) -> Result<RegisteredAccount, ProviderAccountRegistryError> {
        self.registry.read(id).await.inspect_err(|error| {
            if !matches!(error, ProviderAccountRegistryError::NotFound) {
                self.resync();
            }
        })
    }

    /// Ask subscribers for a new snapshot when no reliable change can be sent.
    pub(super) fn resync(&self) {
        if let Some(publisher) = &self.registry.publisher {
            publisher.send_update(AccountUpdate::Resync);
        }
    }
}
