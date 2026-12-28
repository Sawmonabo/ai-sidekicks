//! Distributions have independent sockets and local configuration. The daemon keys them by
//! their Windows path so equal paths in two distributions cannot share a service.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use sidekicks_contracts::place::{Place, WslPlace};
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::provider::driver::runtime_binding::RuntimeBindingId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_platforms::PathRules;
use sidekicks_platforms::wsl::LaunchPolicy;
use sidekicks_provider::account::credential_home::marks::removed_home;
use sidekicks_provider::driver::contract::SessionLaunch;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::session_control::SessionAccountPin;
use sidekicks_provider::runtime_binding::store::{RuntimeBindingStoreError, read_binding};
use sidekicks_provider::wsl::{GuestHome, GuestTarget, account_guest};
use sidekicks_store::database::connection::read_pool::ReadLength;
use tokio_util::sync::CancellationToken;

use super::account_home_read::HeldServiceOnHome;
use super::transient::withdrawn_refusal;
use super::{CodexHomeResolver, CodexServiceRegistry, home_socket_path};
use crate::config_read::roles::{RoleHome, RoleSelection};
use crate::service::home::{
    CodexConversationHome, CodexHomeKind, CodexServiceHome, PersonalHome, personal_home,
};
use crate::service::process::LaunchFolders;
use crate::service::program::CodexGuestProgram;
use crate::service::supervisor::{CodexService, CodexServiceDependencies};
use crate::session::errors::CodexError;
use crate::shells::CodexShellKind;
use crate::transport::connection::CodexAppServerConnection;

/// A switching service may now use a different account. Keep the original payer's
/// admission until the delete can be queued on the service that unloaded the thread.
pub(crate) struct PurgeSelection {
    account: ProviderAccountId,
    homes: Arc<dyn CodexHomeResolver>,
    folders: LaunchFolders,
    // A live switching service may have been selected with a different login.
    // Check this delete's target in the guest independently of that login.
    switching_guest: Option<Arc<GuestHome>>,
    service: Arc<CodexService>,
    payer: Arc<CancellationToken>,
}

impl PurgeSelection {
    /// Either a release of the original payer or a stop of this service cancels dispatch.
    pub(crate) fn guards(&self) -> [&CancellationToken; 2] {
        [
            &self.payer,
            &self.service.dependencies().switching.withdrawing,
        ]
    }

    /// Recheck registration after waiting for the writer. A removal can hide the row
    /// before its service withdrawal starts. Never follow a replacement connection.
    pub(crate) async fn verify(
        &self,
        connection: &CodexAppServerConnection,
    ) -> Result<(), CodexError> {
        self.verify_home().await?;
        if !std::ptr::eq(self.service.connection()?.as_ref(), connection) {
            return Err(CodexError::Transport {
                detail: "The Codex service changed during deletion.".to_owned(),
                cause: None,
            });
        }
        Ok(())
    }

    async fn verify_home(&self) -> Result<(), CodexError> {
        if let LaunchFolders::Account(original, _) = &self.folders {
            let (current, _) = self
                .homes
                .codex_home_for(&self.account)
                .await
                .map_err(CodexError::Driver)?;
            if &current != original.as_ref() {
                return Err(withdrawn_refusal());
            }
        }
        if self.service.home().provider_account_id().is_none() {
            self.folders
                .verify()
                .await
                .map_err(|error| CodexError::Driver(DriverError::Internal(Box::new(error))))?;
            if self.service.home().kind == CodexHomeKind::RemovedAccount {
                return Ok(());
            }
            if let Some(guest) = &self.switching_guest {
                guest
                    .check_running_account_home(
                        &self.service.dependencies().spawner,
                        &crate::DESCRIPTOR,
                        &self.account,
                    )
                    .await
                    .map_err(CodexError::Driver)?;
            }
        }
        self.service
            .verify_launch_folders(LaunchPolicy::RunningOnly)
            .await?;
        Ok(())
    }
}

impl CodexServiceRegistry {
    /// The user's own configuration and command search path in a distribution.
    /// Fails when the distribution cannot supply its login environment.
    pub(crate) async fn personal_guest<'a>(
        &self,
        place: impl Into<GuestTarget<'a>>,
    ) -> Result<Arc<GuestHome>, CodexError> {
        sidekicks_provider::wsl::prepare_home(
            &self.dependencies.spawner,
            place,
            &crate::DESCRIPTOR,
            None,
        )
        .await
        .map(Arc::new)
        .map_err(|error| CodexError::Transport {
            detail: "The distribution's Codex configuration could not be reached.".to_owned(),
            cause: Some(Box::new(error)),
        })
    }

    /// Resolve the proposing run's own conversation, even if the current lead moved.
    /// The switching service keeps a separate home across payer changes.
    pub(crate) async fn role_home(
        &self,
        session: SessionId,
        account: &ProviderAccountId,
        writer: &RuntimeBindingId,
    ) -> Result<Option<RoleSelection>, DriverError> {
        let services = &self.dependencies;
        let id = writer.clone();
        let binding = services
            .pool
            .read(ReadLength::Short, move |reader| {
                read_binding(reader, &id).map_err(RuntimeBindingStoreError::from)
            })
            .await
            .map_err(crate::lifecycle::internal)?
            .filter(|binding| binding.provider_name == crate::DESCRIPTOR.provider_id())
            .ok_or_else(withdrawn_refusal)?;
        let home = CodexConversationHome::checked(&binding.runtime_metadata)?;
        if home == CodexConversationHome::Account
            && binding.spawn_config.provider_account_id != *account
        {
            return Err(withdrawn_refusal().into());
        }
        let launch = SessionLaunch {
            is_fresh: false,
            session_id: session,
            provider_account_id: account.clone(),
            account_pin: SessionAccountPin::for_binding(
                binding.spawn_config.is_account_pinned.then_some(account),
            ),
            runtime_metadata: Some(binding.runtime_metadata),
        };
        let (service, place) = self.session_service_read(&launch, None).await?;
        let registered = services
            .account_registry
            .require_port()
            .map_err(crate::lifecycle::internal)?
            .read(account.clone())
            .await
            .map_err(crate::lifecycle::internal)?;
        if registered.provider != crate::DESCRIPTOR.provider_id() {
            return Err(DriverError::Internal(
                "The planning account changed.".into(),
            ));
        }
        let live = service.as_ref().filter(|service| service.is_serving());
        let mut guest = None;
        let mut destination = None;
        if let Some(service) = live {
            service.check_selected_home()?;
            if let Some(selected) = service.dependencies().guest.as_ref() {
                let (personal, identity) = service.guest_settings_selection()?;
                guest = Some((Arc::clone(selected), personal));
                destination = Some(identity);
            } else {
                service
                    .verify_launch_folders(LaunchPolicy::RunningOnly)
                    .await?;
            }
        }
        let source = match home {
            CodexConversationHome::Switching => RoleHome::Switching(destination),
            CodexConversationHome::Account => {
                let identity = if let Some(place) = &place {
                    let Some(folder) = registered.distribution_homes.selection(place) else {
                        return Ok(None);
                    };
                    folder.identity()
                } else {
                    registered
                        .credential_home
                        .identity()
                        .map_err(crate::lifecycle::internal)?
                        .configuration()
                };
                if destination.is_some_and(|expected| expected != identity) {
                    return Err(withdrawn_refusal().into());
                }
                RoleHome::Account(account.clone(), identity)
            }
        };
        Ok(Some(RoleSelection {
            place,
            source,
            guest,
        }))
    }

    /// Returns the distribution environment of the scan holding this personal conversation.
    /// A direct copy without the scan resolves its environment independently.
    pub(crate) fn import_guest(&self, file: &Path) -> Option<Arc<GuestHome>> {
        let services = self.lock();
        services
            .by_home
            .values()
            .chain(&services.transient)
            .chain(&services.replaced)
            .find(|service| {
                service.home().kind == CodexHomeKind::PersonalFolder
                    && file.starts_with(&service.home().codex_home)
            })
            .and_then(|service| service.dependencies().guest.clone())
    }

    /// Installed copies whose own conversations an import can list. A distribution lookup
    /// failure reaches the caller so its conversations are never silently skipped.
    pub(crate) async fn import_places(&self) -> Result<Vec<Option<WslPlace>>, DriverError> {
        sidekicks_provider::installation::import_places(
            &self.dependencies.spawner,
            &self.dependencies.pool,
            &crate::DESCRIPTOR.provider_id(),
        )
        .await
    }

    /// Resolves an account or the command alone in a given place.
    /// Fails if the selected place cannot be reached.
    pub(crate) async fn account_guest(
        &self,
        place: Option<&Place>,
        account: Option<&ProviderAccountId>,
    ) -> Result<Option<Arc<GuestHome>>, DriverError> {
        let dependencies = &self.dependencies;
        match place {
            Some(Place::Windows(_)) | None => Ok(None),
            Some(Place::Wsl(place)) => account_guest(
                &dependencies.spawner,
                &dependencies.command_search,
                &crate::DESCRIPTOR,
                place,
                account.map(|id| (id, dependencies.account_registry.as_ref())),
            )
            .await
            .map(Some),
        }
    }

    /// A purge on a removed account opens the kept home on a short-lived service with
    /// in-memory credentials. It never loads the old sign-in or makes a new account home.
    /// Without a removal mark, even a switching conversation needs a registered payer.
    /// Fails if the payer, distribution or service cannot be verified.
    pub(crate) async fn purge_service(
        &self,
        place: Option<&Place>,
        account: &ProviderAccountId,
        home: CodexConversationHome,
    ) -> Result<(HeldServiceOnHome, PurgeSelection), DriverError> {
        let removed = removed_home(self.data_folder(), account, &crate::DESCRIPTOR)
            .await
            .map_err(|error| DriverError::Internal(Box::new(error)))?;
        if removed.is_some() {
            self.retry_account_withdrawal(account).await?;
        }
        let lookup = self.lock().begin_lookup(account)?;
        let mut switching_guest = None;
        let (held, folders) = if let Some(original) = removed {
            let guest = self.account_guest(place, None).await?;
            self.hold_removed_home(original, home, guest, &lookup)
                .await?
        } else {
            // Only an account's own service binds that account's folders at registration.
            let (service, folders) = match home {
                CodexConversationHome::Switching => {
                    let (payer, _) = self.homes.codex_home_for(account).await?;
                    let mut guest = self.account_guest(place, None).await?;
                    let service = self
                        .conversation_service(account, home, guest.clone())
                        .await?;
                    let Some(LaunchFolders::Switching(target)) =
                        service.launch_check().map(|check| check.folders)
                    else {
                        return Err(withdrawn_refusal().into());
                    };
                    if let Some(guest) = guest.as_mut() {
                        Arc::make_mut(guest)
                            .retain_conversation_home(&target, None)
                            .map_err(|error| DriverError::Internal(Box::new(error)))?;
                    }
                    switching_guest = guest;
                    (service, LaunchFolders::registered(payer))
                }
                CodexConversationHome::Account => {
                    let guest = self.account_guest(place, Some(account)).await?;
                    let service = self.conversation_service(account, home, guest).await?;
                    let check = service.launch_check().ok_or_else(withdrawn_refusal)?;
                    (service, check.folders)
                }
            };
            self.lock()
                .check_lookup(Some(&lookup), &service.home().codex_home)?;
            (HeldServiceOnHome::lasting(self, service), folders)
        };
        let selected = PurgeSelection {
            account: account.clone(),
            homes: Arc::clone(&self.homes),
            folders,
            switching_guest,
            payer: lookup.identity,
            service: Arc::clone(held.service()),
        };
        if selected.service.home().kind == CodexHomeKind::Switching {
            selected.verify_home().await?;
        }
        Ok((held, selected))
    }

    /// The daemon's data folder used for mapping its child files into a guest.
    pub(crate) fn data_folder(&self) -> &Path {
        &self.dependencies.data_folder
    }

    /// Resolves the account where the session runs, including when its worktree is gone.
    /// Fails if the session's place or account home cannot be read.
    pub(crate) async fn session_guest(
        &self,
        session_id: SessionId,
        account: &ProviderAccountId,
    ) -> Result<Option<Arc<GuestHome>>, DriverError> {
        let dependencies = &self.dependencies;
        sidekicks_provider::wsl::session_guest(
            &dependencies.spawner,
            &dependencies.pool,
            &dependencies.command_search,
            &crate::DESCRIPTOR,
            session_id,
            (account, &dependencies.account_registry),
        )
        .await
    }

    /// The service holding a resting session, even after its worktree has been removed.
    /// Fails when the place or the account cannot be resolved.
    pub(crate) async fn session_service(
        &self,
        session_id: SessionId,
        account: &ProviderAccountId,
        home: CodexConversationHome,
    ) -> Result<Arc<CodexService>, DriverError> {
        let guest = self.session_guest(session_id, account).await?;
        self.conversation_service(account, home, guest).await
    }

    /// A service owned by the distribution server ends with its client. Only a native
    /// conversation can have a surviving service to rejoin.
    pub(crate) async fn can_rejoin(&self, session_id: SessionId) -> Result<bool, DriverError> {
        Ok(sidekicks_provider::wsl::session_distribution(
            &self.dependencies.spawner,
            &self.dependencies.pool,
            session_id,
        )
        .await?
        .is_none())
    }

    /// Selects the service that owns a session's conversation in its original place.
    pub(crate) async fn conversation_service(
        &self,
        account: &ProviderAccountId,
        home: CodexConversationHome,
        guest: Option<Arc<GuestHome>>,
    ) -> Result<Arc<CodexService>, DriverError> {
        match guest {
            Some(guest) => self.distribution_service(account, home, guest).await,
            None => self.service_for_conversation(account, home).await,
        }
    }

    /// Opens a service on a distribution's disk. All launches on that service use the same
    /// distribution and receive the daemon's account over the private control socket.
    pub(crate) async fn distribution_service(
        &self,
        account: &ProviderAccountId,
        home: CodexConversationHome,
        guest: Arc<GuestHome>,
    ) -> Result<Arc<CodexService>, DriverError> {
        let lookup = self.lock().begin_lookup(account)?;
        if home == CodexConversationHome::Switching {
            return self.switching_service_on(Some(lookup), Some(guest)).await;
        }
        let linux_home = guest
            .account
            .as_ref()
            .expect("a session has an account")
            .local
            .clone();
        let (folders, kind) = self.homes.codex_home_for(account).await?;
        let codex_home = guest.host_path(&linux_home);
        let socket = PathBuf::from(PathRules::NATIVE.posix_form(&home_socket_path(&linux_home)));
        let dependencies = self.distribution_dependencies(guest, linux_home, None);
        self.register_home(
            CodexServiceHome { codex_home, kind },
            Some(&lookup),
            Some(LaunchFolders::registered(folders)),
            socket,
            dependencies,
        )
        .map_err(DriverError::from)
    }

    /// The distribution's resolver and settings, sharing the driver's account refresh locks.
    pub(crate) fn distribution_dependencies(
        &self,
        guest: Arc<GuestHome>,
        codex_home: PathBuf,
        sqlite_home: Option<PathBuf>,
    ) -> Arc<CodexServiceDependencies> {
        let personal = personal_folder(&guest);
        Arc::new(CodexServiceDependencies {
            personal_home: PersonalHome::Selected(guest.host_path(&personal)),
            session_shell_kind: Arc::new(|| CodexShellKind::Sh),
            program: self
                .dependencies
                .guest_program(&guest, codex_home, sqlite_home),
            guest: Some(guest),
            ..(*self.dependencies).clone()
        })
    }
}

impl CodexServiceDependencies {
    /// Resolves a build in the distribution with the home and database of this operation.
    pub(in crate::service) fn guest_program(
        &self,
        guest: &Arc<GuestHome>,
        codex_home: PathBuf,
        sqlite_home: Option<PathBuf>,
    ) -> Arc<CodexGuestProgram> {
        Arc::new(CodexGuestProgram {
            guest: Arc::clone(guest),
            codex_home,
            sqlite_home,
            spawner: self.spawner.clone(),
            reserved_names: Arc::clone(&self.reserved_names),
            command_search: Arc::clone(&self.command_search),
        })
    }
}

/// The personal folder, with the login shell's override in the distribution's spelling.
pub(crate) fn personal_folder(guest: &GuestHome) -> PathBuf {
    personal_home(&guest.environment, &guest.user_home, PathRules::Posix).0
}
