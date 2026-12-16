//! Each command uses the submitting account's home and a throwaway folder. Codex writes its
//! diagnostic log relative to the process, including details that must stay out of the checkout.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use futures::FutureExt;
use futures::future::BoxFuture;
use serde::Deserialize;
use sidekicks_contracts::cloud::{
    CloudAccountNotEntitledReason, CloudEnvironmentLabel, CloudTaskAttempt, CloudTaskId,
};
use sidekicks_contracts::provider::account::record::{ProviderAccountId, ProviderAuthMode};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_provider::account::read_folder::run_in_read_folder;
use sidekicks_provider::cloud::{
    CloudAttempts, CloudEntitlement, CloudPrompt, CloudSubmission, ListedTask, TaskPage, TaskReport,
};
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::error_causes::ProviderFailureWords;

use super::CodexAccountLegs;
use crate::service::command::{CodexCommandError, run_codex_command};
use crate::service::home::resolve_codex_account_home;
use crate::service::registry::home_exec_switches;
use crate::service::supervisor::start::compose_codex_native_launch;

#[derive(Deserialize)]
struct Page {
    tasks: Vec<Entry>,
    cursor: Option<String>,
}

#[derive(Deserialize)]
struct Entry {
    id: String,
    environment_label: Option<String>,
    status: Option<String>,
}

impl CloudEntitlement for CodexAccountLegs {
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
                "Cloud tasks need a ChatGPT sign-in on this account.",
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

impl CloudAttempts for CodexAccountLegs {
    fn requires_github_remote(&self) -> bool {
        true
    }

    fn submit(
        &self,
        prompt: CloudPrompt,
        environment: CloudEnvironmentLabel,
        attempts: CloudTaskAttempt,
        git_folder: PathBuf,
        branch: Option<String>,
    ) -> BoxFuture<'_, Result<CloudSubmission, DriverError>> {
        async move {
            let mut arguments = vec![
                "exec".to_owned(),
                format!("--env={}", environment.as_str()),
                format!("--attempts={}", attempts.get()),
            ];
            if let Some(branch) = branch {
                arguments.push(format!("--branch={branch}"));
            }
            arguments.push("-".to_owned());
            let text = self
                .run_cloud(
                    prompt.session_id,
                    &prompt.account,
                    arguments,
                    Some((git_folder, prompt.prompt.as_str().as_bytes().to_vec())),
                )
                .await?;
            CloudSubmission::from_address(text.trim())
                .ok_or_else(|| DriverError::Internal("Codex did not return a task address.".into()))
        }
        .boxed()
    }

    fn list(
        &self,
        session_id: SessionId,
        account: ProviderAccountId,
        environment: Option<CloudEnvironmentLabel>,
        cursor: Option<String>,
    ) -> BoxFuture<'_, Result<TaskPage, DriverError>> {
        async move {
            let mut arguments = vec![
                "list".to_owned(),
                "--json".to_owned(),
                "--limit=20".to_owned(),
            ];
            if let Some(label) = environment {
                arguments.push(format!("--env={}", label.as_str()));
            }
            if let Some(cursor) = cursor {
                arguments.push(format!("--cursor={cursor}"));
            }
            let text = self
                .run_cloud(session_id, &account, arguments, None)
                .await?;
            let page: Page = serde_json::from_str(&text)
                .map_err(|error| DriverError::Internal(Box::new(error)))?;
            let tasks = page
                .tasks
                .into_iter()
                .filter_map(|entry| {
                    let report = match entry.status.as_deref() {
                        Some("pending") => Some(TaskReport::Pending),
                        Some("ready") => Some(TaskReport::Ready),
                        Some("applied") => Some(TaskReport::Applied),
                        Some("error") => Some(TaskReport::Failed),
                        _ => None,
                    };
                    Some(ListedTask {
                        id: CloudTaskId::new(entry.id)?,
                        environment: entry
                            .environment_label
                            .and_then(|label| CloudEnvironmentLabel::new(label).ok()),
                        report,
                    })
                })
                .collect();
            Ok(TaskPage {
                tasks,
                cursor: page.cursor,
            })
        }
        .boxed()
    }

    fn diff(
        &self,
        session_id: SessionId,
        account: ProviderAccountId,
        task: CloudTaskId,
        attempt: CloudTaskAttempt,
    ) -> BoxFuture<'_, Result<String, DriverError>> {
        async move {
            self.run_cloud(
                session_id,
                &account,
                vec![
                    "diff".to_owned(),
                    format!("--attempt={}", attempt.get()),
                    "--".to_owned(),
                    task.as_str().to_owned(),
                ],
                None,
            )
            .await
        }
        .boxed()
    }
}

impl CodexAccountLegs {
    async fn run_cloud(
        &self,
        session_id: SessionId,
        account: &ProviderAccountId,
        arguments: Vec<String>,
        submission: Option<(PathBuf, Vec<u8>)>,
    ) -> Result<String, DriverError> {
        let guest = self.registry.session_guest(session_id, account).await?;
        let homes = self
            .account_home_lock
            .require_port()
            .map_err(|error| DriverError::Internal(Box::new(error)))?;
        let _hold = homes.hold_after_sign_in(account).await;
        let home =
            resolve_codex_account_home(&self.dependencies.provider_accounts, account).await?;
        run_in_read_folder(
            &self.dependencies.data_folder,
            guest.as_deref(),
            &[crate::DESCRIPTOR.id, "cloud"],
            async |folder| {
                // The command authenticates through the account's only store. Its database
                // and diagnostic log stay on the disk where the command runs.
                let dependencies = if let Some(guest) = &guest {
                    let credentials = guest
                        .mounted_path(&self.dependencies.data_folder, &home.codex_home)
                        .map_err(|error| DriverError::Internal(Box::new(error)))?;
                    self.registry.distribution_dependencies(
                        Arc::clone(guest),
                        credentials,
                        Some(folder.to_owned()),
                    )
                } else {
                    Arc::clone(&self.dependencies)
                };
                let executable = dependencies.program.resolve(&home).await?;
                let mut switches = home_exec_switches(&home.kind);
                switches.push("cloud".to_owned());
                switches.extend(arguments);
                let mut launch =
                    compose_codex_native_launch(&dependencies.data_folder, &executable, switches)
                        .await?
                        .launch;
                launch.working_folder = folder.to_owned();
                let input = submission.map(|(git_folder, prompt)| {
                    launch.environment.push((
                        "GIT_DIR".to_owned(),
                        git_folder.to_string_lossy().into_owned(),
                    ));
                    prompt
                });
                run_codex_command(
                    &dependencies.spawner,
                    launch,
                    Duration::from_secs(120),
                    input,
                )
                .await
                .map_err(|error| {
                    DriverError::Internal(match error {
                        CodexCommandError::Refused { words, exit } => {
                            ProviderFailureWords::over(&words, exit)
                        }
                        other @ (CodexCommandError::Start(_)
                        | CodexCommandError::Wait(_)
                        | CodexCommandError::OutputTooLarge { .. }
                        | CodexCommandError::DeadlinePassed { .. }
                        | CodexCommandError::End(_)
                        | CodexCommandError::Failed { .. }
                        | CodexCommandError::Signaled { .. }
                        | CodexCommandError::NotText(_)) => Box::new(other),
                    })
                })
            },
        )
        .await
    }
}
