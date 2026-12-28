//! Freshness of identical live readings and the provider's separate permission
//! to use ordinary allowance. Neither survives a restart or replaces usage events.

use std::time::SystemTime;

use sidekicks_contracts::provider::account::record::{
    CredentialGeneration, ProviderAccountId, ProviderAccountUsageWindow,
};
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_std::mutex_lock::lock;

use super::{AccountReading, OBSERVATION_INTERVAL, ProviderAccountObserver, UsageReadGate, ladder};
use crate::account::registry::RegisteredAccount;
use crate::port::usage_sink::{ProviderQuotaWindow, QuotaFiling};

#[derive(Default)]
pub(super) struct AccountMemory {
    pub(super) generation: Option<CredentialGeneration>,
    pub(super) last: Option<AccountReading>,
    pub(super) failed_at: Option<(CredentialGeneration, WireInstant)>,
    pub(super) unanswered_in_a_row: u32,
    confirmations: Vec<Confirmation>,
    permission: Option<Permission>,
}

struct Permission {
    generation: CredentialGeneration,
    at: SystemTime,
    current: Box<dyn Fn() -> bool + Send + Sync>,
}

struct Confirmation {
    generation: CredentialGeneration,
    at: SystemTime,
    window: ProviderQuotaWindow,
}

impl UsageReadGate {
    /// Remember only unchanged meters actually confirmed under the provider's filing lock.
    /// A different generation or value cannot use the confirmation.
    pub fn confirm(
        &self,
        id: &ProviderAccountId,
        generation: CredentialGeneration,
        windows: Vec<ProviderQuotaWindow>,
    ) {
        let Some(shared) = self.shared.upgrade() else {
            return;
        };
        let at = shared.wall_clock.now();
        {
            let mut accounts = lock(&shared.accounts);
            let stored = &mut accounts.entry(id.clone()).or_default().confirmations;
            stored.retain(|prior| {
                prior.generation == generation
                    && at
                        .duration_since(prior.at)
                        .is_ok_and(|elapsed| elapsed <= OBSERVATION_INTERVAL)
                    && !windows.iter().any(|new| {
                        new.limit_id == prior.window.limit_id
                            && new.window_mins == prior.window.window_mins
                            && (new.window_mins.is_some() || new.label == prior.window.label)
                    })
            });
            stored.extend(windows.into_iter().map(|window| Confirmation {
                generation,
                at,
                window,
            }));
        }
    }

    /// Recheck a pending switch or continuation after the filing lock has been
    /// released. A single committed row wakes the account without a usage event.
    pub async fn publish_confirmation(
        &self,
        id: &ProviderAccountId,
        generation: CredentialGeneration,
    ) {
        let Some(shared) = self.shared.upgrade() else {
            return;
        };
        if !shared
            .settings
            .borrow()
            .account_switch_policy(&self.provider)
            .is_some_and(|policy| {
                policy.auto_continue || (policy.enabled && policy.accounts.contains(id))
            })
        {
            return;
        }
        let _publication = shared.registry.publication().await;
        let mut published = false;
        if let Err(error) = shared
            .publish_windows(id, |window| {
                if published || window.observed_credential_generation != generation {
                    return false;
                }
                published = true;
                true
            })
            .await
        {
            tracing::warn!(error = %error, "could not publish a confirmed usage reading");
        }
    }

    /// Record the positive authorization after a successful filing. The provider
    /// can revoke it synchronously on the connection reader, even on a push without meters.
    pub fn allow_ordinary_usage(
        &self,
        id: &ProviderAccountId,
        generation: CredentialGeneration,
        sent: SystemTime,
        current: Box<dyn Fn() -> bool + Send + Sync>,
    ) {
        let Some(shared) = self.shared.upgrade() else {
            return;
        };
        lock(&shared.accounts)
            .entry(id.clone())
            .or_default()
            .permission = Some(Permission {
            generation,
            at: sent,
            current,
        });
    }
}

impl ProviderAccountObserver {
    /// The latest confirmation of this exact reading, including unchanged sparse updates.
    pub fn confirmed_at(&self, window: &ProviderAccountUsageWindow) -> WireInstant {
        let at = lock(&self.shared.accounts)
            .get(&window.account_id)
            .and_then(|memory| {
                memory.confirmations.iter().find(|prior| {
                    let actual = &prior.window;
                    prior.generation == window.observed_credential_generation
                        && actual.limit_id == window.limit_id.as_str()
                        && actual.window_mins
                            == window.window_mins.map(|value| value.get().cast_signed())
                        && actual.label.as_deref()
                            == window.label.as_ref().map(FreeFormText::as_str)
                        && actual.resets_at
                            == window.resets_at.as_ref().and_then(WireInstant::timestamp)
                        && actual.used_percent.to_bits() == window.used_percent.get().to_bits()
                })
            })
            .map(|confirmed| confirmed.at);
        at.filter(|at| {
            window
                .observed_at
                .timestamp()
                .is_some_and(|prior| ladder::timestamp(*at) > prior)
        })
        .map_or_else(|| window.observed_at.clone(), ladder::wire_instant)
    }

    /// An automatic destination with a native permission signal needs a current,
    /// explicit grant. Other providers continue to use their own quota windows.
    pub fn allows_ordinary_usage(
        &self,
        account: &RegisteredAccount,
        after: Option<SystemTime>,
    ) -> bool {
        if !self
            .shared
            .legs
            .get(&account.provider)
            .and_then(|legs| legs.quota_filing())
            .is_some_and(QuotaFiling::requires_usage_permission)
        {
            return true;
        }
        let now = self.shared.wall_clock.now();
        let accounts = lock(&self.shared.accounts);
        let Some(memory) = accounts.get(&account.account_id) else {
            return false;
        };
        let Some(permission) = memory.permission.as_ref() else {
            return false;
        };
        permission.generation == account.credential_generation
            && after.is_none_or(|after| permission.at > after)
            && now
                .duration_since(permission.at)
                .is_ok_and(|age| age <= OBSERVATION_INTERVAL)
            && memory
                .failed_at
                .as_ref()
                .is_none_or(|(generation, failed)| {
                    *generation != permission.generation
                        || failed.timestamp() < Some(ladder::timestamp(permission.at))
                })
            && (permission.current)()
    }
}
