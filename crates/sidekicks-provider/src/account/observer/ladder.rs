//! A throttle holds the account for the provider's delay or, when absent, ten minutes,
//! then twenty, forty and an hour. The account row keeps the hold across restarts.

use std::sync::{Arc, Weak};
use std::time::{Duration, SystemTime};

use sidekicks_contracts::provider::account::record::{CredentialGeneration, ProviderAccountId};
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_std::mutex_lock::lock;

use super::ObserverShared;
use crate::account::errors::ProviderAccountRegistryError;
use crate::account::registry::read_hold::ReadHold;
use crate::account::registry::{ProviderAccountRegistry, RegisteredAccount};

// How long each rung holds, the last one for every rung past it.
const READ_HOLD_STEPS: [Duration; 4] = [
    Duration::from_mins(10),
    Duration::from_mins(20),
    Duration::from_mins(40),
    Duration::from_mins(60),
];

/// When `account_id`'s hold ends where one is in force at `now`, else `None`. Fails when the
/// account cannot be read.
pub(super) async fn hold_in_force(
    registry: &ProviderAccountRegistry,
    account_id: &ProviderAccountId,
    now: SystemTime,
) -> Result<Option<WireInstant>, ProviderAccountRegistryError> {
    let hold = registry.read_hold(account_id.clone()).await?;
    Ok(hold.held_until.filter(|until| {
        until
            .timestamp()
            .is_some_and(|until| until > timestamp(now))
    }))
}

/// Advance the original login's hold, using its own retry time when available.
/// Fails when the account changed or cannot be written.
async fn climb(
    registry: &ProviderAccountRegistry,
    account: &RegisteredAccount,
    now: SystemTime,
    retry_after: Option<Duration>,
) -> Result<ReadHold, ProviderAccountRegistryError> {
    let advised = retry_after
        .filter(|delay| !delay.is_zero())
        .and_then(|delay| now.checked_add(delay))
        .and_then(|until| jiff::Timestamp::try_from(until).ok())
        .and_then(WireInstant::from_timestamp);
    registry
        .climb_read_hold(
            account,
            &READ_HOLD_STEPS
                .map(|step| advised.clone().unwrap_or_else(|| wire_instant(now + step))),
        )
        .await
}

/// `now` as the stored instant.
pub(super) fn wire_instant(now: SystemTime) -> WireInstant {
    WireInstant::from_timestamp(timestamp(now)).expect("the clock reads after year 0000")
}

/// `now` as a timestamp, the latest one for an instant past what a timestamp holds.
pub(super) fn timestamp(now: SystemTime) -> jiff::Timestamp {
    jiff::Timestamp::try_from(now).unwrap_or(jiff::Timestamp::MAX)
}

/// A driver's supplementary reads share the account observer's throttle and
/// failure history without extending its lifetime or taking the login's home.
#[derive(Clone)]
pub struct UsageReadGate {
    pub(super) shared: Weak<ObserverShared>,
    pub(super) provider: ProviderId,
}

/// The result of the usage operation alone. A successful read here does not
/// establish a sign-in or assert that the driver observed every window.
pub enum UsageReadOutcome {
    /// Confirmed usage figures.
    Answered,
    /// No usable figures were obtained.
    Unanswered,
    /// Explicit throttle with this operation's own delay when supplied.
    Throttled(Option<Duration>),
    /// The original credential was withdrawn before dispatch.
    Skipped,
}

impl UsageReadGate {
    pub(super) fn attach(shared: &Arc<ObserverShared>) {
        for (provider, legs) in &shared.legs {
            if let Some(filing) = legs.quota_filing() {
                filing.watch_reads(Self {
                    shared: Arc::downgrade(shared),
                    provider: provider.clone(),
                });
            }
        }
    }

    /// Run a supplementary read only if this account is free and its hold expired.
    /// Recheck the captured generation at the provider. Fails on registry errors.
    pub async fn try_read<T>(
        &self,
        id: &ProviderAccountId,
        read: impl AsyncFnOnce(CredentialGeneration) -> (T, UsageReadOutcome),
    ) -> Result<Option<T>, ProviderAccountRegistryError> {
        let Some(shared) = self.shared.upgrade() else {
            return Ok(None);
        };
        let Ok(_usage) = shared.usage_reads.try_acquire(id.clone()) else {
            return Ok(None);
        };
        let account = shared.registry.read(id.clone()).await?;
        if account.provider != self.provider {
            return Ok(None);
        }
        let generation = account.credential_generation;
        let hold = shared.registry.read_hold(id.clone()).await?;
        if hold
            .held_until
            .as_ref()
            .and_then(WireInstant::timestamp)
            .is_some_and(|until| until > timestamp(shared.wall_clock.now()))
        {
            return Ok(None);
        }
        let (answer, outcome) = read(generation).await;
        match outcome {
            UsageReadOutcome::Skipped => {}
            UsageReadOutcome::Answered => {
                if hold.rung > 0 {
                    shared.registry.clear_read_hold(id, generation).await?;
                }
            }
            UsageReadOutcome::Unanswered | UsageReadOutcome::Throttled(_) => {
                let now = shared.wall_clock.now();
                lock(&shared.accounts)
                    .entry(id.clone())
                    .or_default()
                    .failed_at = Some((generation, wire_instant(now)));
                if let UsageReadOutcome::Throttled(delay) = outcome {
                    shared.throttle_usage(&account, now, delay).await?;
                }
            }
        }
        Ok(Some(answer))
    }
}

impl ObserverShared {
    // A first throttle can leave health unchanged. Withdraw the affected wakes
    // independently of whether the request was made on a live service.
    pub(super) async fn throttle_usage(
        self: &Arc<Self>,
        account: &RegisteredAccount,
        now: SystemTime,
        delay: Option<Duration>,
    ) -> Result<ReadHold, ProviderAccountRegistryError> {
        let _publication = self.registry.publication().await;
        let hold = climb(&self.registry, account, now, delay).await?;
        self.windows.apply_hold(&account.account_id, &hold);
        Arc::clone(self).spawn_wake_update();
        Ok(hold)
    }
}
