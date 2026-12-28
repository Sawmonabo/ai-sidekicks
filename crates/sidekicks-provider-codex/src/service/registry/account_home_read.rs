//! A read or account act no session names on an account's own home, so that it leaves no Codex
//! process running: it runs on the account's lasting service while that serves, which it never
//! stops, and otherwise on the transient service on the home, which every caller of the same home
//! kind shares while any of them holds it. A read on the person's own Codex folder that must not
//! run on a service the folder already runs takes the shared transient service alone, on the
//! folder or on an empty one of the daemon's own standing in for it.

use std::future::Future;
use std::io;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex};

use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_platforms::Spawner;
use sidekicks_platforms::wsl::LaunchPolicy;
use sidekicks_provider::account::command::{preferred_account_place, preferred_guest};
use sidekicks_provider::account::credential_home::home_path;
use sidekicks_provider::account::credential_home::marks::MarkedHome;
use sidekicks_provider::account::read_folder::{ReadFolder, ReadFolderSelection};
use sidekicks_provider::driver::ProviderAccountFolders;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::wsl::{GuestHome, GuestTarget};
use sidekicks_std::file::run_on_blocking_thread;
use sidekicks_std::keyed_lock::{KeyHold, KeyWait};
use sidekicks_std::mutex_lock::lock;
use tokio::sync::OwnedRwLockReadGuard;
use tokio::sync::futures::Notified;
use tokio_util::sync::CancellationToken;

use crate::service::home::{CodexConversationHome, CodexHomeKind, CodexServiceHome};
use crate::service::process::LaunchFolders;
use crate::service::registry::personal_folder::read::ReadFolderAction;
use crate::service::registry::retire::HomeLookup;
use crate::service::registry::transient::{
    HeldTransientService, TRANSIENT_HOLDS, TransientUse, withdrawn_refusal,
};
use crate::service::registry::{CodexServiceRegistry, RegisteredServices, switching_home};
use crate::service::supervisor::CodexService;
use crate::session::errors::CodexError;
use crate::transport::connection::CodexAppServerConnection;

/// A service a caller holds on an account's home: the home's lasting service, which it
/// leaves running, or the transient service there, which the last holder's release or drop stops.
pub(crate) struct HeldServiceOnHome {
    selected: HeldService,
    services: Arc<Mutex<RegisteredServices>>,
    // Replacement must not move the home between verification and a queued request.
    _enrollment: Option<OwnedRwLockReadGuard<()>>,
}

/// One purge holds the original removal record and the actual conversation folder.
/// Several removed accounts can have conversations in the same switching folder.
#[derive(Clone)]
pub(crate) struct RemovedHome(Arc<RemovedSelection>);

struct RemovedSelection {
    original: MarkedHome,
    data: PathBuf,
    target: ReadFolderSelection,
    guest: Option<Arc<GuestHome>>,
    spawner: Spawner,
}

// Which service a caller holds.
enum HeldService {
    Lasting(Arc<CodexService>),
    Transient(Arc<HeldTransientService>),
}

/// Which service a hold on a home may take.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum HomeHold<'a> {
    /// The home's lasting service, or the folder's terminal or joined one, while it serves, else
    /// the shared transient service.
    ServingFirst,
    /// The original selection of a window start, even if the account moves.
    Selected,
    /// May run a sign-in or an account check on the mounted home in a distribution.
    Credentials(&'a ProviderAccountFolders),
    /// The shared transient service alone, never a service the home already runs.
    TransientOnly,
    /// The shared transient service alone, on a folder of the daemon's own that the caller who
    /// makes the service empties and makes first, and that the service's retirement removes.
    OwnFolder(&'a Path),
}

impl RemovedHome {
    /// The guest must hold the same folder while the launch waits for its spawner.
    pub(in crate::service) fn target(&self) -> &ReadFolderSelection {
        &self.0.target
    }

    /// Check the original registration and the exact entry the provider will open.
    pub(in crate::service) fn verify_entry(&self) -> io::Result<()> {
        self.0
            .original
            .verify_removed(&self.0.data, &crate::DESCRIPTOR)?;
        self.target().verify_entry()
    }

    /// Require the selected guest roots and any marked local account on the live channel.
    pub(in crate::service) async fn verify_guest(&self) -> io::Result<()> {
        if let Some(guest) = &self.0.guest {
            guest
                .check_running_account_home(
                    &self.0.spawner,
                    &crate::DESCRIPTOR,
                    &self.0.original.account_id,
                )
                .await
                .map_err(io::Error::other)?;
        }
        Ok(())
    }
}

impl PartialEq for RemovedHome {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for RemovedHome {}

impl CodexServiceRegistry {
    /// For display reads with no session, reuse a live service on the account's preferred
    /// installation. Prefer the shared service and never start or borrow a temporary one.
    pub(crate) async fn live_account_service(
        &self,
        account: &ProviderAccountId,
    ) -> Result<Option<Arc<CodexService>>, DriverError> {
        let place = preferred_account_place(
            &self.dependencies.spawner,
            &self.dependencies.pool,
            &crate::DESCRIPTOR,
        )
        .await?;
        Ok(self
            .services()
            .into_iter()
            .filter(|service| {
                service
                    .dependencies()
                    .guest
                    .as_ref()
                    .map(|guest| &guest.place)
                    == place.as_ref()
                    && service.serves_account(account)
            })
            .min_by_key(|service| service.home().kind != CodexHomeKind::Switching))
    }

    /// Runs `read`, which no session names, on a started service on `provider_account_id`'s home:
    /// the account's lasting service while it serves; else the transient service on the home,
    /// shared with every caller on it of the same home kind and stopped once its last holder
    /// settled and the service is free, so `read` sends nothing to the service once it has
    /// answered. The home is resolved again once the read holds it, so a read never starts a
    /// service in a home the account has left, and never stops the account's lasting service.
    /// Fails as the home's resolve fails, a removed account's among them, as the service's start
    /// fails, once the daemon is shutting down where it would take a transient service, and as
    /// `read` fails.
    pub(crate) async fn read_on_account_home<Answer, Failure, Reading>(
        &self,
        provider_account_id: &ProviderAccountId,
        guest: Option<&Arc<GuestHome>>,
        read: impl FnOnce(Arc<CodexService>) -> Reading,
    ) -> Result<Answer, Failure>
    where
        Reading: Future<Output = Result<Answer, Failure>>,
        Failure: From<CodexError>,
    {
        let (home, folders) = self.resolve_home(provider_account_id, guest).await?;
        let held = self
            .hold_service(
                home,
                Some((provider_account_id, folders)),
                guest,
                HomeHold::ServingFirst,
            )
            .await?;
        held.access(read).await
    }

    /// Hold the service on the window turn's original folders. Refuse any move or replacement.
    pub(crate) async fn hold_selected_account_home(
        &self,
        account: &ProviderAccountId,
        guest: Option<&Arc<GuestHome>>,
        folders: &ProviderAccountFolders,
    ) -> Result<HeldServiceOnHome, CodexError> {
        let (home, current) = self.resolve_home(account, guest).await?;
        if &current != folders {
            return Err(withdrawn_refusal());
        }
        self.hold_service(home, Some((account, current)), guest, HomeHold::Selected)
            .await
    }

    /// Reacquire the original account after a restart that needs exclusive enrollment.
    /// Refuse a withdrawn account or a change of folders even if the paths are reused.
    pub(crate) async fn hold_after_restart<Restart>(
        &self,
        original: &Arc<CodexService>,
        restart: impl FnOnce() -> Restart,
    ) -> Result<HeldServiceOnHome, CodexError>
    where
        Restart: Future<Output = Result<(), CodexError>>,
    {
        let home = original.home();
        let account = home.provider_account_id().ok_or_else(withdrawn_refusal)?;
        let lookup = {
            let registered = self.lock();
            if !registered
                .by_home
                .get(&home.codex_home)
                .is_some_and(|current| Arc::ptr_eq(current, original))
            {
                return Err(withdrawn_refusal());
            }
            registered.begin_lookup(account)?
        };
        restart().await?;
        let guest = original.dependencies().guest.as_ref();
        let (resolved, folders) = self.resolve_home(account, guest).await?;
        if &resolved != home {
            return Err(withdrawn_refusal());
        }
        let folders = Arc::new(folders);
        original.bind_account_folders(Arc::clone(&folders), None)?;
        let current = {
            let registered = self.lock();
            registered.check_lookup(Some(&lookup), &home.codex_home)?;
            registered
                .by_home
                .get(&home.codex_home)
                .filter(|current| current.home() == home)
                .cloned()
                .ok_or_else(withdrawn_refusal)?
        };
        self.start_hold(HeldService::Lasting(current), guest, Some(folders))
            .await
    }

    /// Reads an account's selected credential folders through the service held
    /// on that home. Fails if the folders or service change or the read fails.
    pub(crate) async fn read_on_home<Answer, Failure, Reading>(
        &self,
        home: CodexServiceHome,
        folders: &ProviderAccountFolders,
        read: impl FnOnce(Arc<CodexService>) -> Reading,
    ) -> Result<Answer, Failure>
    where
        Reading: Future<Output = Result<Answer, Failure>>,
        Failure: From<CodexError>,
    {
        let held = self.hold_credential_service(home, folders).await?;
        held.access(read).await
    }

    /// Holds a service for account commands, using the mounted sign-in only if Codex is
    /// installed solely in a distribution. A session never joins a service on that mount.
    pub(crate) async fn hold_credential_service(
        &self,
        home: CodexServiceHome,
        folders: &ProviderAccountFolders,
    ) -> Result<HeldServiceOnHome, CodexError> {
        self.hold_service(home, None, None, HomeHold::Credentials(folders))
            .await
    }

    /// An API key only lives in the named account's current process. Refuse a
    /// draining or withdrawn owner instead of sending a logout to its replacement.
    pub(crate) async fn hold_api_key_service(
        &self,
        account: &ProviderAccountId,
        folders: &ProviderAccountFolders,
    ) -> Result<Option<HeldServiceOnHome>, CodexError> {
        let path = &folders.configuration_folder;
        let service = {
            let registered = self.lock();
            registered.check_admission(Some(account), path)?;
            let Some(service) = registered
                .by_home
                .get(path)
                .filter(|service| service.is_serving())
            else {
                if registered
                    .replaced
                    .iter()
                    .any(|service| service.home().codex_home == *path && service.is_serving())
                {
                    return Err(withdrawn_refusal());
                }
                return Ok(None);
            };
            if !matches!(&service.home().kind, CodexHomeKind::ApiKeyAccount(id) if id == account) {
                return Err(withdrawn_refusal());
            }
            Arc::clone(service)
        };
        self.start_hold(
            HeldService::Lasting(service),
            None,
            Some(Arc::new(folders.clone())),
        )
        .await
        .map(Some)
    }

    /// Keep a removed payer's selection private through retirement. A missing conversation
    /// folder fails the purge, even when another service has already opened that path.
    pub(super) async fn hold_removed_home(
        &self,
        original: MarkedHome,
        home: CodexConversationHome,
        guest: Option<Arc<GuestHome>>,
        lookup: &HomeLookup<'_>,
    ) -> Result<(HeldServiceOnHome, LaunchFolders), DriverError> {
        let data = self.data_folder().to_owned();
        let mut location = guest;
        let spawner = self.dependencies.spawner.clone();
        let selected = run_on_blocking_thread(move || {
            let root = location.as_ref().map_or(&data, |guest| &guest.data);
            let folder = match home {
                CodexConversationHome::Account => home_path(root, &original.account_id),
                CodexConversationHome::Switching => switching_home(root),
            };
            let target = ReadFolderSelection::open_existing(&data, location.as_deref(), folder)?;
            if let Some(guest) = location.as_mut() {
                Arc::make_mut(guest).retain_conversation_home(
                    &target,
                    (home == CodexConversationHome::Account).then_some(&original),
                )?;
            }
            Ok(RemovedHome(Arc::new(RemovedSelection {
                original,
                data,
                target,
                guest: location,
                spawner,
            })))
        })
        .await
        .map_err(|error| DriverError::Internal(Box::new(error)))?;
        let hold = TRANSIENT_HOLDS
            .acquire(CodexServiceHome {
                codex_home: selected.target().host_path().to_owned(),
                kind: CodexHomeKind::RemovedAccount,
            })
            .await;
        let hold = self.settle_prior_transient(hold).await?;
        let guest = selected.0.guest.as_ref();
        let transient = self.transient_service(
            hold,
            guest.map(|guest| (guest, selected.target().path())),
            TransientUse::Removed(&selected, lookup),
        )?;
        let held = self
            .start_hold(HeldService::Transient(transient), guest, None)
            .await?;
        Ok((held, LaunchFolders::Removed(selected)))
    }

    /// Hold an exclusive probe or key check until its service stops. Refuse changed storage,
    /// a failed start or a request to run a persistent home in a disposable directory.
    pub(crate) async fn hold_read_service(
        &self,
        folder: ReadFolder,
        guest: Option<&Arc<GuestHome>>,
        kind: CodexHomeKind,
    ) -> Result<HeldServiceOnHome, CodexError> {
        if !kind.is_temporary_read() {
            return Err(withdrawn_refusal());
        }
        let codex_home = folder.selection().host_path().to_owned();
        let (path, usage) = self.temporary_home(folder, guest, &kind).await?;
        let home = CodexServiceHome { codex_home, kind };
        let hold = TRANSIENT_HOLDS.acquire(home).await;
        let hold = self.settle_prior_transient(hold).await?;
        let transient =
            self.transient_service(hold, guest.map(|guest| (guest, path.as_path())), usage)?;
        self.start_hold(HeldService::Transient(transient), guest, None)
            .await
    }

    /// Selects an installation for a read with no project, failing when it cannot be reached.
    /// A sign-in needs only the command and uses the mounted home.
    pub(crate) async fn preferred_guest(
        &self,
        account: Option<&ProviderAccountId>,
    ) -> Result<Option<Arc<GuestHome>>, DriverError> {
        preferred_guest(
            &self.dependencies.spawner,
            &self.dependencies.pool,
            &self.dependencies.command_search,
            &crate::DESCRIPTOR,
            account.map(|id| (id, self.dependencies.account_registry.as_ref())),
        )
        .await
    }

    /// The service of the daemon's on `codex_home`, a replaced one still draining among them,
    /// that serves; `None` where none does.
    pub(crate) fn serving_service_on(&self, codex_home: &Path) -> Option<Arc<CodexService>> {
        self.service_on(codex_home)
            .filter(|service| service.is_serving())
    }

    /// A started service on `home` of the kind `hold` may take, shared by callers on that
    /// home of the same kind. Resolve a registered account again once the caller
    /// holds it. Only ordinary reads follow moves. Refuse replacements at the selected paths.
    /// Fails if selection, folder preparation or service startup fails.
    pub(super) async fn hold_service(
        &self,
        mut home: CodexServiceHome,
        registered: Option<(&ProviderAccountId, ProviderAccountFolders)>,
        guest: Option<&Arc<GuestHome>>,
        hold: HomeHold<'_>,
    ) -> Result<HeldServiceOnHome, CodexError> {
        let may_take_serving = !matches!(hold, HomeHold::TransientOnly | HomeHold::OwnFolder(_));
        let account = home.provider_account_id().cloned();
        let lookup = if let Some(id) = &account {
            self.retry_account_withdrawal(id).await?;
            Some(self.lock().begin_lookup(id)?)
        } else {
            None
        };
        let mut registered = registered.map(|(id, folders)| (id, Arc::new(folders)));
        let credentials = if let HomeHold::Credentials(folders) = hold {
            Some(Arc::new(folders.clone()))
        } else {
            None
        };
        // The caller's place in line for the home, kept while it waits on.
        let mut waiting = None;
        loop {
            let folders = credentials
                .as_ref()
                .or_else(|| registered.as_ref().map(|(_, folders)| folders));
            // Armed before the looks, so a transient shared after them still wakes the wait.
            let shared = self.transient_shared();
            let notified = shared.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            let lasting = || {
                let service = if home.provider_account_id().is_some() {
                    self.home_service(&home.codex_home)
                } else {
                    self.service_on(&home.codex_home)
                };
                service.filter(|service| service.home() == &home && service.is_serving())
            };
            let selected = if may_take_serving && let Some(service) = lasting() {
                HeldService::Lasting(service)
            } else if let Some(transient) = self.join_shared_transient(&home, hold)
                && (matches!(hold, HomeHold::Credentials(_))
                    || !transient.service().uses_mounted_home())
            {
                HeldService::Transient(transient)
            } else {
                let Some(home_hold) = take_home(&home, &mut waiting, notified).await else {
                    continue;
                };
                if may_take_serving && let Some(service) = lasting() {
                    HeldService::Lasting(service)
                } else {
                    HeldService::Transient(
                        self.publish_transient(home_hold, guest, hold, lookup.as_ref(), folders)
                            .await?,
                    )
                }
            };
            // A removal before publication fails the lookup. After publication it can
            // find and retire this exact holder, even if the caller waited for it.
            if let Some((account, original)) = &registered {
                let (resolved, current) = self.resolve_home(account, guest).await?;
                if &current != original.as_ref()
                    && (current.configuration_folder == original.configuration_folder
                        || resolved == home)
                {
                    return Err(CodexError::Transport {
                        detail: "The Codex account folder changed.".to_owned(),
                        cause: None,
                    });
                }
                if resolved != home {
                    if hold == HomeHold::Selected {
                        return Err(withdrawn_refusal());
                    }
                    home = resolved;
                    registered = Some((*account, Arc::new(current)));
                    continue;
                }
                if let HeldService::Lasting(service) = &selected
                    && !lasting().is_some_and(|current| Arc::ptr_eq(service, &current))
                {
                    continue;
                }
            }
            self.lock()
                .check_lookup(lookup.as_ref(), &home.codex_home)?;
            return self
                .start_hold(selected, guest, folders.map(Arc::clone))
                .await;
        }
    }

    async fn publish_transient(
        &self,
        mut home_hold: KeyHold<'static, CodexServiceHome>,
        guest: Option<&Arc<GuestHome>>,
        hold: HomeHold<'_>,
        lookup: Option<&HomeLookup<'_>>,
        folders: Option<&Arc<ProviderAccountFolders>>,
    ) -> Result<Arc<HeldTransientService>, CodexError> {
        home_hold = self.settle_prior_transient(home_hold).await?;
        let absent = if let HomeHold::OwnFolder(source) = hold {
            // A cancelled reader must keep the home held until the disk operation
            // completes. Otherwise a delayed removal can erase the next reader's home.
            let services = Arc::clone(&self.dependencies);
            let guest = guest.cloned();
            home_hold = self
                .dependencies
                .tasks
                .spawn(async move {
                    let _selection = ReadFolderAction::Prepare
                        .apply(&services, guest.as_deref())
                        .await?;
                    Ok::<_, CodexError>(home_hold)
                })
                .await
                .map_err(|error| CodexError::Transport {
                    detail: "The Codex settings folder could not be prepared.".to_owned(),
                    cause: Some(Box::new(error)),
                })??;
            Some(source)
        } else {
            None
        };
        let mounted = if matches!(hold, HomeHold::Credentials(_)) {
            self.preferred_guest(None)
                .await
                .map_err(CodexError::Driver)?
        } else {
            None
        };
        let sqlite = if let Some(guest) = &mounted {
            let account = home_hold
                .key()
                .provider_account_id()
                .expect("only an account home is mounted");
            guest
                .check_account_home(&self.dependencies.spawner, &crate::DESCRIPTOR, account)
                .await
                .map_err(CodexError::Driver)?;
            let sqlite = ReadFolder::create(
                &self.dependencies.data_folder,
                Some((guest, &self.dependencies.spawner)),
                &["codex", "credential-reads"],
            )
            .await
            .map_err(CodexError::Driver)?;
            Some(sqlite)
        } else {
            None
        };
        self.share_transient_service(
            home_hold,
            absent,
            mounted.as_ref().or(guest),
            sqlite,
            lookup,
            folders,
        )
    }

    /// Resolve both the service path and the original credentials. A distribution
    /// uses its local home for the service and the host folders for the login.
    pub(crate) async fn resolve_home(
        &self,
        provider_account_id: &ProviderAccountId,
        guest: Option<&Arc<GuestHome>>,
    ) -> Result<(CodexServiceHome, ProviderAccountFolders), CodexError> {
        let (folders, kind) = self
            .homes
            .codex_home_for(provider_account_id)
            .await
            .map_err(CodexError::Driver)?;
        let codex_home = if let Some(guest) = guest {
            let account = guest
                .account
                .as_ref()
                .expect("an account read resolves its local home");
            guest.host_path(&account.local)
        } else {
            folders.configuration_folder.clone()
        };
        Ok((CodexServiceHome { codex_home, kind }, folders))
    }

    /// Waits for a lasting service to start or reconnect and leaves it running after the read.
    /// Fails when the service cannot be started.
    pub(super) async fn hold_lasting(
        &self,
        service: Arc<CodexService>,
        guest: Option<&Arc<GuestHome>>,
    ) -> Result<HeldServiceOnHome, CodexError> {
        self.start_hold(HeldService::Lasting(service), guest, None)
            .await
    }

    // A wait for another holder, guest discovery or a previous retirement can
    // outlive the original selection. Recheck it at launch and after startup.
    async fn start_hold(
        &self,
        selected: HeldService,
        guest: Option<&Arc<GuestHome>>,
        folders: Option<Arc<ProviderAccountFolders>>,
    ) -> Result<HeldServiceOnHome, CodexError> {
        // Never wait behind a replacement while owning an account lock. Once
        // admitted, verify that the selected supervisor still owns this home.
        let enrollment = match &selected {
            HeldService::Lasting(service) if service.home().provider_account_id().is_some() => {
                Some(
                    Arc::clone(&service.enrollment)
                        .try_read_owned()
                        .map_err(|error| CodexError::Transport {
                            detail: "The Codex account is changing services.".to_owned(),
                            cause: Some(Box::new(error)),
                        })?,
                )
            }
            HeldService::Lasting(_) | HeldService::Transient(_) => None,
        };
        let held = HeldServiceOnHome {
            selected,
            services: Arc::clone(&self.services),
            _enrollment: enrollment,
        };
        if let Some(folders) = folders {
            let sqlite = match &held.selected {
                HeldService::Lasting(_) => None,
                HeldService::Transient(transient) => transient.read_folder.as_ref(),
            };
            held.service().bind_account_folders(folders, sqlite)?;
        }
        // Borrowing an active supervisor never grants its wake permission to a passive read.
        let policy = if guest.is_some_and(|home| GuestTarget::Selected(home).running_only()) {
            LaunchPolicy::RunningOnly
        } else {
            LaunchPolicy::AllowBoot
        };
        held.verify_with_policy(policy).await?;
        let bound = self.dependencies.startup_timeout;
        match &held.selected {
            HeldService::Lasting(service) if service.may_start_for(guest)? => {
                service.ensure_started(bound).await?;
            }
            HeldService::Lasting(service) => service.join_start(bound).await?,
            HeldService::Transient(transient) => {
                self.start_shared_transient(transient, guest).await?;
            }
        }
        held.verify().await?;
        Ok(held)
    }
}

impl CodexService {
    /// A removal mark participates in withdrawal without naming a signed-in payer.
    pub(super) fn home_owner(&self) -> Option<ProviderAccountId> {
        if self.home().kind == CodexHomeKind::RemovedAccount
            && let LaunchFolders::Removed(home) = self.launch_check()?.folders
        {
            return Some(home.0.original.account_id.clone());
        }
        self.home().provider_account_id().cloned()
    }

    /// Check the bound host entries and the guest's original selection, including a
    /// guest-local account. Return the same entries for a final blocking check.
    pub(in crate::service) async fn verify_launch_folders(
        &self,
        policy: LaunchPolicy,
    ) -> Result<LaunchFolders, CodexError> {
        let check = self.launch_check().ok_or_else(withdrawn_refusal)?;
        let dependencies = self.dependencies();
        match (
            &dependencies.guest,
            self.home().provider_account_id(),
            policy,
        ) {
            (Some(guest), Some(account), LaunchPolicy::RunningOnly) => {
                guest
                    .check_running_account_home(&dependencies.spawner, &crate::DESCRIPTOR, account)
                    .await
                    .map_err(CodexError::Driver)?;
                check.folders.verify().await
            }
            (Some(guest), Some(account), LaunchPolicy::AllowBoot) => {
                check
                    .folders
                    .verify_guest(&dependencies.spawner, guest, account)
                    .await
            }
            _ => check.folders.verify().await,
        }
        .map_err(|error| CodexError::Driver(DriverError::Internal(Box::new(error))))?;
        Ok(check.folders)
    }

    /// Reuse only a service on the selected disk and account directory.
    /// A passive read may start a service through its own live channel,
    /// but cannot trigger another holder's active launcher.
    pub(super) fn may_start_for(&self, guest: Option<&Arc<GuestHome>>) -> Result<bool, CodexError> {
        let Some(selected) = guest else {
            return Ok(true);
        };
        let serving = self
            .dependencies()
            .guest
            .as_deref()
            .filter(|home| {
                home.shares_storage(selected)
                    && (self.home().provider_account_id().is_none()
                        || selected.account.is_none()
                        || home.account == selected.account)
            })
            .ok_or_else(|| CodexError::Transport {
                detail: "The distribution's Codex storage changed.".to_owned(),
                cause: None,
            })?;
        Ok(!GuestTarget::Selected(selected).running_only()
            || GuestTarget::Selected(serving).running_only())
    }

    /// Outside recovery use the ready service's primary connection.
    pub(crate) fn serves_account(&self, account: &ProviderAccountId) -> bool {
        self.is_serving()
            && !self.is_coming_back()
            && self
                .connection()
                .is_ok_and(|live| self.serves_account_on(account, &live))
    }

    /// Captures the current payer on this exact connection. Also recheck
    /// the dial after a wait since a redial may keep the same account.
    pub(crate) fn current_payment(
        &self,
        account: &ProviderAccountId,
        connection: &CodexAppServerConnection,
    ) -> Option<CancellationToken> {
        let payment = if self.uses_handed_login() {
            self.dependencies().switching.current_payment(account)?
        } else {
            self.dependencies().switching.withdrawing.child_token()
        };
        (self.serves_account_on(account, connection) && !payment.is_cancelled()).then_some(payment)
    }

    /// Confirm this exact connection's payer. Recovery can use an adopted connection
    /// while it is restoring the attached sessions, before publishing readiness.
    pub(crate) fn serves_account_on(
        &self,
        account: &ProviderAccountId,
        connection: &CodexAppServerConnection,
    ) -> bool {
        let switching = &self.dependencies().switching;
        switching.check_sign_in(self).is_ok()
            && self.provider_account_id().as_ref() == Some(account)
            && self.is_current_connection(connection)
    }
}

impl HeldServiceOnHome {
    /// Stop a pending write when this exact service is withdrawn.
    pub(crate) fn withdrawal(&self) -> &CancellationToken {
        &self.service().dependencies().switching.withdrawing
    }

    /// Reject withdrawal or replaced folders without starting a disconnected guest.
    pub(crate) async fn verify(&self) -> Result<(), CodexError> {
        self.verify_with_policy(LaunchPolicy::RunningOnly).await
    }

    async fn verify_with_policy(&self, policy: LaunchPolicy) -> Result<(), CodexError> {
        let service = self.service();
        let home = service.home();
        let owner = service.home_owner();
        let account = owner.as_ref();
        if account.is_none() && home.kind == CodexHomeKind::RemovedAccount {
            return Err(withdrawn_refusal());
        }
        if account.is_none()
            && home.kind != CodexHomeKind::Switching
            && !home.kind.is_temporary_read()
        {
            return Ok(());
        }
        let check_current = || {
            let registered = lock(&self.services);
            registered.check_admission(account, &home.codex_home)?;
            let current = match &self.selected {
                HeldService::Lasting(_) => registered
                    .by_home
                    .get(&home.codex_home)
                    .is_some_and(|live| Arc::ptr_eq(live, service)),
                HeldService::Transient(transient) => {
                    !transient.is_withdrawn()
                        && registered
                            .transient
                            .iter()
                            .any(|live| Arc::ptr_eq(live, service))
                }
            };
            if !current || service.is_shut_down() || self.withdrawal().is_cancelled() {
                return Err(withdrawn_refusal());
            }
            Ok(())
        };
        check_current()?;
        service.verify_launch_folders(policy).await?;
        check_current()
    }

    /// Run one operation on this hold. Refuse its result if the folders changed
    /// during the request, including when the provider refused it.
    pub(crate) async fn access<Answer, Failure, Operation>(
        &self,
        operation: impl FnOnce(Arc<CodexService>) -> Operation,
    ) -> Result<Answer, Failure>
    where
        Operation: Future<Output = Result<Answer, Failure>>,
        Failure: From<CodexError>,
    {
        self.verify().await?;
        let answer = operation(Arc::clone(self.service())).await;
        self.verify().await?;
        answer
    }

    /// Holds a lasting service without starting it, so a purge can check for a restart first.
    pub(super) fn lasting(registry: &CodexServiceRegistry, service: Arc<CodexService>) -> Self {
        Self {
            selected: HeldService::Lasting(service),
            services: Arc::clone(&registry.services),
            _enrollment: None,
        }
    }

    /// The service held.
    pub(crate) fn service(&self) -> &Arc<CodexService> {
        match &self.selected {
            HeldService::Lasting(service) => service,
            HeldService::Transient(transient) => transient.service(),
        }
    }

    /// Whether the service held is the home's transient one rather than its lasting one.
    pub(crate) fn is_transient(&self) -> bool {
        matches!(self.selected, HeldService::Transient(_))
    }

    /// Lets the service go and answers once a transient one has stopped and the registry forgot
    /// it: at once where this was its last holder, else once every other holder let it go too; a
    /// lasting one runs on. Fails when retirement cannot be confirmed.
    pub(crate) async fn release(self) -> Result<(), CodexError> {
        match self.selected {
            HeldService::Lasting(_) => Ok(()),
            HeldService::Transient(transient) => HeldTransientService::release(transient).await,
        }
    }
}

// The hold of `home` under its kind, or `None` once a transient service is shared on any home,
// which the caller looks at before it waits again; `waiting` keeps the caller's place in line
// between waits.
async fn take_home(
    home: &CodexServiceHome,
    waiting: &mut Option<(CodexServiceHome, KeyWait<'static, CodexServiceHome>)>,
    shared: Pin<&mut Notified<'_>>,
) -> Option<KeyHold<'static, CodexServiceHome>> {
    let mut wait = match waiting.take() {
        Some((waited, wait)) if waited == *home => wait,
        // A place kept on a home the account left, or under a kind it no longer has, is given up.
        Some(_) | None => match TRANSIENT_HOLDS.try_acquire(home.clone()) {
            Ok(hold) => return Some(hold),
            Err(wait) => wait,
        },
    };
    tokio::select! {
        hold = &mut wait => Some(hold),
        () = shared => {
            *waiting = Some((home.clone(), wait));
            None
        }
    }
}
