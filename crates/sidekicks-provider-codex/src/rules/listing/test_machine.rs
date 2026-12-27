//! A machine's Codex folders under one scratch folder, which the rule listing's tests read, and the
//! mount ids, paths and patterns the protected paths' test builds its rows with.

use std::fs;
use std::path::{Path, PathBuf};

use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::provider::settings::PROVIDER_RULE_TEXT_MAX_LEN;
use sidekicks_contracts::provider::settings::rules::{
    ProviderStandingRule, ProviderStandingRuleId, ProviderStandingRuleRevokeOutcome,
    ProviderStandingRuleScope,
};
use sidekicks_contracts::repo::mount::RepoMountId;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_platforms::PathRules;
use sidekicks_provider::driver::contract::rules::RuleReading;

use super::{
    CodexRuleAccountHome, CodexRuleListingSources, CodexRuleProject, HomeRuleFolders,
    list_codex_standing_rules, revoke_listed_rule,
};
use crate::rules::CodexRulesError;
use crate::rules::check::{RuleChecker, Verdict};
use crate::rules::loading::{CodexRuleFolder, RuleFileOrigin};

/// A call written across lines with a comment inside and odd spacing, which a rendering would not
/// give back as written.
pub(crate) const COMMENTED_CALL: &str = "prefix_rule(\n    # the person's \
                              own note\n    pattern = [\"git\",   \
                              \"status\"],\n    decision = \"prompt\",\n)";
/// An allow of `ls`.
pub(crate) const LS_CALL: &str = "prefix_rule(pattern = [\"ls\"])";
/// A forbid of `cat`.
pub(crate) const CAT_CALL: &str = "prefix_rule(pattern = [\"cat\"], decision = \"forbidden\")";
/// An allow of `npm test`.
pub(crate) const NPM_CALL: &str =
    "prefix_rule(pattern = [\"npm\", \"test\"], decision = \"allow\")";

/// The trusted project's mount.
pub(crate) const TRUSTED_MOUNT: &str = "01920000-0000-7000-8000-000000000001";

/// A system folder, two account homes and one trusted project, all under one scratch folder, with
/// the rule folders each home's service would report: the system's and the home's for no working
/// folder, and the project's `.codex` above them for the project.
pub(crate) struct Machine {
    scratch: tempfile::TempDir,
    account_homes: Vec<CodexRuleAccountHome>,
    projects: Vec<CodexRuleProject>,
    rule_folders: Vec<HomeRuleFolders>,
}

impl Machine {
    /// The machine with its folders made and no file in them.
    pub(crate) fn new() -> Self {
        let scratch = tempfile::tempdir().expect("a scratch folder");
        let root = scratch.path();
        for folder in [
            "system/rules",
            "home-a/codex/rules",
            "home-b/codex/rules",
            "trusted/.codex/rules",
        ] {
            fs::create_dir_all(root.join(folder)).expect("the folder is made");
        }
        let account_homes: Vec<CodexRuleAccountHome> = ["a", "b"]
            .into_iter()
            .map(|name| CodexRuleAccountHome {
                account_id: Some(account(name)),
                home_folder: root.join(format!("home-{name}")),
            })
            .collect();
        let projects = vec![CodexRuleProject {
            repo_mount_id: mount(TRUSTED_MOUNT),
            project_folder: root.join("trusted"),
        }];
        let folder = |folder: PathBuf, origin| CodexRuleFolder {
            folder,
            origin,
            personal: None,
            login: None,
        };
        let rule_folders = account_homes
            .iter()
            .map(|home| {
                let home_layers = vec![
                    folder(root.join("system"), RuleFileOrigin::System),
                    folder(home.home_folder.join("codex"), RuleFileOrigin::Home),
                ];
                let mut project_layers = home_layers.clone();
                let project_dot_codex = root.join("trusted/.codex");
                project_layers.push(folder(project_dot_codex, RuleFileOrigin::Project));
                HomeRuleFolders {
                    home: home_layers,
                    projects: vec![project_layers],
                }
            })
            .collect();
        Self {
            scratch,
            account_homes,
            projects,
            rule_folders,
        }
    }

    /// `path` under the scratch folder.
    pub(crate) fn path(&self, path: &str) -> PathBuf {
        self.scratch.path().join(path)
    }

    /// Writes `text` to `file` under the scratch folder and gives its path.
    pub(crate) fn write(&self, file: &str, text: &str) -> PathBuf {
        let path = self.path(file);
        fs::write(&path, text).expect("the file is written");
        path
    }

    /// The text of `file` under the scratch folder.
    pub(crate) fn read(&self, file: &str) -> String {
        fs::read_to_string(self.path(file)).expect("the file is read")
    }

    /// The machine's homes and projects as the listing reads them.
    pub(crate) fn sources(&self) -> CodexRuleListingSources<'_> {
        CodexRuleListingSources {
            account_homes: &self.account_homes,
            projects: &self.projects,
            place: None,
            path_rules: PathRules::NATIVE,
        }
    }

    /// A rule file in each layer: the system's holding the commented call and `ls`, each home's
    /// `ls` and the trusted project's `npm test`.
    pub(crate) fn write_rule_files(&self) {
        self.write(
            "system/rules/system.rules",
            &format!("{COMMENTED_CALL}\n{LS_CALL}\n"),
        );
        self.write("home-a/codex/rules/default.rules", &format!("{LS_CALL}\n"));
        self.write("home-b/codex/rules/default.rules", &format!("{LS_CALL}\n"));
        self.write("trusted/.codex/rules/team.rules", &format!("{NPM_CALL}\n"));
    }

    /// The machine's standing rules.
    pub(crate) async fn list(&self) -> Vec<ProviderStandingRule> {
        self.list_with(&RuleChecker::Fixture(|_| Verdict::Accepted))
            .await
            .rows
    }

    /// Read the listing with the specified provider response.
    pub(in crate::rules) async fn list_with(
        &self,
        checker: &RuleChecker,
    ) -> RuleReading<ProviderStandingRule> {
        list_codex_standing_rules(&self.sources(), &self.rule_folders, checker)
            .await
            .expect("the rules list")
    }

    /// The revoke of the rule `rule_id` names over the machine's rule folders.
    pub(crate) async fn revoke(
        &self,
        rule_id: &ProviderStandingRuleId,
    ) -> Result<ProviderStandingRuleRevokeOutcome, CodexRulesError> {
        let checker = RuleChecker::Fixture(|text| {
            assert!(
                text.starts_with(';') || text == "for word in [\"ls\"]:\n",
                "{text}"
            );
            Verdict::Refused("Expected a statement".to_owned())
        });
        revoke_listed_rule(&self.sources(), &self.rule_folders, rule_id, &checker).await
    }
}

fn account(name: &str) -> ProviderAccountId {
    ProviderAccountId::new(format!("account-{name}")).expect("a valid account id")
}

/// The mount id `id`.
pub(crate) fn mount(id: &str) -> RepoMountId {
    RepoMountId::new(id).expect("a valid mount id")
}

/// The scope of account `name`'s home.
pub(crate) fn home_scope(name: &str) -> ProviderStandingRuleScope {
    ProviderStandingRuleScope::AccountHome {
        account_id: account(name),
    }
}

/// `path` as the list carries it.
pub(crate) fn file_path(path: &Path) -> FilesystemPath {
    FilesystemPath::new(path.to_string_lossy().into_owned()).expect("a valid path")
}

/// `text` as a protected path's pattern.
pub(crate) fn pattern(text: &str) -> FreeFormText<PROVIDER_RULE_TEXT_MAX_LEN> {
    FreeFormText::new(text.to_owned()).expect("a valid pattern")
}
