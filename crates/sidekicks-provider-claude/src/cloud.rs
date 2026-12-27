//! Claude Code creates a hosted session only on a terminal. The JSON send is for an existing
//! conversation, and print mode with an environment starts only on a self-hosted pool.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use crate::spawn::settings::ClaudeSpawnSettings;
use futures::FutureExt;
use futures::future::BoxFuture;
use sidekicks_contracts::cloud::{
    CloudAccountNotEntitledReason, CloudSession, CloudSessionKind, CloudSessionState, CloudTaskId,
    CloudWorkKind,
};
use sidekicks_contracts::provider::account::record::ProviderAuthMode;
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_contracts::wire::text::NonEmptyText;
use sidekicks_provider::account::credential_home::is_account_home;
use sidekicks_provider::cloud::terminal::{CloudCommand, CloudTerminal};
use sidekicks_provider::cloud::{
    CloudEntitlement, CloudOperation, CloudPrompt, CloudSessions, CloudSubmission, CloudTarget,
};
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::error_causes::ProviderFailureWords;
use sidekicks_provider::spawned_version::ResolvedProviderExecutable;
use sidekicks_provider::wsl::GuestHome;
use sidekicks_std::output_tail::NO_OUTPUT;

use crate::DESCRIPTOR;
use crate::live_sessions::read_live_sessions;
use crate::session::conversation_file::read_resume_state;
use crate::session::conversation_home::host_config_folder;
use crate::session::establishment::spawn_sources::ClaudeSpawnSources;
use crate::spawn::launch::installed_build::{resolve_claude_build, resolve_guest_build};
use crate::spawn::one_shot_command::{
    compose_claude_subcommand_arguments, compose_claude_subcommand_settings,
};
use crate::spawn::settings::account_pins::read_account_telemetry;

const COMMAND_DEADLINE: Duration = Duration::from_secs(120);

impl CloudEntitlement for ClaudeSpawnSources {
    fn refusal(
        &self,
        mode: Option<ProviderAuthMode>,
    ) -> Option<(CloudAccountNotEntitledReason, &'static str)> {
        match mode {
            Some(
                ProviderAuthMode::ApiKey
                | ProviderAuthMode::OauthToken
                | ProviderAuthMode::External,
            ) => Some((
                CloudAccountNotEntitledReason::SignInKindNotEntitled,
                "Cloud sessions need a claude.ai Pro, Max, Team, Enterprise premium or Chat + Claude Code sign-in on this account.",
            )),
            Some(
                ProviderAuthMode::OauthSubscription
                | ProviderAuthMode::None
                | ProviderAuthMode::Unknown,
            )
            | None => None,
        }
    }
}

impl CloudSessions for ClaudeSpawnSources {
    fn submit(
        &self,
        terminal: CloudTerminal,
        prompt: CloudPrompt,
    ) -> BoxFuture<'_, Result<CloudSession, DriverError>> {
        async move {
            let (mut command, _, _) = self.cloud_command(terminal, &prompt.target, CloudOperation::Submit(CloudWorkKind::Session), prompt.folder, &[
                &format!("--cloud={}", prompt.prompt.as_str()),
            ]).await?;
            // A registration or trust prompt must never be answered on the person's behalf.
            let deadline = tokio::time::sleep(COMMAND_DEADLINE);
            tokio::pin!(deadline);
            loop {
                tokio::select! {
                    () = &mut deadline => break,
                    more = command.next() => if !more || read_receipt(command.shown_text()).is_some() {
                        break;
                    },
                }
            }
            let output = command.finish().await?;
            let (title, receipt) = read_receipt(&output)
                .ok_or_else(|| command_failure(&output, "Claude Code did not return a cloud session."))?;
            Ok(CloudSession {
                kind: CloudSessionKind::Value,
                session_id: prompt.target.session_id,
                task_id: receipt.task_id,
                title,
                url: receipt.url,
                provider: DESCRIPTOR.provider_id(),
                state: CloudSessionState::Value,
            })
        }.boxed()
    }

    fn pull(
        &self,
        terminal: CloudTerminal,
        target: CloudTarget,
        task: CloudTaskId,
        worktree: PathBuf,
    ) -> BoxFuture<'_, Result<String, DriverError>> {
        async move {
            let requested = mint_uuid_v7().to_string();
            let (mut command, guest, environment) = self
                .cloud_command(
                    terminal,
                    &target,
                    CloudOperation::Pull,
                    worktree,
                    &[
                        &format!("--teleport={}", task.as_str()),
                        "--session-id",
                        &requested,
                    ],
                )
                .await?;
            let pulled = tokio::time::timeout(
                COMMAND_DEADLINE,
                read_pulled_id(&mut command, &environment, guest.as_deref(), &requested),
            )
            .await;
            let output = command.finish().await?;
            match pulled {
                Ok(Ok(Some(id))) => Ok(id),
                Ok(Err(error)) => Err(error),
                Ok(Ok(None)) | Err(_) => Err(command_failure(
                    &output,
                    "Claude Code did not save a local copy of this session.",
                )),
            }
        }
        .boxed()
    }
}

impl ClaudeSpawnSources {
    async fn cloud_command(
        &self,
        terminal: CloudTerminal,
        target: &CloudTarget,
        operation: CloudOperation,
        folder: PathBuf,
        arguments: &[&str],
    ) -> Result<(CloudCommand, Option<Arc<GuestHome>>, Vec<(String, String)>), DriverError> {
        let guest = self
            .read_guest(Some(target.session_id), Some(&target.account))
            .await?;
        let environment = self
            .account_read_environment(&target.account, guest.as_deref())
            .await?;
        let (executable, settings) = self
            .terminal_command(guest.as_ref(), environment.clone())
            .await?;
        target.verify(&executable, operation)?;
        let command = terminal
            .open(
                executable,
                compose_claude_subcommand_arguments(&settings, arguments),
                folder,
            )
            .await?;
        Ok((command, guest, environment))
    }

    /// Resolve the installed program and account settings for a provider-owned terminal.
    pub(crate) async fn terminal_command(
        &self,
        guest: Option<&Arc<GuestHome>>,
        environment: Vec<(String, String)>,
    ) -> Result<(ResolvedProviderExecutable, ClaudeSpawnSettings), DriverError> {
        let executable = match guest {
            Some(guest) => resolve_guest_build(&self.spawner, guest, &environment).await?,
            None => {
                resolve_claude_build(&self.command_search, &self.home_folder, environment).await?
            }
        };
        let telemetry = match guest {
            Some(guest) => {
                crate::spawn::own_setup::distribution::hand_over(
                    &self.spawner,
                    guest,
                    &executable.environment,
                    None,
                )
                .await?
            }
            None => {
                let home = host_config_folder(&executable.environment, None)
                    .filter(|folder| is_account_home(&self.data_folder, folder));
                if let Some(folder) = &home {
                    self.own_setup
                        .hand_over_for(folder, None)
                        .await
                        .map_err(crate::lifecycle::internal)?;
                    Some(
                        read_account_telemetry(folder)
                            .await
                            .map_err(crate::lifecycle::internal)?,
                    )
                } else {
                    None
                }
            }
        };
        let settings = compose_claude_subcommand_settings(&executable, telemetry);
        Ok((executable, settings))
    }
}

fn command_failure(output: &str, failure: &'static str) -> DriverError {
    DriverError::Internal(if output == NO_OUTPUT {
        failure.into()
    } else {
        ProviderFailureWords::over(output, failure)
    })
}

fn read_receipt(output: &str) -> Option<(NonEmptyText, CloudSubmission)> {
    let field = |key: &str| {
        output
            .lines()
            .rev()
            .find_map(|line| line.trim().strip_prefix(key).map(str::trim))
    };
    let title = NonEmptyText::new(field("Created cloud session:")?.to_owned())?;
    let receipt = CloudSubmission::from_address(field("View:")?)?;
    (field("Resume with: claude --teleport ")? == receipt.task_id.as_str())
        .then_some((title, receipt))
}

// The terminal stays attached after the pull. Only a saved turn under the requested id or
// this process's registered id is evidence that the conversation reached the account.
async fn read_pulled_id(
    command: &mut CloudCommand,
    environment: &[(String, String)],
    guest: Option<&GuestHome>,
    requested: &str,
) -> Result<Option<String>, DriverError> {
    let folders = [host_config_folder(environment, guest)
        .expect("every Claude Code home names its config folder")];
    loop {
        let check = tokio::time::sleep(Duration::from_secs(1));
        tokio::pin!(check);
        let exited = loop {
            tokio::select! {
                more = command.next() => if !more { break true; },
                () = &mut check => break false,
            }
        };
        let assigned = read_live_sessions(&folders)
            .await
            .into_iter()
            .find(|entry| Some(entry.process_id) == command.process_id)
            .and_then(|entry| entry.session_id);
        for id in std::iter::once(requested).chain(assigned.as_deref()) {
            let state = read_resume_state(environment, guest, id)
                .await
                .map_err(|error| DriverError::Internal(Box::new(error)))?;
            if state.has_turns {
                return Ok(Some(id.to_owned()));
            }
        }
        if exited {
            return Ok(None);
        }
    }
}
