//! The project rule edit runs beside the repository, including the repository's exclude update.

use std::path::PathBuf;

use futures::future::try_join_all;
use serde::{Deserialize, Serialize};
use sidekicks_platforms::{PathRules, Spawner};
use sidekicks_policy::ask_rule::ProviderAskRule;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::contract::rules::RuleFileRequest;
use sidekicks_provider::driver::session_control::RuleFileChange;
use sidekicks_provider::port::repository_reader::RepositoryReader;
use sidekicks_provider::wsl::GuestHome;

use super::ClaudeProjectFolder;
use super::listing::Request;
use crate::DESCRIPTOR;
use crate::delivery::requests::answers::{
    ClaudeAnswerRuleError, claude_project_folder, read_claude_repository,
};
use crate::session::permissions::{
    ClaudeProjectRuleFolders, ClaudeProjectRuleRemoval, keep_claude_project_rule,
    revoke_claude_project_rule,
};

/// One project rule change in the place where the session runs.
#[derive(Serialize, Deserialize)]
pub(crate) enum Edit {
    /// The live process handles its own allow. Update every remaining folder together.
    Grant {
        /// The person's home on the target filesystem.
        home_folder: PathBuf,
        /// The working folder of the process that handled its own allow.
        own_path: PathBuf,
        /// Other project folders covered by this grant.
        project_folders: Vec<PathBuf>,
        /// The permission to retain.
        rule: ProviderAskRule,
    },
    /// Remove the rule from a project folder before recording its revocation.
    Revoke {
        /// The person's home on the target filesystem.
        home_folder: PathBuf,
        /// The working folder whose project settings hold the rule.
        project_folder: PathBuf,
        /// The permission to remove.
        rule: ProviderAskRule,
        /// The requested change to the rule file.
        change: RuleFileChange,
    },
}

impl Edit {
    /// Send only the requested edit to the session's distribution.
    pub(crate) async fn send(
        self,
        spawner: &Spawner,
        guest: &GuestHome,
    ) -> Result<bool, DriverError> {
        RuleFileRequest::send(
            spawner,
            guest,
            DESCRIPTOR.provider_id(),
            &Request::Project(self),
        )
        .await
    }

    /// Resolve repositories and edit their files on the same filesystem.
    pub(crate) async fn apply(
        &self,
        repositories: &dyn RepositoryReader,
    ) -> Result<bool, ClaudeAnswerRuleError> {
        match self {
            Self::Grant {
                own_path,
                project_folders,
                home_folder,
                rule,
            } => {
                let readings = try_join_all(
                    project_folders
                        .iter()
                        .chain(std::iter::once(own_path))
                        .map(|folder| read_claude_repository(repositories, folder)),
                )
                .await
                .map_err(ClaudeAnswerRuleError::RepositoryUnreadable)?;
                let mut folders: Vec<ClaudeProjectFolder<'_>> = project_folders
                    .iter()
                    .chain(std::iter::once(own_path))
                    .zip(&readings)
                    .map(|(working_folder, reading)| {
                        claude_project_folder(working_folder, reading.as_ref())
                    })
                    .collect();
                let own_folder = folders.pop().expect("the own folder was read last");
                keep_claude_project_rule(
                    rule,
                    &ClaudeProjectRuleFolders {
                        project_folders: &folders,
                        own_folder: &own_folder,
                        home_folder,
                    },
                    PathRules::NATIVE,
                )
                .await?;
            }
            Self::Revoke {
                home_folder,
                project_folder,
                rule,
                change,
            } => {
                let repository = read_claude_repository(repositories, project_folder)
                    .await
                    .map_err(ClaudeAnswerRuleError::RepositoryUnreadable)?;
                let managed = DESCRIPTOR.managed_settings_folder();
                return revoke_claude_project_rule(
                    rule,
                    *change,
                    &ClaudeProjectRuleRemoval {
                        project_folder: &claude_project_folder(project_folder, repository.as_ref()),
                        managed_settings_folder: managed.as_deref(),
                        home_folder,
                    },
                    PathRules::NATIVE,
                )
                .await
                .map_err(Into::into);
            }
        }
        Ok(false)
    }
}
