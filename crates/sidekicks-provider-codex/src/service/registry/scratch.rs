//! Short-lived Codex services that use private folders apart from any account.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use sidekicks_contracts::mcp::server::McpServerName;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_platforms::PathRules;
use sidekicks_provider::account::read_folder::ReadFolder;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::mcp_server::write::{
    McpServerWriteOutcome, McpServerWriteRefusal, McpWriteFailureWords,
};
use sidekicks_provider::spawned_version::ResolvedProviderExecutable;
use sidekicks_provider::wsl::{GuestHome, GuestTarget, account_guest};
use sidekicks_std::file::run_on_blocking_thread;

use tokio::time::Instant;

use super::account_home_read::HeldServiceOnHome;
use super::transient::TransientUse;
use super::{
    CODEX_CAPABILITY_READ_FOLDER, CODEX_MCP_SIGN_IN_FOLDER, CodexServiceRegistry,
    home_exec_switches,
};
use crate::config_read::CODEX_CONFIG_FILE_NAME;
use crate::service::command::{CodexCommandError, run_codex_command};
use crate::service::home::{CodexHomeKind, CodexServiceHome};
use crate::service::process::{LaunchFolders, ServiceLaunchCheck};
use crate::service::supervisor::start::compose_codex_native_launch;
use crate::service::supervisor::{CodexProgramResolver, CodexServiceDependencies};
use crate::session::errors::CodexError;

impl CodexServiceRegistry {
    /// Select the unplaced reader's installation without starting a distribution.
    pub(crate) async fn passive_guest(&self) -> Result<Option<Arc<GuestHome>>, DriverError> {
        sidekicks_provider::account::command::passive_guest(
            &self.dependencies.spawner,
            &self.dependencies.pool,
            &self.dependencies.command_search,
            &crate::DESCRIPTOR,
            None,
            None,
        )
        .await
    }

    /// Continue a passive read on the same terminal login and storage roots.
    pub(crate) async fn account_on_terminal(
        &self,
        selected: Option<&GuestHome>,
        account: &ProviderAccountId,
    ) -> Result<Option<Arc<GuestHome>>, DriverError> {
        let Some(selected) = selected else {
            return Ok(None);
        };
        let mut selected = selected.clone();
        selected.require_running();
        let dependencies = &self.dependencies;
        let home = account_guest(
            &dependencies.spawner,
            &dependencies.command_search,
            &crate::DESCRIPTOR,
            GuestTarget::Selected(&selected),
            Some((account, &dependencies.account_registry)),
        )
        .await?;
        if super::personal_folder(&home) != super::personal_folder(&selected) {
            return Err(DriverError::Internal(Box::new(std::io::Error::other(
                "The Codex terminal folder changed.",
            ))));
        }
        Ok(Some(home))
    }

    /// Start the probe on its own disk without waking a distribution. Refuse a changed
    /// home or failed start. Releasing the hold stops the service before removing its folder.
    pub(crate) async fn capability_read_service(&self) -> Result<HeldServiceOnHome, DriverError> {
        let guest = self.passive_guest().await?;
        let folder = self.capability_folder(guest.as_deref()).await?;
        self.hold_read_service(folder, guest.as_ref(), CodexHomeKind::CapabilityRead)
            .await
            .map_err(DriverError::from)
    }

    /// Allocate an empty private home on the selected installation's disk.
    /// Refuse a failed placement or a replaced temporary folder.
    pub(crate) async fn capability_folder(
        &self,
        guest: Option<&GuestHome>,
    ) -> Result<ReadFolder, DriverError> {
        ReadFolder::create(
            self.data_folder(),
            guest.map(|home| (home, &self.dependencies.spawner)),
            &[CODEX_CAPABILITY_READ_FOLDER],
        )
        .await
    }

    /// Ask the selected installation to add just the name and an inert stdio
    /// declaration in its own temporary home. No project or account input is used.
    pub(crate) async fn check_mcp_server_name(
        &self,
        guest: Option<&Arc<GuestHome>>,
        name: &McpServerName,
    ) -> Result<(), McpServerWriteOutcome> {
        let deadline = Instant::now() + self.dependencies.startup_timeout;
        let prepare = async {
            let folder = self
                .capability_folder(guest.map(Arc::as_ref))
                .await
                .map_err(CodexError::Driver)?;
            let guest_dependencies = guest.map(|guest| {
                self.distribution_dependencies(Arc::clone(guest), folder.path().to_owned(), None)
            });
            let dependencies = guest_dependencies.as_ref().unwrap_or(&self.dependencies);
            let executable = dependencies
                .scratch_program(folder.path())
                .await
                .map_err(CodexError::Driver)?;
            let mut arguments = home_exec_switches(&CodexHomeKind::CapabilityRead);
            arguments.extend(["mcp", "add"].map(str::to_owned));
            // A leading dash belongs to the positional name, never to an option.
            let name = name.as_str();
            let values = if name.starts_with('-') {
                ["--", name, "true"]
            } else {
                [name, "--", "true"]
            };
            arguments.extend(values.map(str::to_owned));
            let mut launch =
                compose_codex_native_launch(&dependencies.data_folder, &executable, arguments)
                    .await?
                    .launch;
            folder.path().clone_into(&mut launch.working_folder);
            launch.check = Some(ServiceLaunchCheck {
                folders: LaunchFolders::Read(folder.selection()),
                withdrawing: dependencies.switching.withdrawing.clone(),
                admission: None,
            });
            Ok::<_, CodexError>((folder, launch))
        };
        let (folder, launch) = prepare
            .await
            .map_err(|error| McpServerWriteOutcome::refused_in_words(&error.to_string()))?;
        let reply = run_codex_command(&self.dependencies.spawner, launch, deadline, None).await;
        folder
            .verify()
            .await
            .map_err(|error| McpServerWriteOutcome::refused_in_words(&error.to_string()))?;
        match reply {
            Ok(_) => Ok(()),
            Err(CodexCommandError::Refused { words, exit })
                if matches!(*exit, CodexCommandError::Failed { .. }) =>
            {
                Err(McpServerWriteOutcome::Refused(
                    McpServerWriteRefusal::EntryInvalid {
                        words: McpWriteFailureWords::provider(&words),
                    },
                ))
            }
            Err(error) => Err(McpServerWriteOutcome::refused_in_words(&error.to_string())),
        }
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
