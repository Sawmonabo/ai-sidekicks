//! Distributions have independent sockets and local configuration. The daemon keys them by
//! their Windows path so equal paths in two distributions cannot share a service.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use sidekicks_contracts::place::{Place, WslPlace};
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_platforms::PathRules;
use sidekicks_provider::account::credential_home::home_path;
use sidekicks_provider::account::credential_home::marks::removed_home;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::wsl::{GuestHome, account_guest};

use super::account_home_read::{HeldServiceOnHome, HomeHold};
use super::{CodexServiceRegistry, home_config_overrides, home_socket_path, switching_home};
use crate::service::home::{
    CODEX_PERSONAL_HOME_FOLDER_NAME, CodexConversationHome, CodexHomeKind, CodexServiceHome,
    CodexServiceKind,
};
use crate::service::program::CodexGuestProgram;
use crate::service::supervisor::{CodexService, CodexServiceDependencies, CodexServiceSocket};
use crate::session::errors::CodexError;
use crate::shells::CodexShellKind;

impl CodexServiceRegistry {
    /// The user's own configuration and command search path in a distribution.
    /// Fails when the distribution cannot supply its login environment.
    pub(crate) async fn personal_guest(
        &self,
        place: &WslPlace,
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
    /// Fails if the mark, distribution or service cannot be reached.
    pub(crate) async fn purge_service(
        &self,
        place: Option<&Place>,
        account: &ProviderAccountId,
        home: CodexConversationHome,
    ) -> Result<HeldServiceOnHome, DriverError> {
        let removed = removed_home(self.data_folder(), account, &crate::DESCRIPTOR)
            .await
            .map_err(|error| DriverError::Internal(Box::new(error)))?;
        let guest = self
            .account_guest(
                place,
                (removed.is_none() && home == CodexConversationHome::Account).then_some(account),
            )
            .await?;
        if let Some(original) = removed {
            let folders = sidekicks_provider::account::resolver::credential_home_folders(
                Some(&crate::DESCRIPTOR),
                &original,
            );
            folders
                .verify()
                .await
                .map_err(|error| DriverError::Internal(Box::new(error)))?;
            let data = guest.as_ref().map_or_else(
                || self.data_folder().to_owned(),
                |guest| guest.host_path(&guest.data),
            );
            let codex_home = match home {
                CodexConversationHome::Account => home_path(&data, account),
                CodexConversationHome::Switching => switching_home(&data),
            };
            let home = CodexServiceHome {
                codex_home,
                kind: CodexHomeKind::RemovedAccount,
            };
            return Ok(self
                .hold_service(home, None, guest.as_ref(), HomeHold::ServingFirst)
                .await?);
        }
        let service = self.conversation_service(account, home, guest).await?;
        Ok(HeldServiceOnHome::lasting(service))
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
        let (linux_home, kind) = match home {
            CodexConversationHome::Account => (
                guest
                    .account
                    .as_ref()
                    .expect("a session has an account")
                    .local
                    .clone(),
                self.homes.codex_home_for(account).await?.kind,
            ),
            CodexConversationHome::Switching => (
                PathBuf::from(PathRules::NATIVE.posix_form(&switching_home(&guest.data))),
                CodexHomeKind::Switching,
            ),
        };
        let codex_home = guest.host_path(&linux_home);
        {
            let services = self.lock();
            services.check_lookup(Some(&lookup), &codex_home)?;
            if let Some(existing) = services.by_home.get(&codex_home) {
                return Ok(Arc::clone(existing));
            }
        }
        if matches!(kind, CodexHomeKind::Switching) {
            tokio::fs::create_dir_all(&codex_home)
                .await
                .map_err(|error| DriverError::Internal(Box::new(error)))?;
        }
        let socket = PathBuf::from(PathRules::NATIVE.posix_form(&home_socket_path(&linux_home)));
        let dependencies = self.distribution_dependencies(guest, linux_home, None);
        let mut services = self.lock();
        services.check_lookup(Some(&lookup), &codex_home)?;
        Ok(Arc::clone(
            services
                .by_home
                .entry(codex_home.clone())
                .or_insert_with(|| {
                    CodexService::new(
                        CodexServiceHome { codex_home, kind },
                        CodexServiceSocket {
                            path: socket.clone(),
                            home_socket: socket,
                        },
                        CodexServiceKind::Account,
                        dependencies,
                        home_config_overrides(&CodexHomeKind::Switching),
                    )
                }),
        ))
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
            personal_home: guest.host_path(&personal),
            session_shell_kind: Arc::new(|| CodexShellKind::Sh),
            program: self
                .dependencies
                .guest_program(&guest, codex_home, sqlite_home),
            guest: Some(guest),
            switching: Arc::new(self.dependencies.switching.in_distribution()),
            ..(*self.dependencies).clone()
        })
    }
}

impl CodexServiceDependencies {
    /// Resolves a build in the distribution with the home and database of this operation.
    pub(super) fn guest_program(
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
    PathRules::Posix
        .environment_value(&guest.environment, "CODEX_HOME")
        .filter(|path| !path.is_empty())
        .map_or_else(
            || {
                PathBuf::from(
                    PathRules::NATIVE
                        .posix_form(&guest.user_home.join(CODEX_PERSONAL_HOME_FOLDER_NAME)),
                )
            },
            PathBuf::from,
        )
}
