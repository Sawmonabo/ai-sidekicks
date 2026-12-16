//! One short process per home and project pair. Claude Code decides which settings apply.
//! The process receives no sign-in, messages, hooks or tool servers and keeps no conversation.

use std::path::PathBuf;

use serde::Deserialize;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::provider::settings::rules::ProviderIgnoredSettings;
use sidekicks_platforms::PathRules;
use sidekicks_provider::driver::contract::error::{DriverError, read_provider_words};
use sidekicks_provider::driver::contract::rules::{RuleProject, RuleSources};
use sidekicks_provider::spawn_environment::SessionEnvironment;

use super::CLAUDE_USER_SETTINGS_FILE;
use super::listing::{Report, Rule};
use super::protected_paths::sandbox_denies;
use crate::DESCRIPTOR;
use crate::lifecycle::{ClaudeDriver, internal};
use crate::session::person_files::ClaudePersonFiles;
use crate::session::transport::channel::ClaudeProcessChannel;
use crate::session::transport::control::{
    ClaudeControlRequest, ClaudeSettingsErrorRow, ClaudeSettingsReply,
};
use crate::spawn::environment::{
    ClaudeAccountFolders, ClaudeProcessEnvironmentRequest, ClaudeProcessHome,
    claude_configured_places, compose_claude_person_config_environment,
    compose_claude_process_environment,
};
use crate::spawn::launch::control_only::{CLAUDE_CONTROL_ONLY_ARGUMENTS, ClaudeShortProcess};

#[derive(Deserialize)]
struct Reply {
    state: State,
}

#[derive(Deserialize)]
struct State {
    rules: Vec<Rule>,
    #[serde(default)]
    errors: Vec<ClaudeSettingsErrorRow>,
    #[serde(default)]
    withheld: bool,
}

impl ClaudeDriver {
    pub(super) async fn read_rules(
        &self,
        sources: &RuleSources,
        account: Option<&ProviderAccountId>,
        project: Option<&RuleProject>,
        paths: bool,
    ) -> Result<(Report, Vec<ProviderIgnoredSettings>), DriverError> {
        let guest = match &sources.guest {
            Some(guest) => Some(
                sources
                    .guest_for_account(guest, &DESCRIPTOR, account)
                    .await?,
            ),
            None => None,
        };
        let local = self.sources.base_environment.snapshot();
        let (home, scratch, base, rules) = match guest.as_deref() {
            Some(guest) => (
                &guest.user_home,
                &guest.scratch,
                guest.environment.as_slice(),
                PathRules::Posix,
            ),
            None => (
                &self.sources.home_folder,
                &self.sources.provider_scratch_folder,
                local.as_ref(),
                PathRules::NATIVE,
            ),
        };
        let mut config_folder = claude_configured_places(base, rules)
            .map_or_else(|| home.join(".claude"), |places| places.config_folder);
        if guest.is_some() {
            config_folder = PathBuf::from(PathRules::NATIVE.posix_form(&config_folder));
        }
        let person = config_folder.join(CLAUDE_USER_SETTINGS_FILE);
        let person = if guest.is_some() {
            PathBuf::from(PathRules::NATIVE.posix_form(&person))
        } else {
            person
        };
        let session = SessionEnvironment {
            base,
            every_project_rows: &[],
            project_rows: &[],
            reserved_names: &self.sources.reserved_names,
            rules,
        };
        let empty = if let Some(guest) = &guest {
            guest.data.clone()
        } else {
            self.launcher.control_only_folder().await?
        };
        let store = empty.join("rules-store");
        let store = if guest.is_some() {
            PathBuf::from(PathRules::NATIVE.posix_form(&store))
        } else {
            store
        };
        let environment = if let Some(id) = account {
            config_folder = if let Some(guest) = &guest {
                guest
                    .account
                    .as_ref()
                    .expect("an account home was resolved")
                    .local
                    .clone()
            } else {
                self.sources
                    .account_folders(id)
                    .await
                    .map_err(internal)?
                    .configuration_folder
            };
            let folders = ClaudeAccountFolders {
                config_folder: config_folder.to_string_lossy().into_owned(),
                credential_store_folder: store.to_string_lossy().into_owned(),
            };
            compose_claude_process_environment(
                ClaudeProcessEnvironmentRequest {
                    session,
                    deny_env_vars: &[],
                    home: ClaudeProcessHome::Account { folders: &folders },
                    provider_scratch_folder: scratch,
                },
                &[],
            )
            .map_err(internal)?
        } else {
            compose_claude_person_config_environment(session, &store).map_err(internal)?
        };
        let executable = self
            .launcher
            .resolve_session_build(
                &self.sources.command_search,
                home,
                guest.as_ref(),
                environment,
            )
            .await?;
        let arguments = CLAUDE_CONTROL_ONLY_ARGUMENTS
            .into_iter()
            .chain(["--bare", "--strict-mcp-config"])
            .map(str::to_owned)
            .collect();
        let working = project.map_or(empty, |project| project.project_folder.clone());
        let short = ClaudeShortProcess::start(
            &self.launcher,
            &executable,
            arguments,
            working,
            None,
            None,
            None,
        )
        .await?;
        let answer = async {
            short.initialize().await?;
            let answer = short
                .process
                .send_control_request(ClaudeControlRequest::ListPermissionRules {})
                .await?;
            let reply: Reply = serde_json::from_str(
                answer
                    .response
                    .as_deref()
                    .ok_or_else(|| internal(std::io::Error::other("missing permission rules")))?
                    .get(),
            )
            .map_err(internal)?;
            if reply.state.withheld {
                return Err(internal(std::io::Error::other(
                    "Claude Code withheld its rules",
                )));
            }
            let sandbox = if paths {
                let answer = short
                    .process
                    .send_control_request(ClaudeControlRequest::GetSettings {})
                    .await?;
                sandbox_denies(&ClaudeSettingsReply::read(answer.response.as_deref()))
            } else {
                Vec::new()
            };
            Ok::<_, DriverError>((reply.state, sandbox))
        }
        .await;
        short.close().await;
        let (state, sandbox) = answer?;
        let files = ClaudePersonFiles {
            config_folder: &config_folder,
            person_settings_file: &person,
        };
        let mut ignored = Vec::new();
        for row in state.errors {
            if let Some(message) = row.message.as_deref().and_then(read_provider_words) {
                let file = row
                    .file
                    .map(|path| {
                        sidekicks_contracts::free_form_string::FilesystemPath::new(
                            files.name_as_person(&path),
                        )
                    })
                    .transpose()
                    .map_err(internal)?;
                ignored.push(ProviderIgnoredSettings {
                    account_id: file.is_none().then(|| account.cloned()).flatten(),
                    open_path: file
                        .as_ref()
                        .map(|file| {
                            guest.as_ref().map_or_else(
                                || Ok(file.clone()),
                                |home| {
                                    let path = home.host_path(std::path::Path::new(file.as_str()));
                                    sidekicks_contracts::free_form_string::FilesystemPath::new(
                                        path.to_string_lossy().into_owned(),
                                    )
                                },
                            )
                        })
                        .transpose()
                        .map_err(internal)?,
                    file,
                    place: sources.place.clone(),
                    message,
                });
            }
        }
        Ok((
            Report {
                person,
                project: project.cloned(),
                home: home.clone(),
                place: sources.place.clone(),
                rules: state.rules,
                sandbox,
            },
            ignored,
        ))
    }
}
