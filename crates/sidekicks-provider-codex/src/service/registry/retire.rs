//! Retire withdrawn services exactly once. Keep failed stops registered under
//! the original service and account until a later stop can confirm the end.

use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex, Weak};

use futures::future::join_all;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_std::mutex_lock::lock;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use super::transient::{retire_transient, withdrawn_refusal};
use super::{CodexServiceRegistry, RegisteredServices, switching_home};
use crate::service::command::catalog::CatalogCredential;
use crate::service::supervisor::CodexService;
use crate::service::supervisor::refusals::shut_down_refusal;
use crate::service::supervisor::start::kept_records::stop::confirm_account_stop;
use crate::session::errors::CodexError;

/// Which work an account release can reach.
#[derive(Clone, Copy)]
pub(super) enum Withdrawal {
    /// A cached login or transient session without a retained home.
    Known,
    /// The registered provider must also verify its retained services.
    Registered,
    /// Reuse the scope of an unconfirmed withdrawal.
    Retry,
}

/// What can publish a service for this account.
enum AccountAdmission {
    /// The identity shared by concurrent lookups until the last one finishes.
    Resolving(Weak<CancellationToken>, Weak<CatalogCredential>),
    /// A withdrawal task is still running.
    Withdrawing,
    /// A failed withdrawal must finish before the home can be used again.
    Unconfirmed {
        /// Only the account's registered provider checks its retained services.
        retained: bool,
    },
}

/// A home resolution or pending login. Withdrawal invalidates it even if a fresh
/// login to the same account is permitted by the time the caller resumes.
pub(in crate::service) struct HomeLookup<'a> {
    account: &'a ProviderAccountId,
    // A purge can outlive its lookup, even on a service paid for by another account.
    pub(in crate::service) identity: Arc<CancellationToken>,
}

/// Shared by registry lookups and pending logins on every service in this registry.
#[derive(Default)]
pub(in crate::service) struct AccountAdmissions(
    Mutex<HashMap<ProviderAccountId, AccountAdmission>>,
);

impl AccountAdmissions {
    /// Take the account's current admission identity or refuse a withdrawal.
    pub(in crate::service) fn begin<'a>(
        &self,
        account: &'a ProviderAccountId,
    ) -> Result<HomeLookup<'a>, CodexError> {
        let mut admissions = lock(&self.0);
        admissions.retain(
            |_, entry| !matches!(entry, AccountAdmission::Resolving(id, _) if id.strong_count() == 0),
        );
        let entry = admissions
            .entry(account.clone())
            .or_insert_with(|| AccountAdmission::Resolving(Weak::new(), Weak::new()));
        let AccountAdmission::Resolving(id, _) = entry else {
            return Err(withdrawn_refusal());
        };
        let identity = id.upgrade().unwrap_or_default();
        *id = Arc::downgrade(&identity);
        Ok(HomeLookup { account, identity })
    }

    /// Sign-in changes only the authority for a separate command on the same account.
    /// Registration withdrawal also cancels that authority, through its parent token.
    pub(in crate::service) fn catalog_credential(
        &self,
        account: &ProviderAccountId,
        registration: &Arc<CancellationToken>,
    ) -> Option<Arc<CatalogCredential>> {
        let mut admissions = lock(&self.0);
        let AccountAdmission::Resolving(id, current) = admissions.get_mut(account)? else {
            return None;
        };
        if !id.ptr_eq(&Arc::downgrade(registration)) {
            return None;
        }
        let credential = current
            .upgrade()
            .unwrap_or_else(|| Arc::new(CatalogCredential::new(Arc::clone(registration))));
        *current = Arc::downgrade(&credential);
        Some(credential)
    }

    /// Revoke catalog reads and scratch work before Codex can replace this home's login.
    pub(in crate::service) fn signing_in(&self, account: &ProviderAccountId) {
        if let Some(AccountAdmission::Resolving(_, current)) = lock(&self.0).get_mut(account)
            && let Some(previous) = std::mem::take(current).upgrade()
        {
            previous.active.cancel();
        }
    }

    /// Refuse an earlier identity after withdrawal, even if the account was readmitted.
    pub(in crate::service) fn check(&self, lookup: &HomeLookup<'_>) -> Result<(), CodexError> {
        if matches!(
            lock(&self.0).get(lookup.account),
            Some(AccountAdmission::Resolving(id, _)) if id.ptr_eq(&Arc::downgrade(&lookup.identity))
        ) {
            Ok(())
        } else {
            Err(withdrawn_refusal())
        }
    }

    /// Whether a withdrawal has claimed this account and has yet to confirm every stop.
    pub(in crate::service) fn withdrawing(&self, account: &ProviderAccountId) -> bool {
        matches!(
            lock(&self.0).get(account),
            Some(AccountAdmission::Withdrawing | AccountAdmission::Unconfirmed { .. })
        )
    }
}

impl RegisteredServices {
    /// Starts a home lookup, refusing a shutdown or account withdrawal.
    pub(super) fn begin_lookup<'a>(
        &self,
        account: &'a ProviderAccountId,
    ) -> Result<HomeLookup<'a>, CodexError> {
        if self.is_shutting_down {
            return Err(shut_down_refusal());
        }
        self.admissions.begin(account)
    }

    /// A withdrawal can finish while an earlier lookup is awaiting disk access.
    /// Refuse publishing using that stale account even if its home remains.
    pub(super) fn check_lookup(
        &self,
        lookup: Option<&HomeLookup<'_>>,
        home: &Path,
    ) -> Result<(), CodexError> {
        if let Some(lookup) = lookup {
            self.admissions.check(lookup)?;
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
            self.admissions.withdrawing(account)
                || self.withdrawing.values().any(|id| id == account)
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
        let retained = {
            let registered = self.lock();
            if registered.is_shutting_down {
                return Err(shut_down_refusal());
            }
            let mut admissions = lock(&registered.admissions.0);
            let retained = match admissions.get(account) {
                Some(AccountAdmission::Unconfirmed { retained }) => {
                    *retained || matches!(scope, Withdrawal::Registered)
                }
                _ if matches!(scope, Withdrawal::Retry) => return Ok(None),
                _ => matches!(scope, Withdrawal::Registered),
            };
            match admissions.insert(account.clone(), AccountAdmission::Withdrawing) {
                Some(AccountAdmission::Withdrawing) => return Err(withdrawn_refusal()),
                Some(AccountAdmission::Resolving(identity, _)) => {
                    if let Some(active) = identity.upgrade() {
                        active.cancel();
                    }
                }
                Some(AccountAdmission::Unconfirmed { .. }) | None => {}
            }
            retained
        };
        self.mcp_observations.forget_account(account);
        let services = Arc::clone(&self.services);
        let dependencies = Arc::clone(&self.dependencies);
        let withdrawing = account.clone();
        Ok(Some(self.dependencies.tasks.spawn(async move {
            // A startup may already be handing this login to a retained service.
            // Wait for that receipt before claiming the exact supervisors using
            // it. Never await a process, record or account home under this hold.
            let account = &withdrawing;
            let switching = &dependencies.switching;
            let settled = switching.handing.write(withdrawing.clone()).await;
            let mut holders = Vec::new();
            let (lasting, transients) = {
                let mut registered = lock(&services);
                if registered.is_shutting_down {
                    return Err(shut_down_refusal());
                }
                let mut removed: Vec<_> = registered
                    .by_home
                    .extract_if(|_, service| {
                        service.provider_account_id().as_ref() == Some(account)
                    })
                    .map(|(_, service)| service)
                    .collect();
                removed.extend(
                    registered
                        .replacing
                        .extract_if(|_, service| {
                            service.provider_account_id().as_ref() == Some(account)
                        })
                        .map(|(_, service)| service),
                );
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
                (lasting, transients)
            };
            for service in lasting.iter().chain(&transients) {
                service.dependencies().switching.withdraw();
            }
            switching.forget_account(account);
            drop(settled);
            // Dropping the last holder registers its cleanup under the same lock.
            drop(holders);
            let services = &services;
            let (lasting, transient) = tokio::join!(
                join_all(lasting.iter().map(|service| async move {
                    // A confirmed login may still be waiting for its Start
                    // event. Let the supervisor adopt that listener first.
                    if service.uses_handed_login() && service.is_coming_back() {
                        let _ready = service
                            .join_start(service.dependencies().startup_timeout)
                            .await;
                    }
                    retire_service(services, service).await
                })),
                join_all(
                    transients
                        .iter()
                        .map(|service| retire_transient(services, service))
                ),
            );
            let confirmed = if retained {
                let data = &dependencies.data_folder;
                let home = switching_home(data);
                confirm_account_stop(data, account, &dependencies.drains, || {
                    let registered = lock(services);
                    registered
                        .by_home
                        .get(&home)
                        .into_iter()
                        .chain(
                            registered
                                .replacing
                                .values()
                                .chain(&registered.replaced)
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
            let mut admissions = lock(&switching.admissions.0);
            if result.is_ok() {
                admissions.remove(&withdrawing);
            } else {
                admissions.insert(withdrawing, AccountAdmission::Unconfirmed { retained });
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
        let unpublished = registered.replacing.remove(&service.id()).is_some();
        let before = registered.replaced.len();
        registered
            .replaced
            .retain(|item| !Arc::ptr_eq(item, service));
        unpublished || registered.replaced.len() != before
    };
    if retired {
        service.dependencies().events.retired(service);
    }
    Ok(())
}

/// Reports an incomplete retirement while leaving the service with its stop owner.
pub(super) fn report_retirement(result: Result<(), CodexError>) {
    if let Err(error) = result {
        tracing::warn!(
            error = &error as &(dyn std::error::Error + 'static),
            "the Codex service has not finished retiring"
        );
    }
}
