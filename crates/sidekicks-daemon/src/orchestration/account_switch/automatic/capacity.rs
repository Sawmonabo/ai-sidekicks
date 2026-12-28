//! Compare only current, unexpired readings the provider maps to the requested model.

use std::time::SystemTime;

use sidekicks_contracts::machine::settings::AccountSwitchPolicy;
use sidekicks_contracts::provider::account::record::{
    ProviderAccountHealthState, ProviderAccountUsageWindow, ProviderAuthMode,
};
use sidekicks_contracts::provider::driver::usage_limit::ProviderUsageLimitSignal;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_provider::account::observer::{OBSERVATION_INTERVAL, ProviderAccountObserver};
use sidekicks_provider::account::registry::RegisteredAccount;
use sidekicks_provider::driver::contract::account::{ProviderObserveLegs, QuotaPeriod};

pub(super) struct Readings<'a> {
    pub(super) legs: &'a dyn ProviderObserveLegs,
    pub(super) observer: &'a ProviderAccountObserver,
    pub(super) windows: &'a [ProviderAccountUsageWindow],
    pub(super) now: SystemTime,
    pub(super) started: SystemTime,
    pub(super) policy: &'a AccountSwitchPolicy,
}

#[derive(Default)]
pub(super) struct Capacity {
    pub(super) threshold_at: Option<SystemTime>,
    pub(super) weekly_reset: Option<SystemTime>,
    oldest: Option<SystemTime>,
    spent: bool,
}

impl Readings<'_> {
    fn windows_for<'a>(
        &'a self,
        account: &'a RegisteredAccount,
        model: &'a str,
    ) -> impl Iterator<Item = (&'a ProviderAccountUsageWindow, QuotaPeriod)> {
        self.windows.iter().filter_map(move |window| {
            if window.account_id != account.account_id
                || window.observed_credential_generation != account.credential_generation
            {
                return None;
            }
            Some((window, self.legs.quota_period(window, model)?))
        })
    }

    fn fresh(&self, account: &RegisteredAccount, reading: &WireInstant) -> Option<SystemTime> {
        let at = instant(reading)?;
        // The observer's record of failed reads is local to this daemon.
        if at < self.started
            || self
                .observer
                .superseded(&account.account_id, account.credential_generation, reading)
            || self.now.duration_since(at).ok()? > OBSERVATION_INTERVAL
        {
            return None;
        }
        Some(at)
    }

    // A whole reading identifies the meters applicable on this particular subscription.
    // A partial push cannot establish that a known model-specific limit is absent.
    pub(super) fn covers(
        &self,
        source: &RegisteredAccount,
        destination: &RegisteredAccount,
        model: &str,
    ) -> bool {
        if destination
            .limits_read_at
            .as_ref()
            .and_then(|at| self.fresh(destination, at))
            .is_some()
        {
            return true;
        }
        self.windows_for(source, model).all(|(window, period)| {
            self.windows_for(destination, model)
                .any(|(other, kind)| kind == period && window.limit_id == other.limit_id)
        })
    }

    pub(super) fn capacity(&self, account: &RegisteredAccount, model: &str) -> Option<Capacity> {
        if !authenticated(account) {
            return None;
        }
        let mut capacity = Capacity::default();
        for (window, period) in self.windows_for(account, model) {
            let at = self.fresh(account, &window.observed_at)?;
            let reset = window.resets_at.as_ref().and_then(instant);
            if reset.is_some_and(|reset| reset <= self.now) {
                return None;
            }
            capacity.oldest = Some(capacity.oldest.map_or(at, |oldest| oldest.min(at)));
            let threshold = match period {
                QuotaPeriod::Short => self.policy.short_threshold.get(),
                QuotaPeriod::Weekly => {
                    if let Some(reset) = reset {
                        capacity.weekly_reset = Some(
                            capacity
                                .weekly_reset
                                .map_or(reset, |other| other.min(reset)),
                        );
                    }
                    self.policy.weekly_threshold.get()
                }
            };
            let used = window.used_percent.get();
            capacity.spent |= used >= 100.0;
            if used >= f64::from(u8::try_from(threshold).expect("a threshold is a percentage")) {
                capacity.threshold_at = Some(capacity.threshold_at.map_or(at, |last| last.max(at)));
            }
        }
        capacity.oldest.map(|_| capacity)
    }
}

impl Capacity {
    pub(super) fn available(&self) -> bool {
        !self.spent
    }

    pub(super) fn confirms_reset(
        &self,
        limit: &ProviderUsageLimitSignal,
        failed_at: SystemTime,
    ) -> bool {
        self.available()
            && self.oldest.is_some_and(|observed| {
                observed > failed_at
                    && limit.reset_boundary.as_ref().is_none_or(|boundary| {
                        instant(&boundary.resets_at).is_some_and(|reset| observed >= reset)
                    })
            })
    }
}

pub(super) fn authenticated(account: &RegisteredAccount) -> bool {
    account
        .health
        .as_ref()
        .is_some_and(|health| health.state == ProviderAccountHealthState::Authenticated)
        && matches!(
            account.observed_auth_mode,
            Some(ProviderAuthMode::OauthSubscription | ProviderAuthMode::OauthToken)
        )
}

pub(super) fn instant(at: &WireInstant) -> Option<SystemTime> {
    at.timestamp().map(SystemTime::from)
}
