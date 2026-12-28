//! The account that owns a charge, including charges reported after a service stops.

use std::sync::{Arc, OnceLock};

use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_provider::usage_delta_accountant::MeteredUsageDelta;

use super::CodexService;
use crate::service::home::CodexHomeKind;
use crate::service::switching::CodexSwitchingAccount;
use crate::telemetry::sighting::RequestPayers;

/// The accounts one service runs on through its life.
#[derive(Clone)]
pub(crate) enum CodexAccountTimeline {
    /// A home of one account, `None` on a home of none.
    Fixed(Option<ProviderAccountId>),
    /// A service launched on the named account's API key.
    ApiKey(ProviderAccountId),
    /// The switching service's carried account and its changes.
    Switching(SwitchingTimeline),
}

/// A restored exporter may send work from before the first login we witnessed.
#[derive(Clone)]
pub(crate) struct SwitchingTimeline {
    switching: Arc<CodexSwitchingAccount>,
    requests: Arc<RequestPayers>,
    joined_login: Option<Arc<OnceLock<u64>>>,
}

impl CodexAccountTimeline {
    /// Exact response evidence takes precedence over the time Codex wrote the line.
    pub(crate) fn response_account(
        &self,
        thread: &str,
        turn: &str,
        response_id: &str,
        at_ms: u64,
    ) -> Option<ProviderAccountId> {
        if let Self::Switching(timeline) = self
            && let Some(payer) = timeline.requests.rollout(thread, turn, response_id)
        {
            return Some(payer);
        }
        self.account_at(at_ms)
    }

    /// The account proven for this event in Unix milliseconds. Zero means no date,
    /// so only a fixed account or a service with one known payer can identify it.
    pub(crate) fn account_at(&self, at_ms: u64) -> Option<ProviderAccountId> {
        self.account_during(at_ms, at_ms)
    }

    /// One payer for the entire possible request interval, inclusive in Unix milliseconds.
    /// An inverted interval gives no more evidence than an undated event.
    pub(crate) fn account_during(&self, start_ms: u64, end_ms: u64) -> Option<ProviderAccountId> {
        let start_ms = if start_ms <= end_ms { start_ms } else { 0 };
        match self {
            Self::Fixed(provider_account_id) => provider_account_id.clone(),
            Self::ApiKey(account) => Some(account.clone()),
            Self::Switching(timeline) => {
                if let Some(login) = &timeline.joined_login
                    && start_ms <= *login.get()?
                {
                    return None;
                }
                timeline.switching.carried_account_during(
                    start_ms,
                    end_ms,
                    timeline.joined_login.is_none(),
                )
            }
        }
    }

    /// A launch with an explicit login can identify its pricing even if the account read fails.
    pub(crate) fn uses_plan(&self, account: &ProviderAccountId) -> Option<bool> {
        match self {
            Self::Fixed(_) => None,
            Self::ApiKey(launched) => (account == launched).then_some(false),
            Self::Switching(timeline) => timeline.switching.uses_plan(account),
        }
    }
}

impl CodexService {
    /// The payer of an admitted request that produced this token interval, if identified.
    pub(crate) fn stream_account(&self, delta: &MeteredUsageDelta) -> Option<ProviderAccountId> {
        if delta.request.web_search_requests.is_some() {
            return None;
        }
        self.request_payers.stream(
            &delta.thread_id,
            delta.attributed_turn_id.as_deref()?,
            &delta.axis_deltas,
        )
    }

    /// The account the service runs on: its home's, or the one the switching service carries;
    /// `None` on the person's own folder, the daemon's own folders for one read or sign-in, and a
    /// switching service handed no account yet. No switch lands after the end of time.
    pub(crate) fn provider_account_id(&self) -> Option<ProviderAccountId> {
        self.account_at(u64::MAX)
    }

    /// The payer at the event's time in Unix milliseconds, if the service can establish it.
    pub(crate) fn account_at(&self, at_ms: u64) -> Option<ProviderAccountId> {
        self.account_timeline().account_at(at_ms)
    }

    /// A former daemon's export tag has unknown history until this launch confirms a login.
    pub(crate) fn launch_timeline(&self, joined: bool) -> CodexAccountTimeline {
        let mut accounts = self.account_timeline();
        if let CodexAccountTimeline::Switching(timeline) = &mut accounts {
            timeline.joined_login = timeline.switching.launch_login(joined);
        }
        accounts
    }

    /// The switching account's changes, else the home's one account.
    pub(crate) fn account_timeline(&self) -> CodexAccountTimeline {
        match &self.home.kind {
            CodexHomeKind::Switching => CodexAccountTimeline::Switching(SwitchingTimeline {
                switching: Arc::clone(&self.dependencies.switching),
                requests: Arc::clone(&self.request_payers),
                joined_login: None,
            }),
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
