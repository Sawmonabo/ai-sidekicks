//! Codex's native command sandbox for workflow processes.

use std::error::Error;
use std::io;
use std::path::PathBuf;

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
        Ok(self.session_shell.clone())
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
        })
    }
}
