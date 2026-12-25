//! A read or account act no session names on an account's own home, so that it leaves no Codex
//! process running: it runs on the account's lasting service while that serves, which it never
//! stops, and otherwise on the transient service on the home, which every caller of the same home
//! kind shares while any of them holds it. A read on the person's own Codex folder that must not
//! run on a service the folder already runs takes the shared transient service alone, on the
//! folder or on an empty one of the daemon's own standing in for it.

use std::future::Future;
use std::path::Path;
use std::pin::Pin;
use std::sync::Arc;

use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_provider::account::command::{preferred_account_place, preferred_guest};
use sidekicks_provider::account::read_folder::ReadFolder;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::wsl::GuestHome;
use sidekicks_std::keyed_lock::{KeyHold, KeyWait};
use sidekicks_std::missing_entry::MissingEntry as _;
use tokio::sync::futures::Notified;

use crate::service::home::{CodexHomeKind, CodexServiceHome};
use crate::service::registry::CodexServiceRegistry;
use crate::service::registry::transient::{HeldTransientService, TRANSIENT_HOLDS};
use crate::service::supervisor::CodexService;
use crate::session::errors::CodexError;

/// A service a caller holds on an account's home: the home's lasting service, which it
/// leaves running, or the transient service there, which the last holder's release or drop stops.
pub(crate) struct HeldServiceOnHome(HeldService);

// Which service a caller holds.
enum HeldService {
    Lasting(Arc<CodexService>),
    Transient(Arc<HeldTransientService>),
}

/// Which service a hold on a home may take.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum HomeHold {
    /// The home's lasting service, or the folder's terminal or joined one, while it serves, else
    /// the shared transient service.
    ServingFirst,
    /// May run a sign-in or an account check on the mounted home in a distribution.
    Credentials,
    /// The shared transient service alone, never a service the home already runs.
    TransientOnly,
    /// The shared transient service alone, on a folder of the daemon's own that the caller who
    /// makes the service empties and makes first, and that the service's retirement removes.
    OwnFolder,
}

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
        let home = self.resolve_home(provider_account_id, guest).await?;
        let held = self
            .hold_service(
                home,
                Some(provider_account_id),
                guest,
                HomeHold::ServingFirst,
            )
            .await?;
        read(Arc::clone(held.service())).await
    }

    /// Runs `read`, which no session names, on a started service held on `home`, as
    /// [`Self::hold_service_on_home`] holds one, let go once `read` settled. Fails as the hold
    /// fails and as `read` fails.
    pub(crate) async fn read_on_home<Answer, Failure, Reading>(
        &self,
        home: CodexServiceHome,
        read: impl FnOnce(Arc<CodexService>) -> Reading,
    ) -> Result<Answer, Failure>
    where
        Reading: Future<Output = Result<Answer, Failure>>,
        Failure: From<CodexError>,
    {
        let held = if home.provider_account_id().is_some() {
            self.hold_credential_service(home).await?
        } else {
            self.hold_service_on_home(home).await?
        };
        read(Arc::clone(held.service())).await
    }

    /// A started service on `home`, an account's home or the person's own Codex folder its caller
    /// names, never resolved: the home's lasting service, or the folder's terminal or joined one,
    /// while it serves; else the transient service on the home of `home`'s kind, joined where one
    /// runs and otherwise made once the caller holds the home under that kind, which every caller
    /// of that kind shares while any holds it; a caller of another kind holds the home under its
    /// own. Fails as the service's start fails, and once the daemon is shutting down where it
    /// would take a transient service.
    pub(crate) async fn hold_service_on_home(
        &self,
        home: CodexServiceHome,
    ) -> Result<HeldServiceOnHome, CodexError> {
        self.hold_service(home, None, None, HomeHold::ServingFirst)
            .await
    }

    /// Holds a service for account commands, using the mounted sign-in only if Codex is
    /// installed solely in a distribution. A session never joins a service on that mount.
    pub(crate) async fn hold_credential_service(
        &self,
        home: CodexServiceHome,
    ) -> Result<HeldServiceOnHome, CodexError> {
        self.hold_service(home, None, None, HomeHold::Credentials)
            .await
    }

    /// Holds a private service in a pasted key's temporary folder. The key stays in memory.
    pub(crate) async fn hold_token_status_service(
        &self,
        folder: &Path,
        guest: Option<&Arc<GuestHome>>,
    ) -> Result<HeldServiceOnHome, CodexError> {
        let home = CodexServiceHome {
            kind: CodexHomeKind::TokenStatusRead,
            codex_home: guest.map_or_else(|| folder.to_owned(), |guest| guest.host_path(folder)),
        };
        let hold = TRANSIENT_HOLDS.acquire(home).await;
        let transient = self.transient_service(hold, guest.map(|guest| (guest, folder)), None)?;
        self.hold_transient(Arc::new(transient)).await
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

    /// A started service on `home` of the kind `hold` may take, as `hold_service_on_home` holds
    /// one; given the account `provider_account_id` the home was resolved for, its home is
    /// resolved again once the caller holds it, and a home it moved to is followed. Fails as the
    /// resolve and the start fail, and as an own folder cannot be emptied or made.
    pub(super) async fn hold_service(
        &self,
        mut home: CodexServiceHome,
        provider_account_id: Option<&ProviderAccountId>,
        guest: Option<&Arc<GuestHome>>,
        hold: HomeHold,
    ) -> Result<HeldServiceOnHome, CodexError> {
        let may_take_serving = matches!(hold, HomeHold::ServingFirst | HomeHold::Credentials);
        // The caller's place in line for the home, kept while it waits on.
        let mut waiting = None;
        loop {
            // Armed before the looks, so a transient shared after them still wakes the wait.
            let shared = self.transient_shared();
            let notified = shared.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if may_take_serving && let Some(service) = self.serving_service_on(&home.codex_home) {
                return self.hold_lasting(service).await;
            }
            if let Some(transient) = self.join_shared_transient(&home)
                && (hold == HomeHold::Credentials || !transient.service().uses_mounted_home())
            {
                if hold == HomeHold::Credentials
                    && let Some(guest) = &transient.service().dependencies().guest
                {
                    self.check_mounted_home(guest, &home).await?;
                }
                return self.hold_transient(transient).await;
            }
            let Some(home_hold) = take_home(&home, &mut waiting, notified).await else {
                continue;
            };
            if let Some(provider_account_id) = provider_account_id {
                // The account may have been removed or signed in another way while it waited.
                let resolved = self.resolve_home(provider_account_id, guest).await?;
                let has_moved = resolved != home;
                home = resolved;
                if has_moved {
                    continue;
                }
            }
            // A session may have started the lasting service while the caller waited.
            if may_take_serving && let Some(service) = self.serving_service_on(&home.codex_home) {
                drop(home_hold);
                return self.hold_lasting(service).await;
            }
            let is_own_folder = hold == HomeHold::OwnFolder;
            if is_own_folder {
                // Emptied first, since a service the daemon's stop ended left what it wrote.
                remake_own_folder(&home.codex_home).await?;
            }
            let mounted = if hold == HomeHold::Credentials {
                self.preferred_guest(None)
                    .await
                    .map_err(CodexError::Driver)?
            } else {
                None
            };
            let sqlite = if let Some(guest) = &mounted {
                self.check_mounted_home(guest, &home).await?;
                let sqlite = ReadFolder::create(
                    &self.dependencies.data_folder,
                    Some(guest),
                    &["codex", "credential-reads"],
                )
                .await
                .map_err(CodexError::Driver)?;
                Some(sqlite)
            } else {
                None
            };
            let transient = self.share_transient_service(
                home_hold,
                is_own_folder,
                mounted.as_ref().or(guest),
                sqlite,
            )?;
            return self.hold_transient(transient).await;
        }
    }

    async fn check_mounted_home(
        &self,
        guest: &GuestHome,
        home: &CodexServiceHome,
    ) -> Result<(), CodexError> {
        if let Some(account) = home.provider_account_id() {
            guest
                .check_account_home(&self.dependencies.spawner, &crate::DESCRIPTOR, account)
                .await
                .map_err(CodexError::Driver)?;
        }
        Ok(())
    }

    /// The home of `provider_account_id`'s account now. Fails as the home's resolve fails.
    pub(crate) async fn resolve_home(
        &self,
        provider_account_id: &ProviderAccountId,
        guest: Option<&Arc<GuestHome>>,
    ) -> Result<CodexServiceHome, CodexError> {
        let mut home = self
            .homes
            .codex_home_for(provider_account_id)
            .await
            .map_err(CodexError::Driver)?;
        if let Some(guest) = guest {
            let account = guest
                .account
                .as_ref()
                .expect("an account read resolves its local home");
            home.codex_home = guest.host_path(&account.local);
        }
        Ok(home)
    }

    /// Waits for a lasting service to start or reconnect and leaves it running after the read.
    /// Fails when the service cannot be started.
    pub(super) async fn hold_lasting(
        &self,
        service: Arc<CodexService>,
    ) -> Result<HeldServiceOnHome, CodexError> {
        service
            .ensure_started(self.dependencies.startup_timeout)
            .await?;
        Ok(HeldServiceOnHome::lasting(service))
    }

    // Holds `transient` once it is started, the start shared with every holder. Fails as the start
    // fails, a withdrawn one's among them, this hold then let go.
    async fn hold_transient(
        &self,
        transient: Arc<HeldTransientService>,
    ) -> Result<HeldServiceOnHome, CodexError> {
        self.start_shared_transient(&transient).await?;
        Ok(HeldServiceOnHome(HeldService::Transient(transient)))
    }
}

impl CodexService {
    /// A service in recovery or moving to another account cannot confirm this account's data.
    pub(crate) fn serves_account(&self, account: &ProviderAccountId) -> bool {
        self.is_serving()
            && !self.is_coming_back()
            && self.dependencies().switching.held_switch_on(self).is_none()
            && self.provider_account_id().as_ref() == Some(account)
    }
}

impl HeldServiceOnHome {
    /// Holds a lasting service without starting it, so a purge can check for a restart first.
    pub(super) fn lasting(service: Arc<CodexService>) -> Self {
        Self(HeldService::Lasting(service))
    }

    /// The service held.
    pub(crate) fn service(&self) -> &Arc<CodexService> {
        match &self.0 {
            HeldService::Lasting(service) => service,
            HeldService::Transient(transient) => transient.service(),
        }
    }

    /// Whether the service held is the home's transient one rather than its lasting one.
    pub(crate) fn is_transient(&self) -> bool {
        matches!(self.0, HeldService::Transient(_))
    }

    /// Lets the service go and answers once a transient one has stopped and the registry forgot
    /// it: at once where this was its last holder, else once every other holder let it go too; a
    /// lasting one runs on. The daemon's stop, which stops a transient one itself, ends the wait.
    pub(crate) async fn release(self) {
        match self.0 {
            HeldService::Lasting(_) => {}
            HeldService::Transient(transient) => HeldTransientService::release(transient).await,
        }
    }
}

// Empties and makes `folder`, a folder of the daemon's own a transient service runs in. Fails as
// it cannot be removed or made.
async fn remake_own_folder(folder: &Path) -> Result<(), CodexError> {
    let remade = async {
        tokio::fs::remove_dir_all(folder).await.none_if_missing()?;
        tokio::fs::create_dir_all(folder).await
    };
    remade.await.map_err(|error| CodexError::Transport {
        detail: "The empty Codex folder a read runs in could not be made.".to_owned(),
        cause: Some(Box::new(error)),
    })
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
