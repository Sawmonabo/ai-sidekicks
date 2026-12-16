//! The standing rules Claude Code holds on this machine, read from its own settings files: the
//! managed settings, the person's own settings file, which every account folder holds a copy of,
//! and each attached project's shared and local ones. A rule is revoked by removing its one entry
//! from the file it sits in, every other byte kept, the person's own file included, so the copy in
//! every account folder follows; a managed rule is never revoked. A file that is absent holds
//! nothing; one that is not a strict JSON object of the shape Claude Code reads is refused.

#![cfg_attr(
    not(test),
    expect(
        dead_code,
        reason = "the settings page's standing rule list and its revoke call these through the \
                  driver"
    )
)]

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use serde_json::{Map, Value};
use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::place::Place;
use sidekicks_contracts::provider::settings::rules::{
    ProviderStandingRule, ProviderStandingRuleId, ProviderStandingRuleRevokeOutcome,
    ProviderStandingRuleScope,
};
use sidekicks_contracts::provider::settings::{
    PROVIDER_RULE_DECISION_MAX_LEN, PROVIDER_RULE_TEXT_MAX_LEN,
};
use sidekicks_contracts::repo::mount::RepoMountId;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_provider::standing_rule_id::mint_standing_rule_id;

use super::{
    CLAUDE_SHARED_SETTINGS_FILE, ClaudeRulesError, local_settings_path, refused,
    remove_list_entries, settings_path,
};
use crate::mcp::config::trust::TRUST_MEMBER;
use crate::mcp::config::{ClaudePersonConfigFiles, PROJECTS_MEMBER};
use crate::session::settings_file::{
    ClaudeSettingsFileError, hold_settings_file, list_managed_settings_files,
    read_claude_settings_json, refuse_unread_settings,
};

// The `permissions` lists a standing rule sits in, each named as Claude Code names its decision.
const STANDING_RULE_LISTS: [&str; 3] = ["allow", "deny", "ask"];

/// A Claude Code home the rules are read from: its folder and the environment a Claude Code
/// process there starts in, whose `CLAUDE_CONFIG_DIR` can move its settings file.
pub(crate) struct ClaudeRuleHome<'a> {
    /// The home folder.
    pub(crate) home: &'a Path,
    /// The environment Claude Code starts in there.
    pub(crate) environment: &'a [(String, String)],
}

/// One attached project and the folder its settings files are read at.
pub(crate) struct ClaudeRuleProject<'a> {
    /// The project.
    pub(crate) repo_mount_id: RepoMountId,
    /// The project's folder, which holds its `.claude` folder.
    pub(crate) folder: &'a Path,
}

/// Where Claude Code's standing rules and protected paths are read, all in one place; the caller
/// supplies every list.
pub(crate) struct ClaudeRuleListingSources<'a> {
    /// The folder of Claude Code's managed settings, which rank above every other file and hold
    /// for every account and project; `None` where the system names none.
    pub(crate) managed_settings_folder: Option<&'a Path>,
    /// The person's own home, whose settings file holds their user-level rules.
    pub(crate) person: ClaudeRuleHome<'a>,
    /// The process's account config, where Claude Code records project trust.
    pub(crate) account_config: &'a Path,
    /// The attached projects.
    pub(crate) projects: &'a [ClaudeRuleProject<'a>],
    /// The place the files are in; absent on a computer without a WSL 2 distribution.
    pub(crate) place: Option<&'a Place>,
}

// One listed rule with where its revoke edits it: the file it sits in and its list.
struct ListedRule {
    rule: ProviderStandingRule,
    file: PathBuf,
    list: &'static str,
}

// One settings file a standing rule can sit in, with its scope, none for a managed file.
struct RuleFile {
    scope: Option<ProviderStandingRuleScope>,
    file: PathBuf,
    accepts_allow: bool,
}

/// Every entry of `permissions.allow`, `deny` and `ask` in the managed settings, under no scope,
/// the person's own settings file, read once for every account, and each project's shared and
/// local ones, with repository grants only where Claude Code records trust. Fails if a file or
/// the managed drop-in folder cannot be read, a file is not a strict JSON object of Claude Code's
/// shape, or an entry does not fit the list.
pub(crate) async fn list_claude_standing_rules(
    sources: &ClaudeRuleListingSources<'_>,
) -> Result<Vec<ProviderStandingRule>, ClaudeRulesError> {
    Ok(list_rules(sources)
        .await?
        .into_iter()
        .map(|listed| listed.rule)
        .collect())
}

/// Removes the one rule `rule_id` names from its list in the file it sits in, every other entry
/// and key kept; `AlreadyAbsent` when no listed rule has the id or the file no longer holds it.
/// Fails as the listing fails, with `RuleInUneditedFile` for a rule of the managed settings, which
/// the daemon never edits, or as the file cannot be edited or written.
pub(crate) async fn revoke_claude_standing_rule(
    sources: &ClaudeRuleListingSources<'_>,
    rule_id: &ProviderStandingRuleId,
) -> Result<ProviderStandingRuleRevokeOutcome, ClaudeRulesError> {
    let Some(listed) = list_rules(sources)
        .await?
        .into_iter()
        .find(|listed| &listed.rule.rule_id == rule_id)
    else {
        return Ok(ProviderStandingRuleRevokeOutcome::AlreadyAbsent);
    };
    if listed.rule.scope.is_none() {
        return Err(ClaudeRulesError::RuleInUneditedFile { path: listed.file });
    }
    let revoked = listed.rule.text.as_str();
    let hold = hold_settings_file(&listed.file).await?;
    if remove_list_entries(&hold, listed.list, |entry| entry == revoked).await? {
        Ok(ProviderStandingRuleRevokeOutcome::Revoked)
    } else {
        Ok(ProviderStandingRuleRevokeOutcome::AlreadyAbsent)
    }
}

// Every rule of every rule file, each once.
async fn list_rules(
    sources: &ClaudeRuleListingSources<'_>,
) -> Result<Vec<ListedRule>, ClaudeRulesError> {
    let mut listed = Vec::new();
    let mut listed_ids = HashSet::new();
    for rule_file in rule_files(sources).await? {
        let Some(settings) = read_strict_settings(&rule_file.file).await? else {
            continue;
        };
        let source_path = filesystem_path(&rule_file.file)?;
        for list in STANDING_RULE_LISTS {
            if list == "allow" && !rule_file.accepts_allow {
                continue;
            }
            for text in read_string_list(&settings, &["permissions"], list, &rule_file.file)? {
                let rule_id = mint_standing_rule_id(
                    sources.place,
                    &source_path,
                    rule_file.scope.as_ref(),
                    list,
                    text,
                );
                if !listed_ids.insert(rule_id.clone()) {
                    continue;
                }
                listed.push(ListedRule {
                    rule: ProviderStandingRule {
                        rule_id,
                        scope: rule_file.scope.clone(),
                        place: sources.place.cloned(),
                        source_path: source_path.clone(),
                        decision: FreeFormText::<PROVIDER_RULE_DECISION_MAX_LEN>::new(
                            list.to_owned(),
                        )
                        .expect("each list name is a short word"),
                        text: rule_text(text, &rule_file.file)?,
                    },
                    file: rule_file.file.clone(),
                    list,
                });
            }
        }
    }
    Ok(listed)
}

// The managed settings files, then the person's own settings file, then each project's shared and
// local ones. Fails where the managed drop-in folder cannot be listed.
async fn rule_files(
    sources: &ClaudeRuleListingSources<'_>,
) -> Result<Vec<RuleFile>, ClaudeRulesError> {
    let mut files: Vec<RuleFile> = read_managed_settings_files(sources)
        .await?
        .into_iter()
        .map(|file| RuleFile {
            scope: None,
            file,
            accepts_allow: true,
        })
        .collect();
    files.push(RuleFile {
        scope: Some(ProviderStandingRuleScope::PersonHome {}),
        file: resolve_home_settings(&sources.person).await,
        accepts_allow: true,
    });
    let account = read_strict_settings(sources.account_config).await?;
    for project in sources.projects {
        let key = filesystem_path(project.folder)?;
        let record = account
            .as_ref()
            .and_then(|config| config.get(PROJECTS_MEMBER))
            .and_then(|projects| projects.get(key.as_str()));
        let is_trusted =
            record.and_then(|project| project.get(TRUST_MEMBER)) == Some(&Value::Bool(true));
        // Claude Code also gates local grants once it reports that file tracked by Git.
        let is_tracked = record.and_then(|project| project.get("localSettingsSeenGitTracked"))
            == Some(&Value::Bool(true));
        let [shared, local] = project_settings_files(project.folder);
        for (file, accepts_allow) in [(shared, is_trusted), (local, is_trusted || !is_tracked)] {
            files.push(RuleFile {
                scope: Some(ProviderStandingRuleScope::Project {
                    repo_mount_id: project.repo_mount_id,
                }),
                accepts_allow,
                file,
            });
        }
    }
    Ok(files)
}

/// The managed settings files in the order Claude Code applies them, none where the system names
/// no managed folder. Fails with `Read` where the drop-in folder cannot be listed.
pub(super) async fn read_managed_settings_files(
    sources: &ClaudeRuleListingSources<'_>,
) -> Result<Vec<PathBuf>, ClaudeRulesError> {
    let Some(folder) = sources.managed_settings_folder else {
        return Ok(Vec::new());
    };
    let mut failures = Vec::new();
    let files = list_managed_settings_files(folder, &mut failures).await;
    refuse_unread_settings(failures)?;
    Ok(files)
}

/// The settings file Claude Code reads for a home, under `CLAUDE_CONFIG_DIR` where it is set.
pub(super) async fn resolve_home_settings(home: &ClaudeRuleHome<'_>) -> PathBuf {
    ClaudePersonConfigFiles::resolve(home.environment, home.home)
        .await
        .user_settings
}

/// A project's shared and local settings files.
pub(super) fn project_settings_files(folder: &Path) -> [PathBuf; 2] {
    [
        settings_path(folder, CLAUDE_SHARED_SETTINGS_FILE),
        local_settings_path(folder),
    ]
}

/// The settings object of `file`, `None` where the daemon cannot read it, as Claude Code cannot.
/// Refuses a file that is not strict JSON or whose root is not an object.
pub(super) async fn read_strict_settings(
    file: &Path,
) -> Result<Option<Map<String, Value>>, ClaudeSettingsFileError> {
    let read =
        read_claude_settings_json(file)
            .await
            .map_err(|failure| ClaudeSettingsFileError::Read {
                path: file.to_path_buf(),
                failure,
            })?;
    let Some(parsed) = read else {
        return Ok(None);
    };
    let Ok(Value::Object(settings)) = parsed else {
        return Err(refused(file));
    };
    Ok(Some(settings))
}

/// The string entries of `list` in the object `objects` lead to in `settings`, none where a key is
/// missing; refuses a member on the way that is not an object, or a list that is not an array.
pub(super) fn read_string_list<'settings>(
    settings: &'settings Map<String, Value>,
    objects: &[&str],
    list: &str,
    file: &Path,
) -> Result<Vec<&'settings str>, ClaudeSettingsFileError> {
    let mut object = settings;
    for key in objects {
        match object.get(*key) {
            Some(Value::Object(member)) => object = member,
            Some(_) => return Err(refused(file)),
            None => return Ok(Vec::new()),
        }
    }
    match object.get(list) {
        Some(Value::Array(entries)) => Ok(entries.iter().filter_map(Value::as_str).collect()),
        Some(_) => Err(refused(file)),
        None => Ok(Vec::new()),
    }
}

/// A rule's text or pattern as the wire carries it; fails with `Unlistable`, keeping the bound it
/// broke, for one it cannot carry.
pub(super) fn rule_text(
    text: &str,
    file: &Path,
) -> Result<FreeFormText<PROVIDER_RULE_TEXT_MAX_LEN>, ClaudeRulesError> {
    FreeFormText::new(text.to_owned()).map_err(|failure| ClaudeRulesError::Unlistable {
        path: file.to_path_buf(),
        failure,
    })
}

/// A settings file's path as the wire carries it; fails with `Unlistable` for one it cannot carry.
pub(super) fn filesystem_path(file: &Path) -> Result<FilesystemPath, ClaudeRulesError> {
    FilesystemPath::new(file.to_string_lossy().into_owned()).map_err(|failure| {
        ClaudeRulesError::Unlistable {
            path: file.to_path_buf(),
            failure,
        }
    })
}

#[cfg(test)]
mod tests;
