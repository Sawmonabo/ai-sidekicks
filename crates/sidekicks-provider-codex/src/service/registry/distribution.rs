//! Distributions have independent sockets and local configuration. The daemon keys them by
//! their Windows path so equal paths in two distributions cannot share a service.

use std::path::PathBuf;
use std::sync::Arc;

use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_platforms::PathRules;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::wsl::GuestHome;

use super::transient::TRANSIENT_HOLDS;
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
    /// The personal configuration and command search path for an MCP project in a distribution.
    pub(crate) async fn mcp_home(
        &self,
        place: &sidekicks_contracts::place::WslPlace,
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

    /// Reads the personal configuration in the same place as the process loading that entry.
    pub(crate) async fn read_personal_config<T, F>(
        &self,
        guest: Option<&Arc<GuestHome>>,
        read: impl FnOnce(Arc<CodexService>) -> F,
    ) -> Result<T, CodexError>
    where
        F: Future<Output = Result<T, CodexError>>,
    {
        match guest {
            Some(guest) => self.read_in_distribution(guest, None, read).await,
            None => {
                self.read_on_personal_folder(
                    super::personal_folder::read::PersonalFolderRead::Config,
                    read,
                )
                .await
            }
        }
    }

    /// The daemon's data folder used for mapping its child files into a guest.
    pub(crate) fn data_folder(&self) -> &std::path::Path {
        &self.dependencies.data_folder
    }

    /// The service holding a resting session, even after its worktree has been removed.
    pub(crate) async fn session_service(
        &self,
        session_id: SessionId,
        account: &ProviderAccountId,
        home: CodexConversationHome,
    ) -> Result<Arc<CodexService>, DriverError> {
        let dependencies = &self.dependencies;
        let guest = sidekicks_provider::wsl::session_guest(
            &dependencies.spawner,
            &dependencies.pool,
            &dependencies.command_search,
            &crate::DESCRIPTOR,
            session_id,
            account,
        )
        .await?;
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
        if let Some(existing) = self.lock().by_home.get(&codex_home) {
            return Ok(Arc::clone(existing));
        }
        if matches!(kind, CodexHomeKind::Switching) {
            tokio::fs::create_dir_all(&codex_home)
                .await
                .map_err(|error| DriverError::Internal(Box::new(error)))?;
        }
        let socket = PathBuf::from(PathRules::NATIVE.posix_form(&home_socket_path(&linux_home)));
        let dependencies = self.distribution_dependencies(guest, linux_home, None);
        let mut services = self.lock();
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
            program: Arc::new(CodexGuestProgram {
                guest: Arc::clone(&guest),
                codex_home,
                sqlite_home,
                spawner: self.dependencies.spawner.clone(),
                reserved_names: Arc::clone(&self.dependencies.reserved_names),
                command_search: Arc::clone(&self.dependencies.command_search),
            }),
            guest: Some(guest),
            switching: Arc::new(self.dependencies.switching.in_distribution()),
            ..(*self.dependencies).clone()
        })
    }

    /// Reads the distribution's account settings or, with no account, the user's own settings.
    /// The temporary service ends with the read, including cancellation.
    pub(crate) async fn read_in_distribution<T, E, F>(
        &self,
        guest: &Arc<GuestHome>,
        account: Option<&ProviderAccountId>,
        read: impl FnOnce(Arc<CodexService>) -> F,
    ) -> Result<T, E>
    where
        F: Future<Output = Result<T, E>>,
        E: From<CodexError>,
    {
        let (linux_home, kind) = match account {
            Some(account) => (
                guest
                    .account
                    .as_ref()
                    .expect("the account's local home was resolved")
                    .local
                    .clone(),
                self.homes
                    .codex_home_for(account)
                    .await
                    .map_err(CodexError::Driver)?
                    .kind,
            ),
            None => {
                let folder = personal_folder(guest);
                for data in [&guest.data, &guest.mounted_data] {
                    super::personal_folder::check_personal_folder(data, &folder)
                        .map_err(CodexError::Driver)?;
                }
                (folder, CodexHomeKind::PersonalFolder)
            }
        };
        let codex_home = guest.host_path(&linux_home);
        if let Some(service) = self.serving_service_on(&codex_home) {
            service
                .ensure_started(self.dependencies.startup_timeout)
                .await?;
            return read(service).await;
        }
        let hold = TRANSIENT_HOLDS
            .acquire(CodexServiceHome { codex_home, kind })
            .await;
        let transient = self.transient_service(hold, Some((guest, &linux_home)), None)?;
        self.start_transient(transient.service()).await?;
        read(Arc::clone(transient.service())).await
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
