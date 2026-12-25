//! Retire withdrawn services exactly once. Keep failed stops registered under
//! the original service and account until a later stop can confirm the end.

use std::path::Path;
use std::sync::{Arc, Mutex, Weak};

use futures::future::join_all;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_std::mutex_lock::lock;
use tokio::task::JoinHandle;

use super::transient::{retire_transient, withdrawn_refusal};
use super::{CodexServiceRegistry, RegisteredServices, switching_home};
use crate::service::supervisor::CodexService;
use crate::service::supervisor::refusals::shut_down_refusal;
use crate::service::supervisor::start::kept_records::stop::confirm_account_stop;
use crate::session::errors::CodexError;

/// Which work an account release can reach.
pub(super) enum Withdrawal {
    /// A cached login or transient session without a retained home.
    Known,
    /// The registered provider must also verify its retained services.
    Registered,
    /// Reuse the scope of an unconfirmed withdrawal.
    Retry,
}

/// What can publish a service for this account.
pub(super) enum AccountAdmission {
    /// The identity shared by concurrent lookups until the last one finishes.
    Resolving(Weak<()>),
    /// A withdrawal task is still running.
    Withdrawing,
    /// A failed withdrawal must finish before the home can be used again.
    Unconfirmed {
        /// Only the account's registered provider checks its retained services.
        retained: bool,
    },
}

/// A home resolution in flight. Withdrawal invalidates it under the registry lock.
pub(super) struct HomeLookup<'a> {
    account: &'a ProviderAccountId,
    identity: Arc<()>,
}

impl RegisteredServices {
    /// Starts a home lookup, refusing a shutdown or account withdrawal.
    pub(super) fn begin_lookup<'a>(
        &mut self,
        account: &'a ProviderAccountId,
    ) -> Result<HomeLookup<'a>, CodexError> {
        if self.is_shutting_down {
            return Err(shut_down_refusal());
        }
        self.admissions.retain(
            |_, entry| !matches!(entry, AccountAdmission::Resolving(id) if id.strong_count() == 0),
        );
        let identity = match self.admissions.get(account) {
            Some(AccountAdmission::Resolving(id)) => id.upgrade(),
            Some(_) => return Err(withdrawn_refusal()),
            None => None,
        }
        .unwrap_or_default();
        self.admissions.insert(
            account.clone(),
            AccountAdmission::Resolving(Arc::downgrade(&identity)),
        );
        Ok(HomeLookup { account, identity })
    }

    /// A withdrawal can finish while an earlier lookup is awaiting disk access.
    /// Refuse publishing using that stale account even if its home remains.
    pub(super) fn check_lookup(
        &self,
        lookup: Option<&HomeLookup<'_>>,
        home: &Path,
    ) -> Result<(), CodexError> {
        if let Some(lookup) = lookup
            && !matches!(
                self.admissions.get(lookup.account),
                Some(AccountAdmission::Resolving(id))
                    if id.ptr_eq(&Arc::downgrade(&lookup.identity))
            )
        {
            return Err(withdrawn_refusal());
        }
        self.check_admission(lookup.map(|lookup| lookup.account), home)
    }

    /// Admission and insertion share one lock with withdrawal. Failed stops
    /// keep blocking the affected account until that supervisor can retire.
    pub(super) fn check_admission(
        &self,
        account: Option<&ProviderAccountId>,
        home: &Path,
    ) -> Result<(), CodexError> {
        if self.is_shutting_down {
            return Err(shut_down_refusal());
        }
        // An account switch cannot claim a home still owned by an earlier withdrawal.
        if self.replaced.iter().any(|service| {
            service.home().codex_home == home && self.withdrawing.contains_key(&service.id())
        }) || account.is_some_and(|account| {
            matches!(
                self.admissions.get(account),
                Some(AccountAdmission::Withdrawing | AccountAdmission::Unconfirmed { .. })
            ) || self.withdrawing.values().any(|id| id == account)
        }) {
            return Err(withdrawn_refusal());
        }
        Ok(())
    }
}

impl CodexServiceRegistry {
    /// Withdraw every service using this account, including already replaced
    /// supervisors and earlier failed withdrawals. The task reports a failure
    /// unless every service stopped, even if the caller drops its wait.
    pub(crate) fn stop_account_services(
        &self,
        account: &ProviderAccountId,
        retained: bool,
    ) -> Result<JoinHandle<Result<(), CodexError>>, CodexError> {
        let scope = if retained {
            Withdrawal::Registered
        } else {
            Withdrawal::Known
        };
        self.withdraw_account(account, scope)?
            .ok_or_else(withdrawn_refusal)
    }

    /// A read may retry an unconfirmed withdrawal. The claim is atomic with
    /// that check so it cannot retire a newly admitted service. Fails as
    /// [`Self::stop_account_services`] does.
    pub(super) fn withdraw_account(
        &self,
        account: &ProviderAccountId,
        scope: Withdrawal,
    ) -> Result<Option<JoinHandle<Result<(), CodexError>>>, CodexError> {
        let mut holders = Vec::new();
        let (lasting, transients, retained) = {
            let mut registered = self.lock();
            if registered.is_shutting_down {
                return Err(shut_down_refusal());
            }
            let retained = match registered.admissions.get(account) {
                Some(AccountAdmission::Unconfirmed { retained }) => {
                    *retained || matches!(scope, Withdrawal::Registered)
                }
                _ if matches!(scope, Withdrawal::Retry) => return Ok(None),
                _ => matches!(scope, Withdrawal::Registered),
            };
            if matches!(
                registered
                    .admissions
                    .insert(account.clone(), AccountAdmission::Withdrawing),
                Some(AccountAdmission::Withdrawing)
            ) {
                return Err(withdrawn_refusal());
            }
            let removed: Vec<_> = registered
                .by_home
                .extract_if(|_, service| service.provider_account_id().as_ref() == Some(account))
                .map(|(_, service)| service)
                .collect();
            for service in &removed {
                registered.withdrawing.insert(service.id(), account.clone());
            }
            registered.replaced.extend(removed);
            let lasting = registered
                .replaced
                .iter()
                .filter(|service| {
                    registered.withdrawing.get(&service.id()).map_or_else(
                        || service.provider_account_id().as_ref() == Some(account),
                        |withdrawing| withdrawing == account,
                    )
                })
                .cloned()
                .collect::<Vec<_>>();
            let transients = registered.withdraw_account_transients(account, &mut holders);
            for service in lasting.iter().chain(&transients) {
                registered.withdrawing.insert(service.id(), account.clone());
            }
            (lasting, transients, retained)
        };
        // Dropping the last holder registers its cleanup under the same lock.
        drop(holders);
        self.mcp_observations.forget_account(account);
        // Native launches reuse this sign-in holder even after the service has stopped.
        self.dependencies.switching.forget_account(account);
        for service in lasting.iter().chain(&transients) {
            if service.dependencies().guest.is_some() {
                service.dependencies().switching.forget_account(account);
            }
        }
        let services = Arc::clone(&self.services);
        let data = self.dependencies.data_folder.clone();
        let drains = self.dependencies.drains.clone();
        let withdrawing = account.clone();
        Ok(Some(self.dependencies.tasks.spawn(async move {
            let (lasting, transient) = tokio::join!(
                join_all(
                    lasting
                        .iter()
                        .map(|service| retire_service(&services, service))
                ),
                join_all(
                    transients
                        .iter()
                        .map(|service| retire_transient(&services, service))
                ),
            );
            let confirmed = if retained {
                let home = switching_home(&data);
                confirm_account_stop(&data, &withdrawing, &drains, || {
                    let registered = lock(&services);
                    registered
                        .by_home
                        .get(&home)
                        .into_iter()
                        .chain(
                            registered
                                .replaced
                                .iter()
                                .filter(|s| s.home().codex_home == home),
                        )
                        .cloned()
                        .collect()
                })
                .await
            } else {
                Ok(())
            };
            let result: Result<(), CodexError> = lasting
                .into_iter()
                .chain(transient)
                .chain([confirmed])
                .collect();
            let mut registered = lock(&services);
            if result.is_ok() {
                registered.admissions.remove(&withdrawing);
            } else {
                registered
                    .admissions
                    .insert(withdrawing, AccountAdmission::Unconfirmed { retained });
            }
            result
        })))
    }

    /// Takes the current service off its home, kept among the replaced while it ends.
    pub(super) fn leave_home(&self, current: &Arc<CodexService>) -> Option<Arc<CodexService>> {
        let mut services = self.lock();
        if services.is_shutting_down {
            return None;
        }
        let path = &current.home().codex_home;
        if !Arc::ptr_eq(services.by_home.get(path)?, current) {
            return None;
        }
        let service = services.by_home.remove(path)?;
        services.replaced.push(Arc::clone(&service));
        Some(service)
    }

    /// Keep a failed retirement among the replaced services. A retry can reclaim that exact
    /// process, but new terminal messages cannot use it while the switch is off.
    pub(super) fn retire_once_free(&self, service: Arc<CodexService>) -> JoinHandle<()> {
        let services = Arc::clone(&self.services);
        let changes = Arc::clone(&self.terminal_changes);
        let retirement = service.retire_terminal();
        self.dependencies.tasks.spawn(async move {
            let place = service
                .dependencies()
                .guest
                .as_ref()
                .map(|guest| guest.place.clone());
            loop {
                let freed = tokio::select! {
                    freed = service.when_free_to_stop() => freed,
                    () = service.when_shut_down() => return,
                    () = retirement.cancelled() => return,
                };
                // Wait outside the switch lock. Recheck after taking it, since new work
                // could have arrived or a retry could have reclaimed this very service.
                let _hold = changes.acquire(place.clone()).await;
                if retirement.is_cancelled() {
                    return;
                }
                let check = match freed {
                    Ok(()) if service.is_serving() => service.terminal_sessions().await,
                    Ok(()) => Ok(Vec::new()),
                    Err(error) => Err(error),
                };
                match check {
                    Ok(inside) if !inside.is_empty() => continue,
                    Ok(_) => {
                        // A terminal can still start a reply after the final listing.
                        // Ask the owned service to drain without a forced end.
                        service.mark_replaced();
                        report_retirement(retire_service(&services, &service).await);
                    }
                    Err(error) => tracing::warn!(
                        error = &error as &(dyn std::error::Error + 'static),
                        "Codex could not verify that all terminal sessions left"
                    ),
                }
                return;
            }
        })
    }

    /// Stops a service that left its home and forgets it: one a planned restart took over from,
    /// once no conversation is left on it, ends by Codex's own drain, after its running replies.
    pub(crate) async fn retire(&self, service: &Arc<CodexService>) {
        report_retirement(retire_service(&self.services, service).await);
    }
}

/// Removes a service only after confirming its permanent stop. Fails on an
/// unconfirmed stop or if the daemon has already taken over its shutdown.
pub(super) async fn retire_service(
    services: &Mutex<RegisteredServices>,
    service: &Arc<CodexService>,
) -> Result<(), CodexError> {
    if lock(services).is_shutting_down {
        return Err(shut_down_refusal());
    }
    service.retire().await?;
    let retired = {
        let mut registered = lock(services);
        if registered.is_shutting_down {
            return Err(shut_down_refusal());
        }
        registered.withdrawing.remove(&service.id());
        let before = registered.replaced.len();
        registered
            .replaced
            .retain(|item| !Arc::ptr_eq(item, service));
        registered.replaced.len() != before
    };
    if retired {
        service.dependencies().events.retired(service);
    }
    Ok(())
}

fn report_retirement(result: Result<(), CodexError>) {
    if let Err(error) = result {
        tracing::warn!(
            error = &error as &(dyn std::error::Error + 'static),
            "the Codex service has not finished retiring"
        );
    }
}
