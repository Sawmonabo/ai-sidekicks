//! The account that owns a charge, including charges reported after a service stops.

use std::sync::Arc;

use sidekicks_contracts::provider::account::record::ProviderAccountId;

use super::CodexService;
use crate::service::home::CodexHomeKind;
use crate::service::switching::CodexSwitchingAccount;

/// The accounts one service runs on through its life.
#[derive(Clone)]
pub(crate) enum CodexAccountTimeline {
    /// A home of one account, `None` on a home of none.
    Fixed(Option<ProviderAccountId>),
    /// A service launched on the named account's API key.
    ApiKey(ProviderAccountId),
    /// The switching service's carried account and its changes.
    Switching(Arc<CodexSwitchingAccount>),
}

impl CodexAccountTimeline {
    /// The account run on at `at_ms`, in Unix milliseconds.
    pub(crate) fn account_at(&self, at_ms: u64) -> Option<ProviderAccountId> {
        match self {
            Self::Fixed(provider_account_id) => provider_account_id.clone(),
            Self::ApiKey(account) => Some(account.clone()),
            Self::Switching(switching) => switching.carried_account_at(at_ms),
        }
    }

    /// A launch with an explicit login can identify its pricing even if the account read fails.
    pub(crate) fn uses_plan(&self, account: &ProviderAccountId) -> Option<bool> {
        match self {
            Self::Fixed(_) => None,
            Self::ApiKey(launched) => (account == launched).then_some(false),
            Self::Switching(switching) => switching.uses_plan(account),
        }
    }
}

impl CodexService {
    /// The account the service runs on: its home's, or the one the switching service carries;
    /// `None` on the person's own folder, the daemon's own folders for one read or sign-in, and a
    /// switching service handed no account yet. No switch lands after the end of time.
    pub(crate) fn provider_account_id(&self) -> Option<ProviderAccountId> {
        self.account_at(u64::MAX)
    }

    /// The account the service ran on at `at_ms`, in Unix milliseconds: the account a switching
    /// service carried then, else its home's; `None` where [`Self::provider_account_id`] is.
    pub(crate) fn account_at(&self, at_ms: u64) -> Option<ProviderAccountId> {
        self.account_timeline().account_at(at_ms)
    }

    /// The accounts the service runs on through its life, which a charge of its launch keeps past
    /// the service's end: the switching account's changes, else its home's one account.
    pub(crate) fn account_timeline(&self) -> CodexAccountTimeline {
        match &self.home.kind {
            CodexHomeKind::Switching => {
                CodexAccountTimeline::Switching(Arc::clone(&self.dependencies.switching))
            }
            CodexHomeKind::ApiKeyAccount(account) => CodexAccountTimeline::ApiKey(account.clone()),
            CodexHomeKind::Account(_)
            | CodexHomeKind::PersonalFolder
            | CodexHomeKind::CapabilityRead
            | CodexHomeKind::McpSignIn
            | CodexHomeKind::RemovedAccount
            | CodexHomeKind::TokenStatusRead => {
                CodexAccountTimeline::Fixed(self.home.provider_account_id().cloned())
            }
        }
    }
}
