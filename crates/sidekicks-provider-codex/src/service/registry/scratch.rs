//! Short-lived Codex services that use private folders apart from any account.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use sidekicks_platforms::PathRules;
use sidekicks_provider::account::read_folder::ReadFolder;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::spawned_version::ResolvedProviderExecutable;
use sidekicks_provider::wsl::GuestHome;
use sidekicks_std::file::run_on_blocking_thread;

use super::account_home_read::HeldServiceOnHome;
use super::transient::TransientUse;
use super::{CODEX_CAPABILITY_READ_FOLDER, CODEX_MCP_SIGN_IN_FOLDER, CodexServiceRegistry};
use crate::config_read::CODEX_CONFIG_FILE_NAME;
use crate::service::home::{CodexHomeKind, CodexServiceHome};
use crate::service::supervisor::{CodexProgramResolver, CodexServiceDependencies};
use crate::session::errors::CodexError;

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

    /// Start one isolated MCP login. Hold its exact private configuration through
    /// launch. A failed start or a dropped login retires the service before cleanup.
    pub(crate) async fn mcp_sign_in_service(
        &self,
        guest: Option<&Arc<GuestHome>>,
        settings: String,
    ) -> Result<HeldServiceOnHome, DriverError> {
        let folder =
            ReadFolder::create(self.data_folder(), None, &[CODEX_MCP_SIGN_IN_FOLDER]).await?;
        let folder = run_on_blocking_thread(move || {
            folder.selection().prepare_private_inputs(vec![(
                CODEX_CONFIG_FILE_NAME.to_owned(),
                settings.into_bytes(),
            )])?;
            Ok::<_, std::io::Error>(folder)
        })
        .await
        .map_err(|error| DriverError::Internal(Box::new(error)))?;
        self.hold_read_service(folder, guest, CodexHomeKind::McpSignIn)
            .await
            .map_err(DriverError::from)
    }

    /// A WSL sign-in reads a mounted private configuration and writes SQLite locally.
    /// Other temporary services keep both on the executable's disk. Reject a lost mount.
    pub(super) async fn temporary_home(
        &self,
        folder: ReadFolder,
        guest: Option<&Arc<GuestHome>>,
        kind: &CodexHomeKind,
    ) -> Result<(PathBuf, TransientUse<'static>), CodexError> {
        if let Some(guest) = guest
            && *kind == CodexHomeKind::McpSignIn
        {
            let local = guest
                .mounted_path(self.data_folder(), folder.path())
                .map_err(|error| CodexError::Driver(DriverError::Internal(Box::new(error))))?;
            let sqlite = ReadFolder::create(
                self.data_folder(),
                Some((guest, &self.dependencies.spawner)),
                &[crate::DESCRIPTOR.id, "mcp"],
            )
            .await
            .map_err(CodexError::Driver)?;
            return Ok((
                local,
                TransientUse::MountedSignIn {
                    home: folder,
                    sqlite,
                },
            ));
        }
        Ok((folder.path().to_owned(), TransientUse::Temporary(folder)))
    }

    /// The folder under the data folder each MCP sign-in's own folder is made in.
    pub(crate) fn mcp_sign_in_folder(&self) -> PathBuf {
        self.dependencies.data_folder.join(CODEX_MCP_SIGN_IN_FOLDER)
    }
}

impl CodexServiceDependencies {
    /// Resolve the same installation on its private local home, including the database.
    /// Refuse a different home or a lost guest selection.
    pub(crate) async fn scratch_program(
        &self,
        folder: &Path,
    ) -> Result<ResolvedProviderExecutable, DriverError> {
        let home = CodexServiceHome {
            codex_home: folder.to_owned(),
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
            != Some(folder)
            || rules
                .environment_value(&executable.environment, "CODEX_SQLITE_HOME")
                .is_some()
        {
            return Err(DriverError::Internal(
                "Codex did not select the private folder for its check.".into(),
            ));
        }
        Ok(executable)
    }
}
