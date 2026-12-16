//! Codex's native command sandbox for workflow processes.

use sidekicks_provider::driver::command_sandbox::GuestStepServices;
use std::error::Error;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use futures::future::BoxFuture;
use serde_json::json;
use sidekicks_platforms::PerSystem;
use sidekicks_provider::driver::child_records::SPAWN_NONCE_ENVIRONMENT_NAME;
use sidekicks_provider::driver::command_sandbox::{SandboxCommand, SandboxRequest, StepCommands};
use tokio::process::Command;

use crate::config_read::permission_profiles::CODEX_WORKSPACE_PROFILE;
use crate::lifecycle::CodexDriver;
use crate::mcp::sandbox_wrap::sandbox_arguments;
use crate::service::supervisor::start::compose_codex_native_launch;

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
            wrap(&dependencies.data_folder, &executable, request).await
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
                &[],
            )
            .await?
            .ok_or("Codex was not found in this distribution.")?;
            wrap(&self.0.data_folder, &executable, request).await
        })
    }
}

async fn wrap(
    data_folder: &Path,
    executable: &sidekicks_provider::spawned_version::ResolvedProviderExecutable,
    request: SandboxRequest,
) -> Result<SandboxCommand, Box<dyn Error + Send + Sync>> {
    let native = compose_codex_native_launch(data_folder, executable, Vec::new()).await?;
    let mut profile = json!({
        "extends": CODEX_WORKSPACE_PROFILE,
        "filesystem": {
            "/tmp": "deny",
            (request.temporary_folder.to_string_lossy().into_owned()): "write",
        },
    });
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
    let names = request
        .environment
        .iter()
        .map(|(name, _)| name.as_str())
        .chain([SPAWN_NONCE_ENVIRONMENT_NAME])
        .collect();
    let arguments = sandbox_arguments(
        &native.command,
        "sidekicks-step",
        profile,
        &request.working_folder,
        &names,
    );
    let mut command = Command::new(native.command.program);
    command
        .args(arguments)
        .args(request.argv)
        .env_clear()
        .envs(request.environment)
        .env("TMPDIR", request.temporary_folder);
    Ok(SandboxCommand {
        command,
        input: request.input,
        overlay: None,
        lease: None,
    })
}
