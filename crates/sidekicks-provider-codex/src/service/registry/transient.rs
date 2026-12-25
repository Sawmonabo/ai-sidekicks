//! A transient service: one the daemon starts as its own child for the reads and account acts no
//! session names, held by each and stopped by its last holder, on an account's home or the person's
//! own Codex folder, on a socket of its own beside the home's, with the home's own switches and no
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
use sidekicks_platforms::PathRules;
use sidekicks_provider::account::read_folder::ReadFolder;
use sidekicks_provider::wsl::GuestHome;
use sidekicks_std::keyed_lock::{KeyHold, KeyedLock};
use sidekicks_std::mutex_lock::lock;
use tokio::sync::{Notify, watch};
use tokio_util::task::TaskTracker;

use crate::service::command_line::compose_thread_unload_override;
use crate::service::home::{CodexHomeKind, CodexServiceHome, CodexServiceKind};
use crate::service::registry::personal_folder::read::ReadFolderAction;
use crate::service::registry::retire::retire_service;
use crate::service::registry::{
    CodexServiceRegistry, RegisteredServices, home_config_overrides, home_socket_path,
    own_socket_path,
};
use crate::service::supervisor::refusals::shut_down_refusal;
use crate::service::supervisor::{CodexService, CodexServiceId, CodexServiceSocket};
use crate::session::errors::CodexError;

/// Held per home and home kind from a transient service's making until it has stopped: the kinds
/// of one home share no transient service, so one never waits out another kind's hold.
pub(super) static TRANSIENT_HOLDS: LazyLock<KeyedLock<CodexServiceHome>> =
    LazyLock::new(KeyedLock::new);

/// Whether another reader can borrow this service and who removes its home.
pub(super) enum TransientUse {
    /// A single credential check or stored turn read.
    Private,
    /// Shared by readers on the same home, possibly with a temporary database.
    Shared(Option<ReadFolder>),
    /// Shared by readers whose own folder is absent.
    StandIn,
}

/// A transient service with its home's hold, held among the transient services; dropping it
/// retires the service, so a holder that settles and one whose caller dropped it both stop it once.
pub(super) struct HeldTransientService {
    service: Arc<CodexService>,
    // Kept until the last user of a mounted sign-in stops its service.
    sqlite_home: Option<ReadFolder>,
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
    retired: Arc<watch::Sender<bool>>,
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
    is_own_folder: bool,
    sqlite_home: Option<ReadFolder>,
}

impl CodexServiceRegistry {
    /// Retry both failed account withdrawals and this folder's earlier transient stop.
    /// Keep the hold through cleanup even if the caller stops waiting.
    pub(super) async fn settle_prior_transient(
        &self,
        hold: KeyHold<'static, CodexServiceHome>,
    ) -> Result<KeyHold<'static, CodexServiceHome>, CodexError> {
        let (prior, withdrawals) = {
            let registered = self.lock();
            if registered.is_shutting_down {
                return Err(shut_down_refusal());
            }
            let withdrawn = |service: &&Arc<CodexService>| {
                service.is_shut_down()
                    && registered
                        .withdrawing
                        .get(&service.id())
                        .is_some_and(|id| Some(id) == hold.key().provider_account_id())
            };
            // Admission is per account, including reads in another distribution.
            let prior = registered
                .transient
                .iter()
                .filter(|service| service.home() == hold.key() || withdrawn(service))
                .cloned()
                .collect::<Vec<_>>();
            let withdrawals = registered
                .replaced
                .iter()
                .filter(withdrawn)
                .cloned()
                .collect::<Vec<_>>();
            (prior, withdrawals)
        };
        if prior.is_empty() && withdrawals.is_empty() {
            return Ok(hold);
        }
        let services = Arc::clone(&self.services);
        self.dependencies
            .tasks
            .spawn(async move {
                for service in withdrawals {
                    retire_service(&services, &service).await?;
                }
                for service in prior {
                    retire_transient(&services, &service).await?;
                }
                Ok(hold)
            })
            .await
            .map_err(|error| CodexError::Transport {
                detail: "The previous Codex service could not be retired.".to_owned(),
                cause: Some(Box::new(error)),
            })?
    }

    // A transient service on the home `hold` holds, of the kind it holds it under, made but not
    // started, held among the transient services until the returned service is dropped. Fails as
    // its socket cannot be named, and once the daemon is shutting down, so a read that takes the
    // home after the shutdown began starts no process; the hold is let go with the failure.
    pub(super) fn transient_service(
        &self,
        hold: KeyHold<'static, CodexServiceHome>,
        guest: Option<(&Arc<GuestHome>, &Path)>,
        usage: TransientUse,
    ) -> Result<Arc<HeldTransientService>, CodexError> {
        let (shared, is_own_folder, sqlite_home) = match usage {
            TransientUse::Private => (false, false, None),
            TransientUse::Shared(sqlite) => (true, false, sqlite),
            TransientUse::StandIn => (true, true, None),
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
        // The alias must live on the Linux disk even when the credential store is mounted.
        let socket_folder = guest.map_or(codex_home.as_path(), |(guest, _)| &guest.data);
        let path = own_socket_path(socket_folder).map_err(|error| CodexError::Transport {
            detail: "The socket of a Codex transient service could not be named.".to_owned(),
            cause: Some(Box::new(error)),
        })?;
        let (path, dependencies) = match guest {
            Some((guest, linux_home)) => (
                PathBuf::from(PathRules::NATIVE.posix_form(&path)),
                self.distribution_dependencies(
                    Arc::clone(guest),
                    linux_home.to_owned(),
                    sqlite_home.as_ref().map(|folder| folder.path().to_owned()),
                ),
            ),
            None => (path, Arc::clone(&self.dependencies)),
        };
        let home_socket = home_socket_path(&codex_home);
        let service = CodexService::new(
            CodexServiceHome { codex_home, kind },
            CodexServiceSocket { path, home_socket },
            CodexServiceKind::Transient,
            dependencies,
            config_overrides,
        );
        let mut services = self.lock();
        if services.is_shutting_down {
            return Err(shut_down_refusal());
        }
        if let Some(account) = service.home().provider_account_id()
            && services.withdrawing.values().any(|id| id == account)
        {
            return Err(withdrawn_refusal());
        }
        services.transient.push(Arc::clone(&service));
        let transient = Arc::new(HeldTransientService {
            service,
            sqlite_home,
            hold: Some(hold),
            is_withdrawn: AtomicBool::new(false),
            is_own_folder,
            services: Arc::clone(&self.services),
            tasks: self.dependencies.tasks.clone(),
            retired: Arc::new(watch::Sender::new(false)),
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
    // each waiting caller woken to look; where `is_own_folder`, the home is a folder of the
    // daemon's own its retirement removes. Fails as that does.
    pub(super) fn share_transient_service(
        &self,
        hold: KeyHold<'static, CodexServiceHome>,
        is_own_folder: bool,
        guest: Option<&Arc<GuestHome>>,
        sqlite: Option<ReadFolder>,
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
        let usage = if is_own_folder {
            TransientUse::StandIn
        } else {
            TransientUse::Shared(sqlite)
        };
        self.transient_service(hold, guest.zip(linux_home.as_deref()), usage)
    }

    // The transient service shared on `home`, of its kind, joined where one is held there.
    pub(super) fn join_shared_transient(
        &self,
        home: &CodexServiceHome,
    ) -> Option<Arc<HeldTransientService>> {
        self.lock()
            .shared_transients
            .by_home
            .get(home)
            .and_then(Weak::upgrade)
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
        if transient.is_withdrawn() {
            return Err(withdrawn_refusal());
        }
        if transient.service.may_start_for(guest)? {
            let service = &transient.service;
            if service.dependencies().guest.is_none()
                && service.home().kind == CodexHomeKind::PersonalFolder
                && !transient.is_own_folder
            {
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

    // Whether a transient service is on `codex_home`.
    pub(super) fn has_transient_on(&self, codex_home: &Path) -> bool {
        self.lock()
            .transient
            .iter()
            .any(|transient| transient.home().codex_home == codex_home)
    }
}

impl RegisteredServices {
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
            .filter(|transient| transient.home().provider_account_id() == Some(provider_account_id))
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
    fn is_withdrawn(&self) -> bool {
        self.is_withdrawn.load(Ordering::SeqCst)
    }

    // Lets `shared` go and answers once the service is retired: at once where this was its last
    // holder, else once every other holder let it go too, or once the daemon's stop, which stops
    // it, ended the retirement.
    pub(super) async fn release(shared: Arc<Self>) {
        let mut retired = shared.retired.subscribe();
        drop(shared);
        if retired.wait_for(|is_retired| *is_retired).await.is_err() {
            tracing::debug!("the Codex transient service still needs retirement");
        }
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
        let sqlite_home = self.sqlite_home.take();
        let hold = self.hold.take().expect("the hold is taken only here");
        let services = Arc::clone(&self.services);
        let retired = Arc::clone(&self.retired);
        {
            let mut registered = lock(&services);
            registered.shared_transients.released.insert(
                service.id(),
                ReleasedTransient {
                    is_own_folder,
                    sqlite_home,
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
            let freed = tokio::select! {
                freed = service.when_free_to_stop() => freed,
                // Withdrawal also shuts the supervisor down. It still needs its last
                // holder to finish the registration and folder cleanup.
                () = service.when_shut_down() => Ok(()),
            };
            // No session runs on it, so a failed wait stops it all the same.
            if let Err(error) = freed {
                tracing::warn!(
                    error = &error as &(dyn std::error::Error + 'static),
                    "whether a codex transient service is free could not be read; it is stopped"
                );
            }
            match retire_transient(&services, &service).await {
                Ok(()) => {
                    retired.send_replace(true);
                }
                Err(error) => tracing::warn!(
                    error = &error as &(dyn std::error::Error + 'static),
                    "the Codex transient service could not be retired"
                ),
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
    if lock(services).is_shutting_down {
        return Err(shut_down_refusal());
    }
    service.retire().await?;
    let ReleasedTransient {
        is_own_folder,
        sqlite_home,
    } = {
        let mut registered = lock(services);
        registered.withdrawing.remove(&service.id());
        let Some(released) = registered.shared_transients.released.remove(&service.id()) else {
            return Ok(());
        };
        registered
            .transient
            .retain(|prior| !Arc::ptr_eq(prior, service));
        released
    };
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
    if let Some(sqlite) = sqlite_home {
        sqlite.remove().await;
    }
    Ok(())
}

// The refusal of a start of a transient service withdrawn from a removed account's home.
fn withdrawn_refusal() -> CodexError {
    CodexError::Transport {
        detail: "The Codex service on a removed account's home was stopped.".to_owned(),
        cause: None,
    }
}
