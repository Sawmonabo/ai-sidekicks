//! The standing rules Codex holds on this machine, one row per rule call in each rule file Codex
//! reads, shown as the file writes it, and a rule taken back out of the file that holds it. The
//! rule folders are the ones each home's own service reports for no working folder and for each
//! attached project. Codex reads its rules when a conversation starts, so a revoke applies to
//! conversations started after it.

use std::collections::HashMap;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::place::Place;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::provider::settings::rules::{
    ProviderIgnoredSettings, ProviderStandingRule, ProviderStandingRuleId,
    ProviderStandingRuleRevokeOutcome, ProviderStandingRuleScope,
};
use sidekicks_contracts::provider::settings::{
    PROVIDER_RULE_DECISION_MAX_LEN, PROVIDER_RULE_TEXT_MAX_LEN,
};
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_platforms::PathRules;
use sidekicks_provider::driver::contract::error::read_provider_words;
pub(super) use sidekicks_provider::driver::contract::rules::RuleProject as CodexRuleProject;
use sidekicks_provider::driver::contract::rules::RuleReading as StandingRules;
use sidekicks_provider::standing_rule_id::mint_standing_rule_id;

use super::check::{RuleChecker, Verdict};
use super::evaluator::{RuleCall, rule_calls};
use super::file_holds::hold_codex_rule_files;
use super::loading::{CodexRuleFolder, RuleFileOrigin, RuleFileText, read_rule_file_texts};
use super::removal::{RuleFileEdit, remove_rule_calls};
use super::{CodexRuleSources, CodexRulesError, ListingSource, read_if_present};

/// A settings home and its installation search root.
#[derive(Serialize, Deserialize)]
pub(crate) struct CodexRuleAccountHome {
    /// The account.
    pub(crate) account_id: Option<ProviderAccountId>,
    /// The home used to resolve the installed program.
    pub(crate) home_folder: PathBuf,
}

/// The homes and projects whose settings hold this machine's Codex standing rules and protected
/// paths, as the caller lists them.
pub(crate) struct CodexRuleListingSources<'a> {
    /// Every account home.
    pub(crate) account_homes: &'a [CodexRuleAccountHome],
    /// Every attached project.
    pub(crate) projects: &'a [CodexRuleProject],
    /// The place the files are in; absent on a computer without a WSL 2 distribution.
    pub(crate) place: Option<&'a Place>,
    /// How that place spells paths.
    pub(crate) path_rules: PathRules,
}

// A listed rule with its file, the folder that file is in, that file's text as read, every place
// the text writes it, and the read it was first listed in.
struct ListedRule {
    rule: ProviderStandingRule,
    file: PathBuf,
    selected: Option<PathBuf>,
    origin: RuleFileOrigin,
    file_text: Arc<str>,
    spans: Vec<Range<usize>>,
    reading: RuleReading,
}

// One read of the rule files Codex loads together: one account home's for no working folder, or for
// the project `project_index` names.
#[derive(Clone, Copy)]
struct RuleReading {
    home_index: usize,
    project_index: Option<usize>,
}

// The rule folders one account home's service reports: for no working folder, then for each
// attached project's folder, in the projects' order.
#[derive(Clone, Serialize, Deserialize)]
pub(super) struct HomeRuleFolders {
    pub(super) home: Vec<CodexRuleFolder>,
    pub(super) projects: Vec<Vec<CodexRuleFolder>>,
}

// The rules listed so far, each id once, with where each sits in the list.
#[derive(Default)]
struct RuleListing<'a> {
    checker: Option<&'a RuleChecker>,
    ignored: Vec<ProviderIgnoredSettings>,
    rules: Vec<ListedRule>,
    positions: HashMap<ProviderStandingRuleId, usize>,
    snapshots: HashMap<PathBuf, Snapshot>,
}

struct Snapshot {
    selected: Option<PathBuf>,
    legacy: bool,
    text: Arc<str>,
    calls: Vec<RuleCall>,
}

// The revoke of `rule_id` over the rule folders each home's service reported.
pub(super) async fn revoke_listed_rule(
    sources: &CodexRuleListingSources<'_>,
    folders: &[HomeRuleFolders],
    rule_id: &ProviderStandingRuleId,
    checker: &RuleChecker,
) -> Result<ProviderStandingRuleRevokeOutcome, CodexRulesError> {
    let Some(found) = find_rule(sources, folders, rule_id).await? else {
        return Ok(ProviderStandingRuleRevokeOutcome::AlreadyAbsent);
    };
    if found.origin == RuleFileOrigin::System {
        return Err(CodexRulesError::RuleInUneditedFile { path: found.file });
    }
    let hold = hold_codex_rule_files([(found.file.clone(), found.selected.clone())])
        .await?
        .hold(&found.file);
    // Only the one file is read again under the hold; the rules are listed again only where it
    // changed since the listing, so the places taken out are those of the file as it stands.
    let current = read_if_present(&found.file, found.selected.as_deref(), found.origin).await?;
    let listed = if current.as_deref() == Some(&*found.file_text) {
        found
    } else {
        match find_rule(sources, folders, rule_id).await? {
            Some(listed) if listed.file == hold.file() && listed.selected == found.selected => {
                listed
            }
            Some(listed) => {
                return Err(CodexRulesError::RevokeRefused {
                    path: listed.file,
                    reason: "The rule file changed.".to_owned(),
                    failure: None,
                });
            }
            None => return Ok(ProviderStandingRuleRevokeOutcome::AlreadyAbsent),
        }
    };
    let edit = RuleFileEdit {
        hold,
        selected: listed.selected,
        text: listed.file_text.to_string(),
        spans: listed.spans.clone(),
    };
    remove_rule_calls(
        &reading_sources(sources, folders, listed.reading),
        checker,
        vec![edit],
    )
    .await?;
    Ok(ProviderStandingRuleRevokeOutcome::Revoked)
}

impl RuleListing<'_> {
    // Run the provider once per distinct file for a list, never to locate
    // the old spans during a revoke. Its only check is the edited file.
    async fn snapshot(
        &mut self,
        file: &RuleFileText,
        sources: &CodexRuleSources<'_>,
        place: Option<&Place>,
    ) -> Result<(), CodexRulesError> {
        if let Some(snapshot) = self.snapshots.get(&file.path) {
            if snapshot.selected != file.selected
                || snapshot.text.as_ref() != file.text
                || snapshot.legacy != file.legacy
            {
                return Err(CodexRulesError::RevokeRefused {
                    path: file.path.clone(),
                    reason: "The rule file changed between reads.".to_owned(),
                    failure: None,
                });
            }
            return Ok(());
        }
        let source = file.source();
        let verdict = match self.checker {
            Some(checker) => Some(
                checker
                    .check(sources.home_folder, &file.path, &source)
                    .await,
            ),
            None => None,
        };
        let (calls, notice) = if let Some(Verdict::Refused(reason)) = verdict {
            (Vec::new(), Some(reason))
        } else {
            let mut notice = matches!(verdict, Some(Verdict::Unavailable))
                .then(|| "Codex rule check unavailable".to_owned());
            let calls = rule_calls(&source).await?.unwrap_or_else(|| {
                notice.get_or_insert_with(|| "Rule locations unavailable".to_owned());
                Vec::new()
            });
            (calls, notice)
        };
        if let Some(reason) = notice {
            self.ignored.push(file_notice(&file.path, place, &reason)?);
        }
        self.snapshots.insert(
            file.path.clone(),
            Snapshot {
                selected: file.selected.clone(),
                legacy: file.legacy,
                text: Arc::from(file.text.as_str()),
                calls,
            },
        );
        Ok(())
    }

    // Adds every rule call of the files `reading` loads whose folder `scope_of` lists, each under
    // the scope it gives, `None` for a rule that holds under no scope.
    async fn collect<'scope>(
        &mut self,
        sources: &CodexRuleListingSources<'_>,
        folders: &[HomeRuleFolders],
        reading: RuleReading,
        scope_of: impl Fn(RuleFileOrigin) -> Option<Option<&'scope ProviderStandingRuleScope>>,
    ) -> Result<(), CodexRulesError> {
        let reading_sources = reading_sources(sources, folders, reading);
        let files = read_rule_file_texts(&reading_sources).await?;
        for file in files {
            let Some(scope) = scope_of(file.origin) else {
                continue;
            };
            let source_path = listable_path(&file.path)?;
            let read_from = ListingSource::File(file.path.clone());
            self.snapshot(&file, &reading_sources, sources.place)
                .await?;
            let Snapshot {
                text: file_text,
                calls,
                ..
            } = &self.snapshots[&file.path];
            for call in calls {
                let text = file_text
                    .get(call.span.clone())
                    .expect("a call's place lies in the text its file was parsed from");
                let rule_id = mint_standing_rule_id(
                    sources.place,
                    Some(&source_path),
                    scope,
                    &call.decision,
                    text,
                );
                // The id holds the file, so a rule listed before is in this file: written twice
                // in it, a system file read again beside another home, or a project's file read
                // again beside another home.
                if let Some(&position) = self.positions.get(&rule_id) {
                    let listed = &mut self.rules[position];
                    if !listed.spans.contains(&call.span) {
                        listed.spans.push(call.span.clone());
                    }
                    continue;
                }
                // Never truncate a call and let Revoke remove more than was shown.
                let (Ok(decision), Ok(text)) = (
                    listable_text::<PROVIDER_RULE_DECISION_MAX_LEN>(
                        &read_from,
                        call.decision.clone(),
                    ),
                    listable_text::<PROVIDER_RULE_TEXT_MAX_LEN>(&read_from, text.to_owned()),
                ) else {
                    if !self
                        .ignored
                        .iter()
                        .any(|row| row.file.as_ref() == Some(&source_path))
                    {
                        self.ignored.push(file_notice(
                            &file.path,
                            sources.place,
                            "Some rules cannot be displayed",
                        )?);
                    }
                    continue;
                };
                let rule = ProviderStandingRule {
                    rule_id: rule_id.clone(),
                    scope: scope.cloned(),
                    place: sources.place.cloned(),
                    source_path: Some(source_path.clone()),
                    description: None,
                    decision,
                    text,
                };
                self.positions.insert(rule_id, self.rules.len());
                self.rules.push(ListedRule {
                    rule,
                    file: file.path.clone(),
                    origin: file.origin,
                    selected: file.selected.clone(),
                    file_text: Arc::clone(file_text),
                    spans: vec![call.span.clone()],
                    reading,
                });
            }
        }
        Ok(())
    }
}

fn file_notice(
    path: &Path,
    place: Option<&Place>,
    reason: &str,
) -> Result<ProviderIgnoredSettings, CodexRulesError> {
    Ok(ProviderIgnoredSettings {
        file: Some(listable_path(path)?),
        open_path: None,
        account_id: None,
        place: place.cloned(),
        message: read_provider_words(reason).expect("rule file notices are nonempty"),
    })
}

/// Lists every rule as written in its file, with repeated calls listed once.
pub(super) async fn list_codex_standing_rules(
    sources: &CodexRuleListingSources<'_>,
    folders: &[HomeRuleFolders],
    checker: &RuleChecker,
) -> Result<StandingRules<ProviderStandingRule>, CodexRulesError> {
    let listing = list_rules(sources, folders, Some(checker)).await?;
    Ok(StandingRules {
        rows: listing.rules.into_iter().map(|row| row.rule).collect(),
        ignored: listing.ignored,
    })
}

// Gather each scope in layer order. Repeated system or project files
// share the same checked snapshot across account readings.
async fn list_rules<'a>(
    sources: &CodexRuleListingSources<'_>,
    folders: &[HomeRuleFolders],
    checker: Option<&'a RuleChecker>,
) -> Result<RuleListing<'a>, CodexRulesError> {
    let mut listing = RuleListing {
        checker,
        ..RuleListing::default()
    };
    let personal = ProviderStandingRuleScope::PersonHome {};
    for (home_index, home) in sources.account_homes.iter().enumerate() {
        let home_scope = home
            .account_id
            .clone()
            .map_or(ProviderStandingRuleScope::PersonHome {}, |account_id| {
                ProviderStandingRuleScope::AccountHome { account_id }
            });
        let reading = RuleReading {
            home_index,
            project_index: None,
        };
        listing
            .collect(sources, folders, reading, |origin| match origin {
                RuleFileOrigin::System => Some(None),
                RuleFileOrigin::Home => Some(Some(&home_scope)),
                RuleFileOrigin::Personal => Some(Some(&personal)),
                RuleFileOrigin::Project => None,
            })
            .await?;
    }
    for (project_index, project) in sources.projects.iter().enumerate() {
        let project_scope = ProviderStandingRuleScope::Project {
            repo_mount_id: project.repo_mount_id,
        };
        for home_index in 0..sources.account_homes.len() {
            let reading = RuleReading {
                home_index,
                project_index: Some(project_index),
            };
            listing
                .collect(sources, folders, reading, |origin| match origin {
                    RuleFileOrigin::Project => Some(Some(&project_scope)),
                    RuleFileOrigin::System | RuleFileOrigin::Home | RuleFileOrigin::Personal => {
                        None
                    }
                })
                .await?;
        }
    }
    for layer in folders
        .iter()
        .flat_map(|home| home.home.iter().chain(home.projects.iter().flatten()))
    {
        layer.check_login()?;
    }
    Ok(listing)
}

async fn find_rule(
    sources: &CodexRuleListingSources<'_>,
    folders: &[HomeRuleFolders],
    rule_id: &ProviderStandingRuleId,
) -> Result<Option<ListedRule>, CodexRulesError> {
    Ok(list_rules(sources, folders, None)
        .await?
        .rules
        .into_iter()
        .find(|listed| listed.rule.rule_id == *rule_id))
}

// Where Codex reads the rules of `reading`'s sessions: the folders its home's service reported for
// no working folder or for its project.
fn reading_sources<'a>(
    sources: &CodexRuleListingSources<'a>,
    folders: &'a [HomeRuleFolders],
    reading: RuleReading,
) -> CodexRuleSources<'a> {
    let home = &sources.account_homes[reading.home_index];
    let home_folders = &folders[reading.home_index];
    let (rule_folders, working_folder) = match reading.project_index {
        None => (home_folders.home.as_slice(), home.home_folder.as_path()),
        Some(project_index) => (
            home_folders.projects[project_index].as_slice(),
            sources.projects[project_index].project_folder.as_path(),
        ),
    };
    CodexRuleSources {
        rule_folders,
        home_folder: &home.home_folder,
        project_folder: working_folder,
    }
}

pub(super) fn listable_path(path: &Path) -> Result<FilesystemPath, CodexRulesError> {
    FilesystemPath::new(path.to_string_lossy().into_owned()).map_err(|failure| {
        CodexRulesError::Unlistable {
            read_from: ListingSource::File(path.to_path_buf()),
            failure,
        }
    })
}

pub(super) fn listable_text<const MAX: usize>(
    read_from: &ListingSource,
    text: String,
) -> Result<FreeFormText<MAX>, CodexRulesError> {
    FreeFormText::new(text).map_err(|failure| CodexRulesError::Unlistable {
        read_from: read_from.clone(),
        failure,
    })
}

#[cfg(test)]
pub(super) mod test_machine;
#[cfg(test)]
mod tests;
