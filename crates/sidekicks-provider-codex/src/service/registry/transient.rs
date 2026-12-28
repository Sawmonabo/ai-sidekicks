//! A transient service: one the daemon starts as its own child for the reads and account acts no
//! session names, held by each and stopped by its last holder, on an account's home or the person's
//! own Codex folder, on its own private socket, with the home's own switches and no
//! record, relay or export, never the home's service. It is made while its first holder holds the
//! home under its kind and lets that go only once it has stopped, so at most one transient service
//! of a kind runs on a home at a time, and it unloads a conversation as its connection drops. Every
//! holder of the same home kind shares the one made on a home while any of them holds it, on an
//! account's home and, for config reads and probes, on the person's own folder or the empty folder
//! of the daemon's own that stands in for an absent one, so a sign-in that holds it for minutes
//! queues no read behind it, a read of the home's other kind, an API-key account's beside a
//! browser sign-in, takes its own hold, and sessions created at once start one process. Nothing
//! restarts it, a holder of one withdrawn from a removed account's home is refused its start, its
//! retirement runs once, when its last holder lets it go or drops it, removing a folder of the
//! daemon's own it ran in before the home's hold goes, and the daemon's stop stops one still
//! running.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex, Weak};
use std::time::Duration;

use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_provider::account::read_folder::ReadFolder;
use sidekicks_provider::driver::ProviderAccountFolders;
use sidekicks_provider::wsl::GuestHome;
use sidekicks_std::keyed_lock::{KeyHold, KeyedLock};
use sidekicks_std::mutex_lock::lock;
use tokio::sync::{Notify, watch};
use tokio_util::task::TaskTracker;

use crate::service::command_line::compose_thread_unload_override;
use crate::service::home::{CodexHomeKind, CodexServiceHome, CodexServiceKind};
use crate::service::process::LaunchFolders;
use crate::service::registry::account_home_read::{HomeHold, RemovedHome};
use crate::service::registry::personal_folder::read::ReadFolderAction;
use crate::service::registry::retire::HomeLookup;
use crate::service::registry::{
    CodexServiceRegistry, RegisteredServices, home_config_overrides, home_socket_path,
};
use crate::service::supervisor::refusals::shut_down_refusal;
use crate::service::supervisor::{CodexService, CodexServiceId, CodexServiceSocket};
use crate::session::errors::CodexError;

/// Held per home and home kind from a transient service's making until it has stopped: the kinds
/// of one home share no transient service, so one never waits out another kind's hold.
pub(super) static TRANSIENT_HOLDS: LazyLock<KeyedLock<CodexServiceHome>> =
    LazyLock::new(KeyedLock::new);

/// Whether another reader can borrow this service and who removes its home.
pub(super) enum TransientUse<'a> {
    /// A stored turn or terminal identity read in an existing folder.
    Private,
    /// A probe or key check in a temporary home owned until the service stops.
    Temporary(ReadFolder),
    /// An MCP login with a mounted private configuration and guest-local database.
    MountedSignIn {
        home: ReadFolder,
        sqlite: ReadFolder,
    },
    /// An exclusive conversation purge. No folder belongs to the service.
    Removed(&'a RemovedHome, &'a HomeLookup<'a>),
    /// Shared by readers on the same home, possibly with a temporary database.
    Shared {
        sqlite: Option<ReadFolder>,
        lookup: Option<&'a HomeLookup<'a>>,
        folders: Option<&'a Arc<ProviderAccountFolders>>,
    },
    /// Shared by readers whose own folder is absent.
    StandIn(&'a Path),
}

/// A transient service with its home's hold, held among the transient services; dropping it
/// retires the service, so a holder that settles and one whose caller dropped it both stop it once.
pub(super) struct HeldTransientService {
    service: Arc<CodexService>,
    /// A mounted sign-in's database or a private read's temporary home.
    pub(super) read_folder: Option<ReadFolder>,
    /// The second folder only a mounted temporary login needs.
    mounted_home: Option<ReadFolder>,
    // Taken only by the drop, which hands it to the retirement.
    hold: Option<KeyHold<'static, CodexServiceHome>>,
    // Set once it is withdrawn from a removed account's home, after which no holder starts it.
    is_withdrawn: AtomicBool,
    // Whether its home is a folder of the daemon's own, which its retirement removes.
    is_own_folder: bool,
    services: Arc<Mutex<RegisteredServices>>,
    tasks: TaskTracker,
    // Set once the retirement has stopped and forgotten the service; dropped unset by a
    // retirement the daemon's stop ended, which stops the service itself.
    retired: watch::Sender<bool>,
}

/// The transient service shared on each account home while any holder holds it, and the wake of
/// every caller waiting for a home's hold once one is made, which may be the one it can share.
#[derive(Default)]
pub(super) struct SharedTransients {
    by_home: HashMap<CodexServiceHome, Weak<HeldTransientService>>,
    made: Arc<Notify>,
    // A failed stop keeps the folders with the same service until a retry succeeds.
    released: HashMap<CodexServiceId, ReleasedTransient>,
}

struct ReleasedTransient {
    mounted_home: Option<ReadFolder>,
    is_own_folder: bool,
    read_folder: Option<ReadFolder>,
    // Only the task that claims cleanup can confirm retirement to a waiting reader.
    retired: Option<watch::Sender<bool>>,
}

impl CodexHomeKind {
    /// Whether each operation owns a fresh home until its private service stops.
    pub(in crate::service) fn is_temporary_read(&self) -> bool {
        matches!(
            self,
            Self::TokenStatusRead | Self::CapabilityRead | Self::McpSignIn
        )
    }
}

impl CodexServiceRegistry {
    /// The daemon confirmed the stop. The driver's task drain bounds a released folder's
    /// cleanup. A reader still using its folder will claim cleanup on its last release.
    pub(super) fn finish_transient_shutdown(&self, service: &Arc<CodexService>) {
        let Some(released) = self.lock().confirm_transient_stop(service) else {
            return;
        };
        let service = Arc::clone(service);
        self.dependencies.tasks.spawn(async move {
            if let Err(error) = released.cleanup(&service).await {
                tracing::warn!(
                    error = &error as &(dyn std::error::Error + 'static),
                    "the stopped Codex service's temporary folder could not be removed"
                );
            }
        });
    }

    /// Retry a failed withdrawal before binding the new operation to this account.
    pub(super) async fn retry_account_withdrawal(
        &self,
        account: &ProviderAccountId,
    ) -> Result<(), CodexError> {
        if let Some(stopping) = self.withdraw_account(account, super::retire::Withdrawal::Retry)? {
            stopping.await.map_err(retirement_failed)??;
        }
        Ok(())
    }

    /// Retry this folder's earlier transient stop. Private reads get a new UUID each time,
    /// so settle released siblings of the same kind on this disk before admitting another.
    /// Keep the hold through cleanup even if the caller stops waiting.
    pub(super) async fn settle_prior_transient(
        &self,
        hold: KeyHold<'static, CodexServiceHome>,
    ) -> Result<KeyHold<'static, CodexServiceHome>, CodexError> {
        let prior = {
            let registered = self.lock();
            let home = hold.key();
            registered.check_admission(home.provider_account_id(), &home.codex_home)?;
            registered
                .transient
                .iter()
                .filter(|service| {
                    let prior = service.home();
                    prior == home
                        || home.kind.is_temporary_read()
                            && prior.kind == home.kind
                            && prior.codex_home.parent() == home.codex_home.parent()
                            && registered
                                .shared_transients
                                .released
                                .contains_key(&service.id())
                })
                .cloned()
                .collect::<Vec<_>>()
        };
        if prior.is_empty() {
            return Ok(hold);
        }
        let services = Arc::clone(&self.services);
        self.dependencies
            .tasks
            .spawn(async move {
                for service in prior {
                    // The last holder retains this exact key through its stop. A second
                    // reader can queue a retry too, so recheck after the first finishes.
                    let _prior = if service.home() == hold.key() {
                        None
                    } else {
                        let prior = TRANSIENT_HOLDS.acquire(service.home().clone()).await;
                        if !lock(&services)
                            .shared_transients
                            .released
                            .contains_key(&service.id())
                        {
                            continue;
                        }
                        Some(prior)
                    };
                    retire_transient(&services, &service).await?;
                }
                Ok(hold)
            })
            .await
            .map_err(retirement_failed)?
    }

    // A transient service on the home `hold` holds, of the kind it holds it under, made but not
    // started, held among the transient services until the returned service is dropped.
    // Refuse a changed home or a shutdown already under way.
    pub(super) fn transient_service(
        &self,
        hold: KeyHold<'static, CodexServiceHome>,
        guest: Option<(&Arc<GuestHome>, &Path)>,
        usage: TransientUse<'_>,
    ) -> Result<Arc<HeldTransientService>, CodexError> {
        let shared = matches!(
            usage,
            TransientUse::Shared { .. } | TransientUse::StandIn(_)
        );
        let is_own_folder = matches!(usage, TransientUse::StandIn(_));
        let sqlite_home = match &usage {
            TransientUse::MountedSignIn { sqlite, .. } => Some(sqlite.path().to_owned()),
            TransientUse::Shared { sqlite, .. } => {
                sqlite.as_ref().map(|folder| folder.path().to_owned())
            }
            TransientUse::Private
            | TransientUse::Temporary(_)
            | TransientUse::Removed(..)
            | TransientUse::StandIn(_) => None,
        };
        let CodexServiceHome { codex_home, kind } = hold.key().clone();
        // Only a credential operation uses the mounted home and its file store.
        let mut config_overrides = match guest {
            Some((guest, linux_home))
                if !linux_home.starts_with(&guest.mounted_data)
                    && matches!(kind, CodexHomeKind::Account(_)) =>
            {
                home_config_overrides(&CodexHomeKind::Switching)
            }
            _ => home_config_overrides(&kind),
        };
        config_overrides.push(compose_thread_unload_override(Duration::ZERO));
        // Managed children reserve a private socket on their own disk at launch.
        let dependencies = match guest {
            Some((guest, linux_home)) => self.distribution_dependencies(
                Arc::clone(guest),
                linux_home.to_owned(),
                sqlite_home,
            ),
            None => Arc::clone(&self.dependencies),
        };
        let home_socket = home_socket_path(&codex_home);
        let service = CodexService::new(
            CodexServiceHome { codex_home, kind },
            CodexServiceSocket {
                path: home_socket.clone(),
                home_socket,
            },
            CodexServiceKind::Transient,
            dependencies,
            config_overrides,
        );
        // Another reader can start this service as soon as it is published.
        // Bind launch authority before exposing it to any holder.
        if service.home().kind == CodexHomeKind::PersonalFolder {
            let source = if let TransientUse::StandIn(absent) = &usage {
                *absent
            } else {
                &service.home().codex_home
            };
            service.bind_personal_read(source);
        }
        let mut mounted_home = None;
        let (read_folder, lookup) = match usage {
            TransientUse::MountedSignIn { home, sqlite } => {
                service.bind_folders(LaunchFolders::MountedSignIn(
                    home.selection(),
                    sqlite.selection(),
                ))?;
                mounted_home = Some(home);
                (Some(sqlite), None)
            }
            TransientUse::Shared {
                sqlite,
                lookup,
                folders,
            } => {
                if let Some(folders) = folders {
                    service.bind_account_folders(Arc::clone(folders), sqlite.as_ref())?;
                } else if service.home().provider_account_id().is_some() {
                    return Err(withdrawn_refusal());
                }
                (sqlite, lookup)
            }
            TransientUse::Temporary(folder) => {
                service.bind_read_folder(&folder)?;
                (Some(folder), None)
            }
            TransientUse::Removed(selected, lookup) => {
                service.bind_folders(LaunchFolders::Removed(selected.clone()))?;
                (None, Some(lookup))
            }
            TransientUse::Private | TransientUse::StandIn(_) => (None, None),
        };
        let mut services = self.lock();
        // A withdrawal may have finished during guest discovery. Never let a
        // new caller borrow the old lookup's transient, even before startup.
        services.check_lookup(lookup, &service.home().codex_home)?;
        services.transient.push(Arc::clone(&service));
        let transient = Arc::new(HeldTransientService {
            service,
            mounted_home,
            read_folder,
            hold: Some(hold),
            is_withdrawn: AtomicBool::new(false),
            is_own_folder,
            services: Arc::clone(&self.services),
            tasks: self.dependencies.tasks.clone(),
            retired: watch::Sender::new(false),
        });
        if shared {
            // Account removal must see the service and its withdrawal handle together.
            services
                .shared_transients
                .by_home
                .insert(transient.service.home().clone(), Arc::downgrade(&transient));
            services.shared_transients.made.notify_waiters();
        }
        Ok(transient)
    }

    // A transient service on the home `hold` holds, made as [`Self::transient_service`] makes
    // one and shared there with every caller of the same kind until its last holder lets it go,
    // each waiting caller woken to look; for an absent source, the home is a folder of the
    // daemon's own its retirement removes. Fails as that does.
    pub(super) fn share_transient_service(
        &self,
        hold: KeyHold<'static, CodexServiceHome>,
        absent: Option<&Path>,
        guest: Option<&Arc<GuestHome>>,
        sqlite: Option<ReadFolder>,
        lookup: Option<&HomeLookup<'_>>,
        folders: Option<&Arc<ProviderAccountFolders>>,
    ) -> Result<Arc<HeldTransientService>, CodexError> {
        let linux_home = if let Some(guest) = guest {
            let folder = &hold.key().codex_home;
            let home = if sqlite.is_some() {
                guest
                    .mounted_path(&self.dependencies.data_folder, folder)
                    .map_err(|error| CodexError::Transport {
                        detail: "The Codex sign-in folder could not be reached.".to_owned(),
                        cause: Some(Box::new(error)),
                    })?
            } else {
                PathBuf::from(sidekicks_platforms::wsl::process_path(folder))
            };
            Some(home)
        } else {
            None
        };
        let usage = if let Some(source) = absent {
            TransientUse::StandIn(source)
        } else {
            TransientUse::Shared {
                sqlite,
                lookup,
                folders,
            }
        };
        self.transient_service(hold, guest.zip(linux_home.as_deref()), usage)
    }

    // The transient service shared on `home`, of its kind, joined where one is held there.
    pub(super) fn join_shared_transient(
        &self,
        home: &CodexServiceHome,
        hold: HomeHold<'_>,
    ) -> Option<Arc<HeldTransientService>> {
        let held = self
            .lock()
            .shared_transients
            .by_home
            .get(home)
            .and_then(Weak::upgrade)?;
        // Different absent homes use the same scratch directory, never the same settings.
        if let HomeHold::OwnFolder(source) = hold
            && held.service.launch_personal_home().as_os_str() != source.as_os_str()
        {
            return None;
        }
        Some(held)
    }

    // What wakes every caller waiting for a home's hold once a transient service is shared on any
    // home.
    pub(super) fn transient_shared(&self) -> Arc<Notify> {
        Arc::clone(&self.lock().shared_transients.made)
    }

    // A first native write can require the personal folder. Account and temporary
    // folders already exist and must never be recreated after removal.
    pub(super) async fn start_shared_transient(
        &self,
        transient: &HeldTransientService,
        guest: Option<&Arc<GuestHome>>,
    ) -> Result<(), CodexError> {
        if transient.service.may_start_for(guest)? {
            let service = &transient.service;
            if service.dependencies().guest.is_none()
                && service.home().kind == CodexHomeKind::PersonalFolder
                && !transient.is_own_folder
            {
                service.check_personal_home()?;
                tokio::fs::create_dir_all(&service.home().codex_home)
                    .await
                    .map_err(|error| CodexError::Transport {
                        detail: "The Codex home folder could not be created.".to_owned(),
                        cause: Some(Box::new(error)),
                    })?;
            }
            service
                .ensure_started(self.dependencies.startup_timeout)
                .await?;
        } else {
            transient
                .service
                .join_start(self.dependencies.startup_timeout)
                .await?;
        }
        if transient.is_withdrawn() {
            transient.service.retire().await?;
            return Err(withdrawn_refusal());
        }
        Ok(())
    }

    #[cfg(test)]
    pub(super) fn has_transient_on(&self, codex_home: &Path) -> bool {
        self.lock()
            .transient
            .iter()
            .any(|transient| transient.home().codex_home == codex_home)
    }
}

impl RegisteredServices {
    // Shutdown closes admission permanently. Forget a stopped service there even if its
    // holder is still active. Ordinary withdrawal waits for the last release as before.
    fn confirm_transient_stop(&mut self, service: &Arc<CodexService>) -> Option<ReleasedTransient> {
        self.withdrawing.remove(&service.id());
        let released = self.shared_transients.released.remove(&service.id());
        if self.is_shutting_down || released.is_some() {
            self.transient.retain(|prior| !Arc::ptr_eq(prior, service));
        }
        released
    }

    /// Unshare the account's transients in the same snapshot as its lasting services.
    /// Keep upgraded holders alive until the caller releases the registry lock.
    pub(super) fn withdraw_account_transients(
        &mut self,
        provider_account_id: &ProviderAccountId,
        withdrawn_holds: &mut Vec<Arc<HeldTransientService>>,
    ) -> Vec<Arc<CodexService>> {
        let transients: Vec<Arc<CodexService>> = self
            .transient
            .iter()
            .filter(|transient| transient.home_owner().as_ref() == Some(provider_account_id))
            .cloned()
            .collect();
        for transient in &transients {
            let withdrawn = self
                .shared_transients
                .by_home
                .remove(transient.home())
                .and_then(|shared| shared.upgrade());
            if let Some(withdrawn) = withdrawn {
                withdrawn.is_withdrawn.store(true, Ordering::SeqCst);
                withdrawn_holds.push(withdrawn);
            }
        }
        transients
    }
}

impl HeldTransientService {
    /// The transient service itself.
    pub(super) fn service(&self) -> &Arc<CodexService> {
        &self.service
    }

    // Whether it was withdrawn from a removed account's home.
    pub(super) fn is_withdrawn(&self) -> bool {
        self.is_withdrawn.load(Ordering::SeqCst)
    }

    // Lets `shared` go and answers once the service is retired: at once where this was its last
    // holder, else once every other holder let it go too, or once the daemon's stop, which stops
    // it, ended the retirement.
    pub(super) async fn release(shared: Arc<Self>) -> Result<(), CodexError> {
        let mut retired = shared.retired.subscribe();
        drop(shared);
        retired
            .wait_for(|is_retired| *is_retired)
            .await
            .map_err(retirement_failed)?;
        Ok(())
    }
}

fn retirement_failed(error: impl std::error::Error + Send + Sync + 'static) -> CodexError {
    CodexError::Transport {
        detail: "The previous Codex service could not be retired.".to_owned(),
        cause: Some(Box::new(error)),
    }
}

impl Drop for HeldTransientService {
    // Stops the service on the driver's tracked tasks once it is free to stop, a start still under
    // way waited out first, forgets it, tells its events it is retired and removes a folder of the
    // daemon's own it ran in, then lets the hold go, so no caller on its home starts another while
    // it stops; a shutdown meanwhile ends the wait once it has stopped the service, and a caller
    // that takes the home after it starts none. A shared one is no longer offered from this point
    // on, its last holder gone.
    fn drop(&mut self) {
        let service = Arc::clone(&self.service);
        let is_own_folder = self.is_own_folder;
        let read_folder = self.read_folder.take();
        let hold = self.hold.take().expect("the hold is taken only here");
        let services = Arc::clone(&self.services);
        {
            let mut registered = lock(&services);
            registered.shared_transients.released.insert(
                service.id(),
                ReleasedTransient {
                    mounted_home: self.mounted_home.take(),
                    is_own_folder,
                    read_folder,
                    retired: Some(self.retired.clone()),
                },
            );
            let shared = &mut registered.shared_transients.by_home;
            if shared
                .get(service.home())
                .is_some_and(|held| held.strong_count() == 0)
            {
                shared.remove(service.home());
            }
        }
        self.tasks.spawn(async move {
            let freed = if service.home().kind.is_temporary_read() {
                // A private read has no terminal users. Retire even a pending start
                // without issuing a further provider request after cancellation.
                Ok(())
            } else {
                tokio::select! {
                    freed = service.when_free_to_stop() => freed,
                    // Withdrawal also shuts the supervisor down. It still needs its last
                    // holder to finish the registration and folder cleanup.
                    () = service.when_shut_down() => Ok(()),
                }
            };
            // No session runs on it, so a failed wait stops it all the same.
            if let Err(error) = freed {
                tracing::warn!(
                    error = &error as &(dyn std::error::Error + 'static),
                    "whether a codex transient service is free could not be read; it is stopped"
                );
            }
            if let Err(error) = retire_transient(&services, &service).await {
                if let Some(released) = lock(&services)
                    .shared_transients
                    .released
                    .get_mut(&service.id())
                {
                    released.retired = None;
                }
                tracing::warn!(
                    error = &error as &(dyn std::error::Error + 'static),
                    "the Codex transient service could not be retired"
                );
            }
            drop(hold);
        });
    }
}

/// Retire a transient service permanently. Withdrawal can stop it before its
/// last holder releases it. Only that release authorizes removing its folders.
/// Fails while the stop remains unconfirmed or the daemon is shutting down.
pub(super) async fn retire_transient(
    services: &Mutex<RegisteredServices>,
    service: &Arc<CodexService>,
) -> Result<(), CodexError> {
    let stopping = {
        let registered = lock(services);
        if registered.is_shutting_down
            && registered
                .transient
                .iter()
                .any(|prior| Arc::ptr_eq(prior, service))
        {
            // Shutdown owns the pending stop. A failure leaves the original service
            // and the holder's release together in the registry.
            return Err(shut_down_refusal());
        }
        !registered.is_shutting_down
    };
    if stopping {
        service.retire().await?;
    }
    let released = lock(services).confirm_transient_stop(service);
    if let Some(released) = released {
        released.cleanup(service).await?;
    }
    Ok(())
}

impl ReleasedTransient {
    // Only a confirmed stop and the last holder's release together authorize cleanup.
    async fn cleanup(self, service: &Arc<CodexService>) -> Result<(), CodexError> {
        let Self {
            mounted_home,
            is_own_folder,
            read_folder,
            retired,
        } = self;
        service.dependencies().events.retired(service);
        // A folder left behind is emptied by the next caller that makes a service in it.
        if is_own_folder
            && let Err(error) = ReadFolderAction::Retire
                .apply(
                    service.dependencies(),
                    service.dependencies().guest.as_deref(),
                )
                .await
        {
            tracing::warn!(
                error = &error as &(dyn std::error::Error + 'static),
                "the empty codex folder a read ran in could not be removed"
            );
        }
        if let Some(folder) = read_folder {
            if service.home().kind.is_temporary_read() {
                folder.try_remove().await.map_err(CodexError::Driver)?;
            } else {
                folder.remove().await;
            }
        }
        if let Some(home) = mounted_home {
            home.try_remove().await.map_err(CodexError::Driver)?;
        }
        if let Some(retired) = retired {
            retired.send_replace(true);
        }
        Ok(())
    }
}

/// Refusal while work is being withdrawn from an account home.
pub(super) fn withdrawn_refusal() -> CodexError {
    CodexError::Transport {
        detail: "The Codex services for this account have not finished stopping.".to_owned(),
        cause: None,
    }
}
