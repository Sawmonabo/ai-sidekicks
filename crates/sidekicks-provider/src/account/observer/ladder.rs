//! A throttle holds the account for the provider's delay or, when absent, ten minutes,
//! then twenty, forty and an hour. The account row keeps the hold across restarts.

use std::time::{Duration, SystemTime};

use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::wire::instant::WireInstant;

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
pub(super) async fn climb(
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
