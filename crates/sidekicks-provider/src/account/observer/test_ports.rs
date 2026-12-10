//! Stand-ins for the observer's ports where a test reads none of them: a usage record no test
//! reads and no turn live on any account.

use std::error::Error;

use futures::FutureExt as _;
use futures::future::BoxFuture;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::instant::WireInstant;

use crate::account::observer::AccountLiveTurns;
use crate::port::usage_sink::{
    MeteredUsage, PricedRequest, ProviderQuotaWindow, RecordedUsage, UsageSink,
};
use crate::usage_delta_accountant::UsageAxisCounts;

/// A usage record no test reads, for an observer over providers with no limits read or window
/// turn; every write fails.
pub struct UnreadUsage;

/// No turn live on any account.
pub struct NoLiveTurns;

impl UsageSink for UnreadUsage {
    fn record_metered(
        &self,
        _metered: MeteredUsage,
    ) -> BoxFuture<'_, Result<Option<RecordedUsage>, Box<dyn Error + Send + Sync>>> {
        async { Err("no turn is metered here".into()) }.boxed()
    }

    fn record_cost(
        &self,
        _request: PricedRequest,
    ) -> BoxFuture<'_, Result<(), Box<dyn Error + Send + Sync>>> {
        async { Err("no request is priced here".into()) }.boxed()
    }

    fn record_quota_windows(
        &self,
        _provider: ProviderId,
        _provider_account_id: ProviderAccountId,
        _windows: Vec<ProviderQuotaWindow>,
    ) -> BoxFuture<'_, Result<(), Box<dyn Error + Send + Sync>>> {
        async { Err("no window is read here".into()) }.boxed()
    }

    fn record_whole_quota_windows(
        &self,
        _provider: ProviderId,
        _provider_account_id: ProviderAccountId,
        _windows: Vec<ProviderQuotaWindow>,
    ) -> BoxFuture<'_, Result<(), Box<dyn Error + Send + Sync>>> {
        async { Err("no window is read here".into()) }.boxed()
    }

    fn read_prior_emitted(
        &self,
        _session_id: SessionId,
        _thread_id: String,
    ) -> BoxFuture<'_, Result<UsageAxisCounts, Box<dyn Error + Send + Sync>>> {
        async { Err("no thread resumes here".into()) }.boxed()
    }

    fn read_thread_speed_at(
        &self,
        _session_id: SessionId,
        _at: WireInstant,
    ) -> BoxFuture<'_, Result<Option<String>, Box<dyn Error + Send + Sync>>> {
        async { Ok(None) }.boxed()
    }

    fn read_run_at(
        &self,
        _session_id: SessionId,
        _at: WireInstant,
    ) -> BoxFuture<'_, Result<Option<RunId>, Box<dyn Error + Send + Sync>>> {
        async { Ok(None) }.boxed()
    }
}

impl AccountLiveTurns for NoLiveTurns {
    fn sessions_with_live_turns(&self, _provider_account_id: &ProviderAccountId) -> Vec<SessionId> {
        Vec::new()
    }
}
