//! Claude Code supplies the active permissions. Settings files are opened only to identify the
//! source within a tier and to remove one exact entry under its file lock.

use std::collections::HashSet;
use std::io;
use std::path::{Path, PathBuf};

use futures::future::BoxFuture;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::place::Place;
use sidekicks_contracts::provider::settings::rules::{
    ProviderIgnoredSettings, ProviderProtectedPath, ProviderRuleEffect, ProviderStandingRule,
    ProviderStandingRuleId, ProviderStandingRuleRevokeOutcome, ProviderStandingRuleScope,
};
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_platforms::PathRules;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::contract::rules::{
    GuestFileServices, ProviderRules, RuleFileRequest, RuleProject, RuleReading, RuleRefusal,
    RuleRevoke, RuleSources,
};
use sidekicks_provider::port::repository_reader::RepositoryReader;
use sidekicks_provider::standing_rule_id::mint_standing_rule_id;
use uuid::Uuid;

use super::protected_paths::{SandboxDeny, deny_pattern};
use super::{
    CLAUDE_SHARED_SETTINGS_FILE, list_claude_local_settings_files, remove_list_entries,
    settings_path,
};
use crate::DESCRIPTOR;
use crate::delivery::requests::answers::{claude_project_folder, read_claude_repository};
use crate::lifecycle::{ClaudeDriver, internal};
use crate::session::hook_listing::pick_source_file;
use crate::session::settings_file::{
    hold_settings_file, read_claude_managed_settings, read_claude_settings_files,
};
use crate::session::transport::control::{
    LOCAL_SETTINGS_SOURCE, POLICY_SETTINGS_SOURCE, PROJECT_SETTINGS_SOURCE, USER_SETTINGS_SOURCE,
};

/// Effective rules and the folders used to identify their settings files.
#[derive(Serialize, Deserialize)]
pub(crate) struct Report {
    pub(super) home: PathBuf,
    pub(super) person: PathBuf,
    pub(super) place: Option<Place>,
    pub(super) project: Option<RuleProject>,
    pub(super) rules: Vec<Rule>,
    pub(super) sandbox: Vec<SandboxDeny>,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Rule {
    behavior: String,
    source: String,
    #[serde(rename = "rule")]
    text: String,
    description: Option<Description>,
    editability: String,
    #[serde(default)]
    not_in_effect: bool,
}

impl Rule {
    /// A restriction held by the command line, including initialize delivery.
    pub(super) fn cli_deny(&self) -> Option<&str> {
        (!self.not_in_effect && self.source == "cliArg" && self.behavior == "deny")
            .then_some(self.text.as_str())
    }

    /// The tool whose calls might run under a standing grant in dontAsk mode.
    pub(super) fn preapproved_tool(&self) -> Option<&str> {
        if self.not_in_effect || self.behavior != "allow" {
            return None;
        }
        Some(
            self.text
                .split_once('(')
                .map_or(self.text.as_str(), |(tool, _)| tool)
                .trim(),
        )
    }
}

#[derive(Serialize, Deserialize)]
struct Description {
    prefix: String,
    emphasis: Option<String>,
    suffix: Option<String>,
}

#[derive(Serialize, Deserialize, Default)]
struct Listing {
    rules: Vec<ProviderStandingRule>,
    paths: Vec<ProviderProtectedPath>,
    ignored: Vec<ProviderIgnoredSettings>,
    revoked: bool,
}

/// A request handled beside the session's files in the distribution.
#[derive(Serialize, Deserialize)]
pub(crate) enum Request {
    /// Perform a session operation using the guest's filesystem.
    Session(crate::session::distribution::Request),
    /// Check whether the usage limits lookup failed because sign-in was refused.
    LimitsSignInRefusal(Uuid),
    /// Attribute effective rules to files, optionally revoking one by id.
    Read(Report, Option<ProviderStandingRuleId>),
    /// Apply the requested project rule change.
    Project(super::project::Edit),
}

impl ProviderRules for ClaudeDriver {
    fn path_enforcement(&self) -> &'static str {
        "Claude Code's deny rules hold at all five permission levels, bypass permissions included."
    }

    fn rule_effect(&self) -> ProviderRuleEffect {
        ProviderRuleEffect::NextToolCall
    }

    fn list_standing_rules(
        &self,
        sources: RuleSources,
    ) -> BoxFuture<'_, Result<RuleReading<ProviderStandingRule>, DriverError>> {
        Box::pin(async move {
            let listing = self.list_rules(&sources, None, false).await?;
            Ok(RuleReading {
                rows: listing.rules,
                ignored: listing.ignored,
            })
        })
    }

    fn revoke_standing_rule(
        &self,
        sources: RuleSources,
        id: ProviderStandingRuleId,
    ) -> BoxFuture<'_, Result<RuleRevoke, DriverError>> {
        Box::pin(async move {
            let listing = self.list_rules(&sources, Some(&id), false).await?;
            if !listing.revoked {
                return Ok(RuleRevoke::from_read(
                    ProviderStandingRuleRevokeOutcome::AlreadyAbsent,
                    &listing.ignored,
                ));
            }
            let after = self.list_rules(&sources, None, false).await?;
            if after.rules.iter().any(|rule| rule.rule_id == id) {
                return Err(
                    RuleRefusal::Refused("Claude Code still lists this rule.".into()).into(),
                );
            }
            Ok(RuleRevoke::Confirmed(
                ProviderStandingRuleRevokeOutcome::Revoked,
            ))
        })
    }

    fn list_protected_paths(
        &self,
        sources: RuleSources,
    ) -> BoxFuture<'_, Result<RuleReading<ProviderProtectedPath>, DriverError>> {
        Box::pin(async move {
            let listing = self.list_rules(&sources, None, true).await?;
            Ok(RuleReading {
                rows: listing.paths,
                ignored: listing.ignored,
            })
        })
    }
}

impl ClaudeDriver {
    async fn list_rules(
        &self,
        sources: &RuleSources,
        revoke: Option<&ProviderStandingRuleId>,
        paths: bool,
    ) -> Result<Listing, DriverError> {
        let mut listing = Listing::default();
        let mut seen = HashSet::new();
        // An account loads the person's settings copy. Pair projects with account homes first
        // so the process sees the same project trust as a session.
        let count = sources.projects.len().max(sources.accounts.len() + 1);
        for index in 0..count {
            let account = sources.accounts.get(index).or_else(|| {
                if index > sources.accounts.len() {
                    sources.accounts.first()
                } else {
                    None
                }
            });
            let project = sources.projects.get(index);
            let (report, ignored) = self.read_rules(sources, account, project, paths).await?;
            for row in ignored {
                if !listing.ignored.contains(&row) {
                    listing.ignored.push(row);
                }
            }
            let result: Listing = if let Some(guest) = &sources.guest {
                RuleFileRequest::send(
                    &sources.spawner,
                    guest,
                    DESCRIPTOR.provider_id(),
                    &Request::Read(report, revoke.cloned()),
                )
                .await?
            } else {
                let repositories = self
                    .sources
                    .ports
                    .repositories
                    .require_port()
                    .map_err(internal)?;
                report.list(&**repositories, revoke).await?
            };
            if result.revoked {
                return Ok(result);
            }
            listing.rules.extend(
                result
                    .rules
                    .into_iter()
                    .filter(|row| seen.insert(row.rule_id.clone())),
            );
            for path in result.paths {
                if !listing.paths.contains(&path) {
                    listing.paths.push(path);
                }
            }
        }
        Ok(listing)
    }
}

type SettingsFiles = Vec<(PathBuf, Map<String, Value>)>;

#[derive(Default)]
struct Attribution {
    managed: SettingsFiles,
    local: SettingsFiles,
    shared: Option<PathBuf>,
}

impl Report {
    async fn attribution(
        &self,
        repositories: &dyn RepositoryReader,
    ) -> Result<Attribution, RuleRefusal> {
        let mut files = Attribution::default();
        let references = |tier| {
            self.rules.iter().any(|rule| rule.source == tier)
                || self.sandbox.iter().any(|deny| deny.source == tier)
        };
        if references(POLICY_SETTINGS_SOURCE)
            && let Some(folder) = DESCRIPTOR.managed_settings_folder()
        {
            let read = read_claude_managed_settings(&folder).await;
            if read.failures.is_empty() {
                files.managed = read.files;
            }
        }
        if let Some(project) = &self.project {
            let folder = &project.project_folder;
            files.shared = Some(settings_path(folder, CLAUDE_SHARED_SETTINGS_FILE));
            if references(LOCAL_SETTINGS_SOURCE) {
                let reading = read_claude_repository(repositories, folder)
                    .await
                    .map_err(|error| RuleRefusal::Refused(error.to_string()))?;
                let candidates = list_claude_local_settings_files(
                    &claude_project_folder(folder, reading.as_ref()),
                    &self.home,
                    PathRules::NATIVE,
                );
                let read = read_claude_settings_files(candidates).await;
                if read.failures.is_empty() {
                    files.local = read.files;
                }
            }
        }
        Ok(files)
    }

    async fn list(
        &self,
        repositories: &dyn RepositoryReader,
        revoke: Option<&ProviderStandingRuleId>,
    ) -> Result<Listing, RuleRefusal> {
        let files = self.attribution(repositories).await?;
        self.list_from(&files, revoke).await
    }

    async fn list_from(
        &self,
        files: &Attribution,
        revoke: Option<&ProviderStandingRuleId>,
    ) -> Result<Listing, RuleRefusal> {
        let mut result = Listing::default();
        for rule in &self.rules {
            if rule.not_in_effect {
                continue;
            }
            let Some(origin) = self.origin(files, &rule.source, |settings| {
                holds(settings, &["permissions", &rule.behavior], &rule.text)
            })?
            else {
                continue;
            };
            let rule_id = mint_standing_rule_id(
                self.place.as_ref(),
                origin.file.as_ref(),
                origin.scope.as_ref(),
                &rule.behavior,
                &rule.text,
            );
            if Some(&rule_id) == revoke {
                if rule.editability != "persistent" || origin.scope.is_none() {
                    return Err(RuleRefusal::Uneditable);
                }
                let path = origin.file.as_ref().ok_or(RuleRefusal::Uneditable)?;
                let hold = hold_settings_file(Path::new(path.as_str()))
                    .await
                    .map_err(|error| RuleRefusal::Refused(error.to_string()))?;
                result.revoked =
                    remove_list_entries(&hold, &rule.behavior, |entry| entry == rule.text)
                        .await
                        .map_err(|error| RuleRefusal::Refused(error.to_string()))?;
                return Ok(result);
            }
            if rule.behavior == "deny"
                && let Some(pattern) = deny_pattern(&rule.text)
            {
                result.paths.push(origin.path(pattern, self.place.clone())?);
            }
            let description = rule.description.as_ref().map(|text| {
                format!(
                    "{}{}{}",
                    text.prefix,
                    text.emphasis.as_deref().unwrap_or_default(),
                    text.suffix.as_deref().unwrap_or_default()
                )
            });
            result.rules.push(ProviderStandingRule {
                rule_id,
                place: self.place.clone(),
                source_path: origin.file,
                scope: origin.scope,
                decision: FreeFormText::new(rule.behavior.clone()).map_err(too_long)?,
                text: FreeFormText::new(rule.text.clone()).map_err(too_long)?,
                description: description
                    .map(FreeFormText::new)
                    .transpose()
                    .map_err(too_long)?,
            });
        }
        for deny in &self.sandbox {
            if let Some(origin) = self.origin(files, &deny.source, |settings| {
                holds(
                    settings,
                    &["sandbox", "filesystem", &deny.list],
                    &deny.pattern,
                )
            })? {
                result
                    .paths
                    .push(origin.path(&deny.pattern, self.place.clone())?);
            }
        }
        Ok(result)
    }

    fn origin(
        &self,
        files: &Attribution,
        source: &str,
        contains: impl Fn(&Map<String, Value>) -> bool,
    ) -> Result<Option<Origin>, RuleRefusal> {
        let (scope, file) = match source {
            USER_SETTINGS_SOURCE => (
                Some(ProviderStandingRuleScope::PersonHome {}),
                Some(self.person.as_path()),
            ),
            PROJECT_SETTINGS_SOURCE | LOCAL_SETTINGS_SOURCE => {
                let Some(project) = &self.project else {
                    return Ok(None);
                };
                let file = if source == PROJECT_SETTINGS_SOURCE {
                    files.shared.as_deref()
                } else {
                    pick_source_file(&files.local, true, contains)
                };
                (
                    Some(ProviderStandingRuleScope::Project {
                        repo_mount_id: project.repo_mount_id,
                    }),
                    file,
                )
            }
            POLICY_SETTINGS_SOURCE => (None, pick_source_file(&files.managed, false, contains)),
            _ => return Ok(None),
        };
        let file = file
            .map(|path| FilesystemPath::new(path.to_string_lossy().into_owned()))
            .transpose()
            .map_err(too_long)?;
        Ok(Some(Origin { scope, file }))
    }
}

struct Origin {
    scope: Option<ProviderStandingRuleScope>,
    file: Option<FilesystemPath>,
}

impl Origin {
    fn path(
        &self,
        pattern: &str,
        place: Option<Place>,
    ) -> Result<ProviderProtectedPath, RuleRefusal> {
        let pattern = FreeFormText::new(pattern.to_owned()).map_err(too_long)?;
        let project = match &self.scope {
            Some(ProviderStandingRuleScope::Project { repo_mount_id }) => Some(*repo_mount_id),
            _ => None,
        };
        Ok(match (&self.file, project) {
            (Some(file), Some(repo_mount_id)) => ProviderProtectedPath::Project {
                pattern,
                source_path: file.clone(),
                repo_mount_id,
            },
            (Some(file), None) => ProviderProtectedPath::Global {
                pattern,
                place,
                source_path: file.clone(),
            },
            (None, repo_mount_id) => ProviderProtectedPath::Managed {
                pattern,
                repo_mount_id,
            },
        })
    }
}

fn holds(settings: &Map<String, Value>, keys: &[&str], text: &str) -> bool {
    crate::session::settings_file::find_claude_setting(settings, keys)
        .and_then(Value::as_array)
        .is_some_and(|entries| entries.iter().any(|entry| entry.as_str() == Some(text)))
}

fn too_long(error: sidekicks_contracts::wire::text::TextError) -> RuleRefusal {
    RuleRefusal::Refused(error.to_string())
}

/// Names settings sources and edits the same Linux files Claude Code read in the distribution.
pub fn serve_rule_files(
    services: GuestFileServices,
    input: Value,
) -> BoxFuture<'static, io::Result<Result<Value, RuleRefusal>>> {
    Box::pin(async move {
        match serde_json::from_value(input)? {
            Request::Session(request) => request.serve(services).await.map(Ok),
            Request::LimitsSignInRefusal(id) => {
                let refused =
                    crate::account::limits::guest_sign_in_refusal(&services.spawner, id).await?;
                Ok(Ok(Value::Bool(refused)))
            }
            Request::Read(report, revoke) => {
                match report.list(&*services.repositories, revoke.as_ref()).await {
                    Ok(listing) => Ok(Ok(serde_json::to_value(listing)?)),
                    Err(error) => Ok(Err(error)),
                }
            }
            Request::Project(edit) => {
                let present = edit
                    .apply(&*services.repositories)
                    .await
                    .map_err(io::Error::other)?;
                Ok(Ok(Value::Bool(present)))
            }
        }
    })
}

#[cfg(test)]
mod tests;
