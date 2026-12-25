//! Short-lived Codex services that never enter the registry or use an account's home.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use sidekicks_platforms::PathRules;
use sidekicks_provider::account::read_folder::ReadFolder;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::spawn_environment::remove_environment_names;
use sidekicks_provider::spawned_version::ResolvedProviderExecutable;
use sidekicks_provider::wsl::GuestHome;

use super::{
    CODEX_MCP_SIGN_IN_FOLDER, CodexServiceRegistry, capability_read_home, home_config_overrides,
    home_socket_path, own_socket_path, remove_capability_read_home,
};
use crate::service::home::{CodexHomeKind, CodexServiceHome, CodexServiceKind};
use crate::service::supervisor::{
    CodexProgramResolver, CodexService, CodexServiceDependencies, CodexServiceSocket,
};

impl CodexServiceRegistry {
    /// Makes an empty scratch home on the preferred installation's disk. The caller stops
    /// this service and removes the home even on failure. Fails if the home cannot be prepared.
    pub(crate) async fn capability_read_service(&self) -> Result<Arc<CodexService>, DriverError> {
        let guest = sidekicks_provider::account::command::passive_guest(
            &self.dependencies.spawner,
            &self.dependencies.pool,
            &self.dependencies.command_search,
            &crate::DESCRIPTOR,
            None,
            None,
        )
        .await?;
        let data = guest.as_ref().map_or_else(
            || self.dependencies.data_folder.clone(),
            |guest| guest.host_path(&guest.data),
        );
        let codex_home = capability_read_home(&data);
        remove_capability_read_home(&codex_home).await?;
        tokio::fs::create_dir_all(&codex_home)
            .await
            .map_err(|error| DriverError::Internal(Box::new(error)))?;
        self.service_on_own_folder(codex_home, CodexHomeKind::CapabilityRead, guest, None)
    }

    /// Starts no process until the caller requests a login. On WSL, keep the private
    /// sign-in folder on Windows and the socket and SQLite database on Linux.
    /// Fails if the mount or database directory cannot be prepared.
    pub(crate) async fn mcp_sign_in_service(
        &self,
        codex_home: PathBuf,
        guest: Option<Arc<GuestHome>>,
    ) -> Result<(Arc<CodexService>, Option<ReadFolder>), DriverError> {
        let sqlite = match guest.as_deref() {
            Some(guest) => Some(
                ReadFolder::create(
                    self.data_folder(),
                    Some(guest),
                    &[crate::DESCRIPTOR.id, "mcp"],
                )
                .await?,
            ),
            None => None,
        };
        let service = self.service_on_own_folder(
            codex_home,
            CodexHomeKind::McpSignIn,
            guest,
            sqlite.as_ref().map(ReadFolder::path),
        )?;
        Ok((service, sqlite))
    }

    /// The folder under the data folder each MCP sign-in's own folder is made in.
    pub(crate) fn mcp_sign_in_folder(&self) -> PathBuf {
        self.dependencies.data_folder.join(CODEX_MCP_SIGN_IN_FOLDER)
    }

    fn service_on_own_folder(
        &self,
        codex_home: PathBuf,
        kind: CodexHomeKind,
        guest: Option<Arc<GuestHome>>,
        sqlite: Option<&Path>,
    ) -> Result<Arc<CodexService>, DriverError> {
        let (home_socket, dependencies) = if let Some(guest) = guest {
            let (local, socket) = if sqlite.is_some() {
                let local = guest
                    .mounted_path(self.data_folder(), &codex_home)
                    .map_err(|error| DriverError::Internal(Box::new(error)))?;
                let socket = own_socket_path(&guest.data)
                    .map_err(|error| DriverError::Internal(Box::new(error)))?;
                (local, socket)
            } else {
                let local = PathBuf::from(sidekicks_platforms::wsl::process_path(&codex_home));
                let socket = home_socket_path(&local);
                (local, socket)
            };
            (
                PathBuf::from(PathRules::NATIVE.posix_form(&socket)),
                self.distribution_dependencies(guest, local, sqlite.map(Path::to_owned)),
            )
        } else {
            (
                home_socket_path(&codex_home),
                Arc::clone(&self.dependencies),
            )
        };
        let config_overrides = home_config_overrides(&kind);
        Ok(CodexService::new(
            CodexServiceHome { codex_home, kind },
            CodexServiceSocket {
                path: home_socket.clone(),
                home_socket,
            },
            CodexServiceKind::Account,
            dependencies,
            config_overrides,
        ))
    }
}

impl CodexServiceDependencies {
    /// Resolve the same installation on a private home. On WSL keep the database
    /// on Linux and reach the private Windows home through its mount. Fails on resolution or
    /// if the distribution cannot see the private home.
    pub(crate) async fn hook_read_program(
        &self,
        codex_home: PathBuf,
        sqlite: Option<&ReadFolder>,
    ) -> Result<ResolvedProviderExecutable, DriverError> {
        let home = CodexServiceHome {
            codex_home,
            kind: CodexHomeKind::CapabilityRead,
        };
        if let Some(guest) = &self.guest {
            let local = guest
                .mounted_path(&self.data_folder, &home.codex_home)
                .map_err(|error| DriverError::Internal(Box::new(error)))?;
            let database = sqlite
                .expect("a guest hook read has a local database")
                .path();
            let program = self.guest_program(guest, local, Some(database.to_owned()));
            program.resolve(&home).await
        } else {
            let mut executable = self.program.resolve(&home).await?;
            if PathRules::NATIVE
                .environment_value(&executable.environment, "CODEX_HOME")
                .map(Path::new)
                != Some(home.codex_home.as_path())
            {
                return Err(DriverError::Internal(
                    "Codex did not select the private folder for its hook check.".into(),
                ));
            }
            remove_environment_names(
                &mut executable.environment,
                &["CODEX_SQLITE_HOME"],
                PathRules::NATIVE,
            );
            Ok(executable)
        }
    }
}
