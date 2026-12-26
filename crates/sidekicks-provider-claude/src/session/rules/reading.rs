//! One short process per home and project pair. Claude Code decides which settings apply.
//! No sign-in, messages, personal hooks or tools. The process keeps no conversation.

use std::collections::HashSet;
use std::io;
use std::path::{Path, PathBuf};

use serde::Deserialize;
use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::provider::settings::rules::ProviderIgnoredSettings;
use sidekicks_platforms::{PathRules, distribution_of};
use sidekicks_provider::account::credential_home::is_managed_profile;
use sidekicks_provider::driver::contract::error::{DriverError, read_provider_words};
use sidekicks_provider::driver::contract::rules::{RuleProject, RuleSources};
use sidekicks_provider::spawn_environment::SessionEnvironment;

use super::listing::{Report, Rule};
use super::protected_paths::sandbox_denies;
use super::{
    CLAUDE_SHARED_SETTINGS_FILE, CLAUDE_USER_SETTINGS_FILE, local_settings_path, settings_path,
};
use crate::DESCRIPTOR;
use crate::lifecycle::{ClaudeDriver, internal};
use crate::session::person_files::ClaudePersonFiles;
use crate::session::transport::channel::ClaudeProcessChannel;
use crate::session::transport::control::{
    ClaudeControlRequest, ClaudeSettingsErrorRow, ClaudeSettingsReply,
};
use crate::spawn::environment::{
    ClaudeAccountFolders, ClaudeProcessEnvironmentRequest, ClaudeProcessHome,
    claude_profile_places, compose_claude_person_config_environment,
    compose_claude_process_environment,
};
use crate::spawn::launch::control_only::ClaudeShortProcess;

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

// Every consumer needs an actual rule list, including when it is empty.
async fn read_active_rules(channel: &dyn ClaudeProcessChannel) -> Result<State, DriverError> {
    let answer = channel
        .send_control_request(ClaudeControlRequest::ListPermissionRules {})
        .await?;
    let reply: Reply = serde_json::from_str(
        answer
            .response
            .as_deref()
            .ok_or_else(|| internal(io::Error::other("missing permission rules")))?
            .get(),
    )
    .map_err(internal)?;
    if reply.state.withheld {
        return Err(internal(io::Error::other("Claude Code withheld its rules")));
    }
    Ok(reply.state)
}

/// Confirm the copy received every restriction as a distinct active CLI rule.
/// Return the tools a policy still grants without approval. Fail on an incomplete read.
pub(crate) async fn question_preapprovals(
    channel: &dyn ClaudeProcessChannel,
    restrictions: &[String],
) -> Result<HashSet<String>, DriverError> {
    let state = read_active_rules(channel).await?;
    let denied: HashSet<_> = state.rules.iter().filter_map(Rule::cli_deny).collect();
    if !restrictions
        .iter()
        .all(|rule| denied.contains(rule.as_str()))
    {
        return Err(internal(io::Error::other(
            "Claude Code did not confirm every restriction for the question.",
        )));
    }
    Ok(state
        .rules
        .iter()
        .filter_map(Rule::preapproved_tool)
        .map(str::to_owned)
        .collect())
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
        let mut config_folder = claude_profile_places(base, rules, home).config_folder;
        let person = PathBuf::from(
            rules.join(
                config_folder
                    .to_str()
                    .ok_or_else(|| internal(io::Error::from(io::ErrorKind::InvalidData)))?,
                CLAUDE_USER_SETTINGS_FILE,
            ),
        );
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
        let mut arguments = self
            .launcher
            .compose_isolated_read_arguments(&executable, None)
            .await?;
        arguments.push("--bare".to_owned());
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
            let mut state = read_active_rules(&*short.process).await?;
            let sandbox = if paths {
                let answer = short
                    .process
                    .send_control_request(ClaudeControlRequest::GetSettings {})
                    .await?;
                let settings = ClaudeSettingsReply::read(answer.response.as_deref());
                let denies = sandbox_denies(&settings);
                if let Some(errors) = settings.errors {
                    state.errors.extend(errors.0);
                }
                denies
            } else {
                Vec::new()
            };
            Ok::<_, DriverError>((state, sandbox))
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
            let message = row
                .message
                .as_deref()
                .and_then(read_provider_words)
                .unwrap_or_else(|| {
                    read_provider_words("Claude Code could not read this setting.")
                        .expect("the notice fits a provider failure")
                });
            let file = row
                .file
                .filter(|path| !path.trim().is_empty())
                .map(|path| FilesystemPath::new(files.name_as_person(&path)))
                .transpose()
                .map_err(internal)?;
            ignored.push(ProviderIgnoredSettings {
                account_id: file.is_none().then(|| account.cloned()).flatten(),
                open_path: self
                    .open_settings_file(sources, file.as_ref(), &person, project, rules)
                    .await,
                file,
                place: sources.place.clone(),
                message,
            });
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

    // A diagnostic may name an arbitrary path. Only grant editor access to a known file,
    // using its provider spelling before any translation to a Windows share.
    async fn open_settings_file(
        &self,
        sources: &RuleSources,
        file: Option<&FilesystemPath>,
        person: &Path,
        project: Option<&RuleProject>,
        rules: PathRules,
    ) -> Option<FilesystemPath> {
        let file = file?;
        if !rules.names_complete_location(file.as_str()) {
            return None;
        }
        let path = Path::new(file.as_str());
        let matches = |candidate: &Path| {
            if sources.guest.is_some() {
                PathRules::NATIVE.posix_form(candidate) == file.as_str()
            } else {
                rules.comparable_components(candidate) == rules.comparable_components(path)
            }
        };
        if !matches(person)
            && !project.is_some_and(|project| {
                matches(&local_settings_path(&project.project_folder))
                    || matches(&settings_path(
                        &project.project_folder,
                        CLAUDE_SHARED_SETTINGS_FILE,
                    ))
            })
        {
            return None;
        }
        if let Some(guest) = &sources.guest {
            let translated = guest.host_path(path);
            let original = distribution_of(&translated)?;
            if original.distro != guest.place.distro.as_str()
                || original.linux_path != file.as_str()
                || guest
                    .is_managed_profile(&sources.spawner, path)
                    .await
                    .ok()?
            {
                return None;
            }
            FilesystemPath::new(translated.to_str()?.to_owned()).ok()
        } else if distribution_of(path).is_some()
            || is_managed_profile(&self.sources.data_folder, path)
                .await
                .ok()?
        {
            None
        } else {
            Some(file.clone())
        }
    }
}
