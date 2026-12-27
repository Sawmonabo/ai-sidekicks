//! Codex's native command sandbox for workflow processes.

use std::collections::BTreeMap;
use std::error::Error;
use std::io;
use std::path::PathBuf;
use std::sync::Arc;

use futures::future::BoxFuture;
use serde_json::{Value, json};
use sidekicks_contracts::place::Place;
use sidekicks_contracts::session::controls::methods::PermissionLevel;
use sidekicks_platforms::PerSystem;
use sidekicks_provider::driver::child_records::{DaemonChildRecords, SPAWN_NONCE_ENVIRONMENT_NAME};
use sidekicks_provider::driver::command_sandbox::stdio::{
    SandboxPipes, StdioSandbox, TerminalSandbox,
};
use sidekicks_provider::driver::command_sandbox::{
    GuestStepServices, SandboxCommand, SandboxInput, SandboxRequest, StepCommands,
    TEMPORARY_FOLDER_VARIABLES, sandbox_environment,
};
use sidekicks_provider::wsl::GuestHome;
use tokio::process::Command;

use super::CodexServiceRegistry;
use super::personal_folder::read::PersonalFolderRead;
use crate::config_read::permission_profiles::{
    CODEX_WORKSPACE_PROFILE, CodexPermissionConfig, active_profile, resolve_active_denies,
    walk_profile_chain,
};
use crate::config_read::{read_codex_config, read_codex_requirements};
use crate::lifecycle::CodexDriver;
use crate::lifecycle::naming::lockdown::write_exec_overrides;
use crate::mcp::sandbox_wrap::sandbox_arguments;
use crate::native_program::CodexNativeCommand;
use crate::permission_level::{
    CodexPersonalDeny, CodexProfileId, insert_personal_deny, profile_name,
};
use crate::service::supervisor::start::compose_codex_native_launch;
use crate::session::errors::CodexError;

impl CodexServiceRegistry {
    /// Reads the user's network profiles and enforced filesystem denies without loading any
    /// project configuration. Codex applies network inheritance on the machine running the server.
    pub(crate) async fn server_profiles(
        &self,
        guest: Option<&Arc<GuestHome>>,
    ) -> Result<Vec<Value>, CodexError> {
        self.read_on_personal_folder(guest, PersonalFolderRead::Config, |service| async move {
            let connection = service.connection()?;
            let read = read_codex_config::<CodexPermissionConfig>(&connection, None, true).await?;
            let requirements = read_codex_requirements(&connection)
                .await?
                .unwrap_or_default();
            let layers = read.layers.as_deref();
            let Some(active) = active_profile(&read.config, layers, &requirements)? else {
                return Ok(Vec::new());
            };
            let chain = walk_profile_chain(active, read.config.permissions.as_ref())?;
            let mut profiles = Vec::new();
            for (_, layer) in chain.profiles.into_iter().rev() {
                if let Some(Value::Object(mut network)) = layer.network.clone() {
                    // Only the host policy belongs on a command line. A proxy URL or injected
                    // header can hold credentials.
                    network.retain(|name, value| {
                        !value.is_null()
                            && matches!(
                                name.as_str(),
                                "enabled"
                                    | "domains"
                                    | "mode"
                                    | "allow_local_binding"
                                    | "enable_socks5"
                                    | "enable_socks5_udp"
                                    | "allow_upstream_proxy"
                            )
                    });
                    if !network.is_empty() {
                        profiles.push(json!({"network": network}));
                    }
                }
            }
            let mut filesystem = BTreeMap::new();
            for deny in resolve_active_denies(&read.config, layers, &requirements)? {
                insert_personal_deny(
                    &mut filesystem,
                    &CodexPersonalDeny {
                        path: deny.path,
                        subpath: deny.subpath,
                    },
                );
            }
            if !filesystem.is_empty() {
                profiles.push(json!({"filesystem": filesystem}));
            }
            Ok(profiles)
        })
        .await
    }
}

impl TerminalSandbox for CodexDriver {
    fn sandbox_terminal(
        &self,
        working_folder: PathBuf,
        place: Option<Place>,
        records: Arc<dyn DaemonChildRecords>,
    ) -> BoxFuture<'_, io::Result<SandboxPipes>> {
        Box::pin(async move {
            let guest = self
                .registry
                .account_guest(place.as_ref(), None)
                .await
                .map_err(io::Error::other)?;
            let profiles = self
                .registry
                .server_profiles(guest.as_ref())
                .await
                .map_err(io::Error::other)?;
            let spawner = &self.registry.dependencies.spawner;
            StdioSandbox::terminal(
                working_folder,
                guest.as_deref(),
                &self.execution_postures,
                profiles,
            )
            .await?
            .connect(
                crate::DESCRIPTOR.provider_id(),
                guest.as_ref().map(|home| &home.place),
                self,
                spawner,
                &records,
            )
            .await
        })
    }
}

impl StepCommands for CodexDriver {
    fn command_shell(&self) -> io::Result<PathBuf> {
        Ok(self.shells.snapshot().session_program.clone())
    }

    fn sandbox_command(
        &self,
        request: SandboxRequest,
    ) -> BoxFuture<'_, Result<SandboxCommand, Box<dyn Error + Send + Sync>>> {
        Box::pin(async move {
            let home = self.registry.homes.terminal_reach_home();
            let dependencies = &self.registry.dependencies;
            let executable = dependencies.program.resolve(&home).await?;
            let native =
                compose_codex_native_launch(&dependencies.data_folder, &executable, Vec::new())
                    .await?;
            wrap(native.command, &executable.environment, request)
        })
    }
}

struct GuestSteps(GuestStepServices);

/// Uses the provider executable and command shell installed in the distribution.
pub fn guest_steps(services: GuestStepServices) -> Arc<dyn StepCommands> {
    Arc::new(GuestSteps(services))
}

impl StepCommands for GuestSteps {
    fn command_shell(&self) -> io::Result<PathBuf> {
        Ok(crate::shells::read_codex_shells(&self.0.environment.snapshot()).session_program)
    }

    fn sandbox_command(
        &self,
        mut request: SandboxRequest,
    ) -> BoxFuture<'_, Result<SandboxCommand, Box<dyn Error + Send + Sync>>> {
        Box::pin(async move {
            let mut environment = self.0.environment.snapshot().to_vec();
            for names in [
                crate::DESCRIPTOR.withheld_environment_names,
                crate::DESCRIPTOR.credential_home_environment_names,
            ] {
                sidekicks_provider::spawn_environment::remove_environment_names(
                    &mut environment,
                    names,
                    sidekicks_platforms::PathRules::Posix,
                );
            }
            let executable = sidekicks_provider::wsl::executable(
                &self.0.spawner,
                &crate::DESCRIPTOR,
                request.guest_command.take(),
                environment,
            )
            .await?
            .executable;
            // The distribution's command search already resolved and checked the
            // native program. Never resolve the configured launcher a second time.
            let native = CodexNativeCommand::of(&executable.start);
            wrap(native, &executable.environment, request)
        })
    }
}

fn wrap(
    mut native: CodexNativeCommand,
    environment: &[(String, String)],
    mut request: SandboxRequest,
) -> Result<SandboxCommand, Box<dyn Error + Send + Sync>> {
    let name = profile_name(PermissionLevel::Sandboxed, &CodexProfileId::new()?);
    let is_server = matches!(request.input, SandboxInput::Stdio { .. });
    let mut profile = json!({
        "extends": CODEX_WORKSPACE_PROFILE,
        "filesystem": {
            "/tmp": "deny",
            (request.temporary_folder.to_string_lossy().into_owned()): "write",
        },
    });
    let input = match request.input {
        SandboxInput::Step(input) => {
            // Linux's network-off filter also blocks Bun's writes to child pipes.
            if *(PerSystem {
                linux: true,
                windows: false,
                macos: false,
            })
            .native()
            {
                profile["network"] = json!({"enabled": true});
            }
            input
        }
        SandboxInput::Stdio {
            deny_paths,
            session,
            profiles,
        } => {
            if session.is_some() {
                return Err(std::io::Error::from(std::io::ErrorKind::Unsupported).into());
            }
            request.environment = sandbox_environment(environment);
            // Each layer has a fresh name so the repository cannot extend any of them.
            let mut parent = CODEX_WORKSPACE_PROFILE.to_owned();
            let mut inherited = Vec::new();
            for (index, mut layer) in profiles.into_iter().enumerate() {
                layer["extends"] = Value::String(parent);
                parent = format!("{name}-{index}");
                inherited.push((format!("permissions.{parent}"), layer));
            }
            native
                .leading_arguments
                .extend(write_exec_overrides(inherited));
            profile["extends"] = Value::String(parent);
            for deny in deny_paths {
                profile["filesystem"][deny.path.to_string_lossy().as_ref()] = json!("deny");
            }
            None
        }
    };
    let names = request
        .environment
        .iter()
        .map(|(name, _)| name.as_str())
        .chain([SPAWN_NONCE_ENVIRONMENT_NAME])
        .chain(TEMPORARY_FOLDER_VARIABLES)
        .collect();
    let arguments = sandbox_arguments(&native, &name, profile, &request.working_folder, &names);
    let mut command = Command::new(native.program);
    command
        .args(arguments)
        .args(request.argv)
        .env_clear()
        .envs(request.environment);
    for name in TEMPORARY_FOLDER_VARIABLES {
        command.env(name, &request.temporary_folder);
    }
    if is_server {
        // The selected policy came from the driver. Do not load the user's home again from
        // the project's working directory or hand its credentials to the launcher.
        for name in crate::DESCRIPTOR.credential_home_environment_names {
            command.env(name, &request.temporary_folder);
        }
    }
    Ok(SandboxCommand {
        command,
        input,
        overlay: None,
        lease: None,
    })
}
