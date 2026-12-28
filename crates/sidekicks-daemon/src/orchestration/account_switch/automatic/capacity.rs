//! Compare only current, unexpired readings the provider maps to the requested model.

use std::collections::HashMap;
use std::time::SystemTime;

use sidekicks_contracts::machine::settings::AccountSwitchPolicy;
use sidekicks_contracts::provider::account::record::{
    ProviderAccountHealthState, ProviderAccountUsageWindow, ProviderAuthMode,
};
use sidekicks_contracts::provider::driver::usage_limit::ProviderUsageLimitSignal;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_provider::account::observer::{OBSERVATION_INTERVAL, ProviderAccountObserver};
use sidekicks_provider::account::registry::RegisteredAccount;
use sidekicks_provider::driver::contract::account::{ProviderObserveLegs, QuotaPeriod};

use super::Refusal;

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
    whole: Option<SystemTime>,
    meters: Vec<(QuotaPeriod, String)>,
    shared_periods: bool,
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

    // Keep a scoped refusal even when its window is missing. Only the provider
    // can say that the meter belongs to a different model.
    fn applies(
        &self,
        account: &RegisteredAccount,
        model: &str,
        signal: &ProviderUsageLimitSignal,
    ) -> bool {
        if signal.provider_account_id != account.account_id
            || signal.credential_generation != account.credential_generation
        {
            return false;
        }
        let Some(id) = &signal.limit_id else {
            return true;
        };
        let label = self.windows.iter().find_map(|window| {
            if window.account_id != account.account_id
                || window.observed_credential_generation != account.credential_generation
                || window.limit_id != *id
            {
                return None;
            }
            window.label.as_ref().map(FreeFormText::as_str)
        });
        self.legs.quota_applies(id.as_str(), label, model)
    }

    // Each relevant prior failure on the destination needs its own confirmation.
    // The provider's permission to resume must also be newer than the last such failure.
    pub(super) fn clears_prior(
        &self,
        account: &RegisteredAccount,
        model: &str,
        capacity: &Capacity,
        recorded: &HashMap<RunId, Refusal>,
        after: &mut Option<SystemTime>,
    ) -> bool {
        for refusal in recorded.values() {
            if self.applies(account, model, &refusal.limit) {
                if !capacity.restores(&refusal.limit, refusal.at, false) {
                    return false;
                }
                *after = (*after).max(Some(refusal.at));
            }
        }
        true
    }

    // A whole reading identifies the meters applicable on this particular subscription.
    // A partial push cannot establish that a known model-specific limit is absent.
    pub(super) fn covers(
        &self,
        source: &RegisteredAccount,
        destination: &Capacity,
        distinct: bool,
        model: &str,
    ) -> bool {
        if destination.whole.is_some() && distinct {
            return true;
        }
        self.windows_for(source, model).all(|(window, period)| {
            destination
                .meters
                .iter()
                .any(|(kind, id)| *kind == period && id == window.limit_id.as_str())
        })
    }

    pub(super) fn capacity(&self, account: &RegisteredAccount, model: &str) -> Option<Capacity> {
        if !authenticated(account) {
            return None;
        }
        let mut capacity = Capacity {
            shared_periods: self.legs.shared_quota_periods(),
            whole: account
                .limits_read_at
                .as_ref()
                .and_then(|at| self.fresh(account, at)),
            ..Capacity::default()
        };
        for (window, period) in self.windows_for(account, model) {
            let at = self.fresh(account, &self.observer.confirmed_at(window))?;
            let reset = window.resets_at.as_ref().and_then(instant);
            if reset.is_some_and(|reset| reset <= self.now) {
                return None;
            }
            capacity.oldest = Some(capacity.oldest.map_or(at, |oldest| oldest.min(at)));
            capacity
                .meters
                .push((period, window.limit_id.as_str().to_owned()));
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

    pub(super) fn newer_than(&self, at: SystemTime) -> bool {
        self.oldest.is_some_and(|oldest| oldest > at)
    }

    // A distinct subscription can have its own complete set of meters. Otherwise
    // verify the refused meter and every period it may cover.
    pub(super) fn restores(
        &self,
        limit: &ProviderUsageLimitSignal,
        failed_at: SystemTime,
        distinct: bool,
    ) -> bool {
        let after_reset = |observed| {
            observed > failed_at
                && limit.reset_boundary.as_ref().is_none_or(|boundary| {
                    instant(&boundary.resets_at).is_some_and(|reset| observed >= reset)
                })
        };
        if !self.available() || !distinct && !self.oldest.is_some_and(after_reset) {
            return false;
        }
        if distinct && self.whole.is_some() {
            return true;
        }
        // With separate meter IDs, an unnamed refusal may be model-specific.
        // Both general periods together still say nothing about that meter.
        if !self.shared_periods && limit.limit_id.is_none() {
            return self.whole.is_some_and(after_reset);
        }
        let matches = |id: &str| {
            limit
                .limit_id
                .as_ref()
                .is_none_or(|limit| id == limit.as_str())
        };
        if !self.meters.iter().any(|(_, id)| matches(id)) {
            return false;
        }
        !self.shared_periods
            || self.whole.is_some_and(after_reset)
            || [QuotaPeriod::Short, QuotaPeriod::Weekly]
                .iter()
                .all(|period| {
                    self.meters
                        .iter()
                        .any(|(kind, id)| kind == period && matches(id))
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
