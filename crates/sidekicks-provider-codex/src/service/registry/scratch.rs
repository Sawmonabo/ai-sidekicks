//! Short-lived Codex services that use private folders apart from any account.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use sidekicks_platforms::PathRules;
use sidekicks_provider::account::read_folder::ReadFolder;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::spawned_version::ResolvedProviderExecutable;
use sidekicks_provider::wsl::GuestHome;

use super::account_home_read::HeldServiceOnHome;
use super::{
    CODEX_CAPABILITY_READ_FOLDER, CODEX_MCP_SIGN_IN_FOLDER, CodexServiceRegistry,
    home_config_overrides, home_socket_path,
};
use crate::service::home::{CodexHomeKind, CodexServiceHome, CodexServiceKind};
use crate::service::process::LaunchFolders;
use crate::service::supervisor::{
    CodexProgramResolver, CodexService, CodexServiceDependencies, CodexServiceSocket,
};

impl CodexServiceRegistry {
    /// Start the probe on its own disk without waking a distribution. Refuse a changed
    /// home or failed start. Releasing the hold stops the service before removing its folder.
    pub(crate) async fn capability_read_service(&self) -> Result<HeldServiceOnHome, DriverError> {
        let guest = sidekicks_provider::account::command::passive_guest(
            &self.dependencies.spawner,
            &self.dependencies.pool,
            &self.dependencies.command_search,
            &crate::DESCRIPTOR,
            None,
            None,
        )
        .await?;
        let folder = ReadFolder::create(
            self.data_folder(),
            guest
                .as_deref()
                .map(|home| (home, &self.dependencies.spawner)),
            &[CODEX_CAPABILITY_READ_FOLDER],
        )
        .await?;
        self.hold_read_service(folder, guest.as_ref(), CodexHomeKind::CapabilityRead)
            .await
            .map_err(DriverError::from)
    }

    /// Starts no process until the caller requests a login. On WSL, keep the private
    /// sign-in folder on Windows and the socket and SQLite database on Linux.
    /// Fails if the mount or database directory cannot be prepared.
    pub(crate) async fn mcp_sign_in_service(
        &self,
        codex_home: PathBuf,
        guest: Option<Arc<GuestHome>>,
    ) -> Result<(Arc<CodexService>, Option<ReadFolder>), DriverError> {
        let (dependencies, sqlite) = if let Some(guest) = guest {
            let local = guest
                .mounted_path(self.data_folder(), &codex_home)
                .map_err(|error| DriverError::Internal(Box::new(error)))?;
            let sqlite = ReadFolder::create(
                self.data_folder(),
                Some((&guest, &self.dependencies.spawner)),
                &[crate::DESCRIPTOR.id, "mcp"],
            )
            .await?;
            (
                self.distribution_dependencies(guest, local, Some(sqlite.path().to_owned())),
                Some(sqlite),
            )
        } else {
            (Arc::clone(&self.dependencies), None)
        };
        let home_socket = home_socket_path(&codex_home);
        let kind = CodexHomeKind::McpSignIn;
        let config_overrides = home_config_overrides(&kind);
        let service = CodexService::new(
            CodexServiceHome { codex_home, kind },
            CodexServiceSocket {
                path: home_socket.clone(),
                home_socket,
            },
            CodexServiceKind::Account,
            dependencies,
            config_overrides,
        );
        if let Some(sqlite) = &sqlite {
            service.bind_folders(LaunchFolders::Read(sqlite.selection()))?;
        }
        Ok((service, sqlite))
    }

    /// The folder under the data folder each MCP sign-in's own folder is made in.
    pub(crate) fn mcp_sign_in_folder(&self) -> PathBuf {
        self.dependencies.data_folder.join(CODEX_MCP_SIGN_IN_FOLDER)
    }
}

impl CodexServiceDependencies {
    /// Resolve the same installation on its private local home, including the database.
    /// Refuse a different home or a lost guest selection.
    pub(crate) async fn hook_read_program(
        &self,
        folder: &ReadFolder,
    ) -> Result<ResolvedProviderExecutable, DriverError> {
        let home = CodexServiceHome {
            codex_home: folder.path().to_owned(),
            kind: CodexHomeKind::CapabilityRead,
        };
        let (executable, rules) = if let Some(guest) = &self.guest {
            let program = self.guest_program(guest, home.codex_home.clone(), None);
            (program.resolve(&home).await?, PathRules::Posix)
        } else {
            (self.program.resolve(&home).await?, PathRules::NATIVE)
        };
        if rules
            .environment_value(&executable.environment, "CODEX_HOME")
            .map(Path::new)
            != Some(folder.path())
            || rules
                .environment_value(&executable.environment, "CODEX_SQLITE_HOME")
                .is_some()
        {
            return Err(DriverError::Internal(
                "Codex did not select the private folder for its hook check.".into(),
            ));
        }
        Ok(executable)
    }
}
