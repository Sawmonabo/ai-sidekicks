//! Native and guest service registration, including the account directories bound at selection.

use std::collections::hash_map::Entry;
use std::path::PathBuf;
use std::sync::Arc;

use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_platforms::{PathRules, create_missing_private_folders, create_private_run_folder};
use sidekicks_provider::account::read_folder::ReadFolderSelection;
use sidekicks_provider::driver::ProviderAccountFolders;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::wsl::GuestHome;
use sidekicks_std::file::run_on_blocking_thread;

use super::retire::HomeLookup;
use super::transient::withdrawn_refusal;
use super::{
    CodexServiceRegistry, home_config_overrides, home_socket_path, own_service_kind, switching_home,
};
use crate::service::home::{CodexConversationHome, CodexHomeKind, CodexServiceHome};
use crate::service::process::LaunchFolders;
use crate::service::supervisor::{CodexService, CodexServiceDependencies, CodexServiceSocket};
use crate::session::errors::CodexError;

impl CodexServiceRegistry {
    /// The service of `provider_account_id`'s home, made but not started when it is the home's
    /// first use. Fails as the home's resolve does.
    pub(crate) async fn service_for(
        &self,
        provider_account_id: &ProviderAccountId,
    ) -> Result<Arc<CodexService>, DriverError> {
        let lookup = self.lock().begin_lookup(provider_account_id)?;
        let (home, folders) = self.resolve_home(provider_account_id, None).await?;
        self.service_on_home(home, Some(lookup), Some(&folders))
            .map_err(DriverError::from)
    }

    /// Selects the switching service under [`super::CODEX_SWITCHING_HOME_FOLDER`].
    /// Its first use creates the folder and leaves the service stopped. Fails if creation fails.
    pub(super) async fn switching_service(
        &self,
        account: Option<&ProviderAccountId>,
    ) -> Result<Arc<CodexService>, DriverError> {
        let lookup = account.map(|id| self.lock().begin_lookup(id)).transpose()?;
        self.switching_service_on(lookup, None).await
    }

    /// Keep the first directory open across payer changes, reconnects and restarts.
    /// Reusing a service must never select a replacement under the same name.
    pub(super) async fn switching_service_on(
        &self,
        lookup: Option<HomeLookup<'_>>,
        guest: Option<Arc<GuestHome>>,
    ) -> Result<Arc<CodexService>, DriverError> {
        let data = self.data_folder().to_owned();
        let folder = switching_home(guest.as_ref().map_or(&data, |guest| &guest.data));
        let codex_home = guest.as_ref().map_or_else(
            || folder.clone(),
            |guest| guest.host_path(PathRules::NATIVE.posix_form(&folder).as_ref()),
        );
        let existing = {
            let services = self.lock();
            services.check_lookup(lookup.as_ref(), &codex_home)?;
            services.by_home.get(&codex_home).cloned()
        };
        if let Some(existing) = existing {
            if existing.home().kind != CodexHomeKind::Switching {
                return Err(withdrawn_refusal().into());
            }
            check_service_place(&existing, guest.as_ref())?;
            return Ok(existing);
        }
        let location = guest.clone();
        let target = run_on_blocking_thread(move || {
            if location.is_some() {
                std::fs::create_dir_all(&codex_home)?;
            } else {
                create_missing_private_folders(&codex_home)?;
            }
            let target = ReadFolderSelection::open_existing(&data, location.as_deref(), folder)?;
            if location.is_none() {
                // Restore native owner-only access only after rejecting links and mounts.
                create_private_run_folder(target.host_path())?;
                target.verify_entry()?;
            }
            Ok(target)
        })
        .await
        .map_err(|error| DriverError::Internal(Box::new(error)))?;
        let socket = home_socket_path(target.path());
        let (socket, dependencies) = match guest {
            Some(guest) => (
                PathBuf::from(PathRules::NATIVE.posix_form(&socket)),
                self.distribution_dependencies(guest, target.path().to_owned(), None),
            ),
            None => (socket, Arc::clone(&self.dependencies)),
        };
        let service = self.register_home(
            CodexServiceHome {
                codex_home: target.host_path().to_owned(),
                kind: CodexHomeKind::Switching,
            },
            lookup.as_ref(),
            Some(LaunchFolders::Switching(target.clone())),
            socket,
            dependencies,
        )?;
        // A concurrent first use may have registered its own directory handle.
        // Recheck our original selection before accepting the winner.
        target
            .verify()
            .await
            .map_err(|error| DriverError::Internal(Box::new(error)))?;
        let services = self.lock();
        services.check_lookup(lookup.as_ref(), target.host_path())?;
        if !services
            .by_home
            .get(target.host_path())
            .is_some_and(|live| Arc::ptr_eq(live, &service))
        {
            return Err(withdrawn_refusal().into());
        }
        Ok(service)
    }

    /// The switching service while it serves, never made or started here; `None` while it does
    /// not.
    pub(crate) fn serving_switching_service(
        &self,
        guest: Option<&GuestHome>,
    ) -> Option<Arc<CodexService>> {
        let data = guest.map_or_else(
            || self.dependencies.data_folder.clone(),
            |guest| guest.host_path(&guest.data),
        );
        self.serving_service_on(&switching_home(&data))
    }

    /// The service of the home that holds a conversation of `provider_account_id`'s, as `home`
    /// says: the switching service, or the account's own. Fails as that service's
    /// [`Self::switching_service`] or [`Self::service_for`] does.
    pub(crate) async fn service_for_conversation(
        &self,
        provider_account_id: &ProviderAccountId,
        home: CodexConversationHome,
    ) -> Result<Arc<CodexService>, DriverError> {
        match home {
            CodexConversationHome::Account => self.service_for(provider_account_id).await,
            CodexConversationHome::Switching => {
                self.switching_service(Some(provider_account_id)).await
            }
        }
    }

    // The service registered on `home`, made when none is: the terminal service on the person's
    // own folder, the daemon's own lasting one on an account's home or the switching home.
    pub(super) fn service_on_home(
        &self,
        home: CodexServiceHome,
        lookup: Option<HomeLookup<'_>>,
        folders: Option<&ProviderAccountFolders>,
    ) -> Result<Arc<CodexService>, CodexError> {
        let socket = home_socket_path(&home.codex_home);
        self.register_home(
            home,
            lookup.as_ref(),
            folders.map(|folders| LaunchFolders::account(folders, None)),
            socket,
            Arc::clone(&self.dependencies),
        )
    }

    /// Bind a new service before publishing it. A concurrent selection can share it only
    /// if the home and both original directory entries still agree.
    pub(super) fn register_home(
        &self,
        home: CodexServiceHome,
        lookup: Option<&HomeLookup<'_>>,
        folders: Option<LaunchFolders>,
        home_socket: PathBuf,
        dependencies: Arc<CodexServiceDependencies>,
    ) -> Result<Arc<CodexService>, CodexError> {
        let kind = own_service_kind(&home.kind);
        let config_overrides =
            if dependencies.guest.is_some() && home.provider_account_id().is_some() {
                home_config_overrides(&CodexHomeKind::Switching)
            } else {
                home_config_overrides(&home.kind)
            };
        let mut services = self.lock();
        services.check_lookup(lookup, &home.codex_home)?;
        let slot = services.by_home.entry(home.codex_home.clone());
        let service = match &slot {
            Entry::Occupied(registered) if registered.get().home() == &home => {
                if folders.is_some() {
                    check_service_place(registered.get(), dependencies.guest.as_ref())?;
                }
                Arc::clone(registered.get())
            }
            Entry::Occupied(_) => return Err(withdrawn_refusal()),
            Entry::Vacant(_) => CodexService::new(
                home,
                CodexServiceSocket {
                    path: home_socket.clone(),
                    home_socket,
                },
                kind,
                dependencies,
                config_overrides,
            ),
        };
        if service.home().provider_account_id().is_some() {
            let Some(LaunchFolders::Account(account, None)) = folders else {
                return Err(withdrawn_refusal());
            };
            service.bind_account_folders(&account, None)?;
        } else if service.home().kind == CodexHomeKind::Switching
            && matches!(&slot, Entry::Vacant(_))
        {
            let Some(selected @ LaunchFolders::Switching(_)) = folders else {
                return Err(withdrawn_refusal());
            };
            service.bind_folders(selected)?;
        }
        if let Entry::Vacant(slot) = slot {
            slot.insert(Arc::clone(&service));
        }
        Ok(service)
    }
}

// An existing service must use the caller's disk. A running-only selection
// can share a live service but cannot start its active launcher.
fn check_service_place(
    service: &CodexService,
    guest: Option<&Arc<GuestHome>>,
) -> Result<(), CodexError> {
    if service.dependencies().guest.is_some() != guest.is_some()
        || (!service.may_start_for(guest)? && !service.is_serving())
    {
        return Err(withdrawn_refusal());
    }
    Ok(())
}
