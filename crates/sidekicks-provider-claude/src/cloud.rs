//! Claude Code creates a hosted session only on a terminal. The JSON send is for an existing
//! conversation, and print mode with an environment starts only on a self-hosted pool.

use std::ops::ControlFlow;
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
use sidekicks_platforms::PathRules;
use sidekicks_provider::account::credential_home::is_account_home;
use sidekicks_provider::cloud::terminal::{CloudCommand, CloudCommandEnd, CloudTerminal};
use sidekicks_provider::cloud::{
    CloudEntitlement, CloudOperation, CloudPrompt, CloudSessions, CloudSubmission, CloudTarget,
};
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::contract::params_and_results::StandaloneTerminalActivity;
use sidekicks_provider::driver::error_causes::ProviderFailureWords;
use sidekicks_provider::spawned_version::ResolvedProviderExecutable;
use sidekicks_provider::wsl::GuestHome;
use sidekicks_std::output_tail::NO_OUTPUT;
use sidekicks_std::retry::waits::retry_wait;

use crate::DESCRIPTOR;
use crate::live_sessions::ClaudeRegistryHome;
use crate::session::conversation_file::{PullSnapshot, pull_snapshot};
use crate::session::conversation_home::host_config_folder;
use crate::session::establishment::spawn_sources::ClaudeSpawnSources;
use crate::spawn::environment::claude_config_folder;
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
            let (executable, arguments) = self
                .cloud_command(
                    &prompt.target,
                    CloudOperation::Submit(CloudWorkKind::Session),
                    &[&format!("--cloud={}", prompt.prompt.as_str())],
                )
                .await?;
            let mut command = terminal.open(executable, arguments, prompt.folder).await?;
            // A registration or trust prompt must never be answered on the person's behalf.
            let deadline = tokio::time::sleep(COMMAND_DEADLINE);
            tokio::pin!(deadline);
            loop {
                tokio::select! {
                    () = &mut deadline => break,
                    event = command.next() => {
                        if event.is_break() || read_receipt(command.shown_text()).is_some() {
                            break;
                        }
                    },
                }
            }
            // The receipt already identifies an existing hosted session.
            let (output, _) = command.finish().await?;
            let (title, receipt) = read_receipt(&output).ok_or_else(|| {
                command_failure(&output, "Claude Code did not return a cloud session.")
            })?;
            Ok(CloudSession {
                kind: CloudSessionKind::Value,
                session_id: prompt.target.session_id,
                task_id: receipt.task_id,
                title,
                url: receipt.url,
                provider: DESCRIPTOR.provider_id(),
                state: CloudSessionState::Value,
            })
        }
        .boxed()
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
            let (executable, arguments) = self
                .cloud_command(
                    &target,
                    CloudOperation::Pull,
                    &[
                        &format!("--teleport={}", task.as_str()),
                        "--session-id",
                        &requested,
                    ],
                )
                .await?;
            let home = if let Some(guest) = executable.guest.clone() {
                let folder = guest
                    .account
                    .as_ref()
                    .expect("account selected")
                    .local
                    .clone();
                ClaudeRegistryHome::Distribution { guest, folder }
            } else {
                ClaudeRegistryHome::Account(self.account_folders(&target.account).await?)
            };
            let rules = home.place().map_or(PathRules::NATIVE, |_| PathRules::Posix);
            let pull = Pull {
                sources: self,
                target: &target,
                home: &home,
                requested: &requested,
            };
            if claude_config_folder(&executable.environment, rules).as_deref()
                != Some(home.config_folder())
                || pull.read().await? != PullSnapshot::Missing
            {
                return Err(DriverError::Internal(
                    "Claude Code could not reserve a new local conversation in this account."
                        .into(),
                ));
            }
            let mut command = terminal.open(executable, arguments, worktree).await?;
            let pulled = tokio::time::timeout(COMMAND_DEADLINE, pull.settle(&mut command)).await;
            let (output, end) = command.finish().await?;
            if let Ok(saved) = pulled
                && let Some(snapshot) = saved?
                && end == CloudCommandEnd::Completed
                && pull.read().await? == snapshot
            {
                return Ok(requested);
            }
            Err(command_failure(
                &output,
                "Claude Code did not save a complete local copy of this session.",
            ))
        }
        .boxed()
    }
}

impl ClaudeSpawnSources {
    async fn cloud_command(
        &self,
        target: &CloudTarget,
        operation: CloudOperation,
        arguments: &[&str],
    ) -> Result<(ResolvedProviderExecutable, Vec<String>), DriverError> {
        let guest = self
            .read_guest(Some(target.session_id), Some(&target.account))
            .await?;
        let environment = self
            .account_read_environment(&target.account, guest.as_deref())
            .await?;
        let (executable, settings) = self.terminal_command(guest.as_ref(), environment).await?;
        target.verify(&executable, operation)?;
        Ok((
            executable,
            compose_claude_subcommand_arguments(&settings, arguments),
        ))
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

struct Pull<'a> {
    sources: &'a ClaudeSpawnSources,
    target: &'a CloudTarget,
    home: &'a ClaudeRegistryHome,
    requested: &'a str,
}

impl Pull<'_> {
    async fn read(&self) -> Result<PullSnapshot, DriverError> {
        if let ClaudeRegistryHome::Distribution { guest, .. } = self.home {
            return crate::session::distribution::Request::PullSnapshot {
                account: self.target.account.clone(),
                handle: self.requested.to_owned(),
            }
            .send(&self.sources.spawner, guest)
            .await;
        }
        pull_snapshot(self.home.config_folder(), self.requested)
            .await
            .map_err(crate::lifecycle::internal)
    }

    // Claude stays attached after restoring a conversation. Require unchanged,
    // complete reads on both sides of shutdown, even when it reports being idle.
    async fn settle(
        &self,
        command: &mut CloudCommand,
    ) -> Result<Option<PullSnapshot>, DriverError> {
        let mut previous = None;
        let mut pid = command.process_id;
        let mut working = 0usize;
        let mut ready = None;
        let mut stable = 0;
        let mut ended = false;
        loop {
            let check = tokio::time::sleep(retry_wait(working.saturating_sub(1)));
            tokio::pin!(check);
            loop {
                tokio::select! {
                    event = command.next(), if !ended => match event {
                        ControlFlow::Continue(()) => {}
                        ControlFlow::Break(CloudCommandEnd::Failed) => return Ok(None),
                        ControlFlow::Break(CloudCommandEnd::Completed) => {
                            ended = true;
                            break;
                        }
                    },
                    () = &mut check => break,
                }
            }
            let snapshot = self.read().await?;
            if !matches!(snapshot, PullSnapshot::Saved(_)) {
                if ended {
                    return Ok(None);
                }
                ready = None;
                previous = None;
                continue;
            }
            if previous == Some(snapshot) {
                stable += 1;
                if ended
                    || ready == Some(snapshot)
                    || (pid.is_none() && working == 0 && stable >= 2)
                {
                    return Ok(Some(snapshot));
                }
            } else {
                stable = 0;
                ready = None;
            }
            previous = Some(snapshot);
            // A positive working report blocks adoption until an explicit transition
            // or exit. Do not repeat an unsupported or unavailable activity command.
            if !ended && let Some(process) = pid {
                match crate::standalone_sessions::pull_activity(
                    self.sources,
                    self.home,
                    process,
                    self.requested,
                )
                .await?
                {
                    Some(
                        StandaloneTerminalActivity::Idle
                        | StandaloneTerminalActivity::WaitingOnPerson { .. },
                    ) => {
                        ready = Some(snapshot);
                        working = 0;
                    }
                    Some(StandaloneTerminalActivity::Working) => {
                        working = working.saturating_add(1)
                    }
                    None | Some(StandaloneTerminalActivity::Reported { .. }) => pid = None,
                }
            }
        }
    }
}
