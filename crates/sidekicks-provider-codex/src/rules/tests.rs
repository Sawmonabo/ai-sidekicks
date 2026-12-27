use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use futures::FutureExt;
use rstest::rstest;
use sidekicks_contracts::approval::{RememberedRuleSense, RememberedScopeKind};
use sidekicks_contracts::provider::tool_call::ToolCallActionKind;
use sidekicks_policy::ask_rule::ProviderAskRule;
use sidekicks_provider::project_rule_folders::write_into_project_folders;
use sidekicks_std::port_registration::PortRegistration;
use tokio::sync::Notify;

use super::check::{RuleChecker, Verdict};
use super::evaluator::rule_calls;
use super::file_holds::hold_codex_project_rule_files;
use super::listing::test_machine::{Machine, NPM_CALL};
use super::loading::{CodexRuleFolder, RuleFileOrigin};
use super::{
    CodexProjectRuleFiles, CodexProjectRuleWrite, CodexRuleSources, CodexRulesError,
    RULE_FILE_LOCK, remove_codex_project_rule, resolve_lock_key, write_codex_project_rule,
};
use crate::delivery::asks::CodexProjectRules as _;

// A card grant can only remove calls in the project file the card wrote.
#[tokio::test]
async fn a_command_revoke_changes_only_the_file_the_card_wrote() {
    let places = Places::new();
    let own_file = places.write(
        "project/.codex/rules/sidekicks.rules",
        "prefix_rule(pattern=[\"ls\"])\nprefix_rule(pattern=[\"pnpm\", \"test\"])\n",
    );
    let team_file = places.write(
        "project/.codex/rules/team.rules",
        "prefix_rule(pattern=[\"pnpm\", \"test\"])\nprefix_rule(pattern=[\"make\"])\n",
    );

    let persons_file = places.write(
        "home/rules/default.rules",
        "prefix_rule(pattern=[\"cargo\", \"build\"], decision=\"allow\")\n\
         prefix_rule(pattern=[\"git\", \"status\"])\n",
    );
    let system_text = "prefix_rule(pattern=[\"go\", \"vet\"], decision=\"allow\")\n";
    let system_file = places.write("system/rules/base.rules", system_text);

    let in_project_files = places.remove_rule(&allow_command("pnpm test")).await;
    let in_persons_file = places.remove_rule(&allow_command("cargo build")).await;
    let in_system_file = places.remove_rule(&allow_command("go vet")).await;
    let nowhere = places.remove_rule(&allow_command("make install")).await;

    assert!(in_project_files.is_ok(), "{in_project_files:?}");
    assert!(matches!(
        in_persons_file,
        Err(CodexRulesError::RuleNotFound)
    ));
    assert!(matches!(in_system_file, Err(CodexRulesError::RuleNotFound)));
    assert!(matches!(nowhere, Err(CodexRulesError::RuleNotFound)));
    let read = |file: &Path| fs::read_to_string(file).expect("the rule file reads");
    assert_eq!(read(&own_file), "prefix_rule(pattern=[\"ls\"])\n");
    assert_eq!(
        read(&team_file),
        "prefix_rule(pattern=[\"pnpm\", \"test\"])\nprefix_rule(pattern=[\"make\"])\n"
    );
    assert_eq!(
        read(&persons_file),
        "prefix_rule(pattern=[\"cargo\", \"build\"], decision=\"allow\")\n\
         prefix_rule(pattern=[\"git\", \"status\"])\n"
    );
    assert_eq!(read(&system_file), system_text);
}

// Removing a loop body would make the file unreadable. Keep the original bytes.
#[tokio::test]
async fn a_revoke_one_of_whose_edits_would_break_its_file_changes_no_file() {
    let mut places = Places::new();
    places.checker = RuleChecker::Fixture(|text| {
        assert_eq!(text, "for tool in [\"cargo\"]:\n");
        Verdict::Refused("Expected a statement".to_owned())
    });
    let home_text = "prefix_rule(pattern=[\"cargo\", \"build\"])\n";
    let home_file = places.write("home/rules/default.rules", home_text);
    // The call is a loop's one statement, so taking it out leaves a loop with no body.
    let team_text = "for tool in [\"cargo\"]:\n    prefix_rule(pattern=[\"cargo\", \"build\"])\n";
    let team_file = places.write("project/.codex/rules/sidekicks.rules", team_text);

    let revoked = places.remove_rule(&allow_command("cargo build")).await;

    assert!(
        matches!(&revoked, Err(CodexRulesError::RevokeRefused { path, .. }) if *path == team_file),
        "{revoked:?}"
    );
    assert_eq!(
        fs::read_to_string(&home_file).expect("the home file reads"),
        home_text
    );
    assert_eq!(
        fs::read_to_string(&team_file).expect("the team file reads"),
        team_text
    );
}

// A block on a command stands in the daemon's own file. An allow for the same command lands in the
// first of two project folders, and while its write into the second is under way, a second
// approval's write to the same file waits. That write fails, the rollback, through the rule files'
// own take-back, puts the file back with the block in it, and only then does the second approval's
// allow land beside the block. Killed by a take-back that only takes the allow's lines out, by one
// that leaves the file as the write left it, and by a write that takes and lets go of the file's
// hold itself.
#[tokio::test]
async fn a_failed_writes_rollback_brings_back_the_rule_it_replaced_before_another_write_lands() {
    let places = Places::new();
    let block = rule(
        RememberedRuleSense::Block,
        ToolCallActionKind::Command,
        "rm",
    );
    places
        .write_rule(None, &block)
        .await
        .expect("the block is written");
    let (codex_home, project) = (places.path("home"), places.path("project"));
    let lock_key = resolve_lock_key(&rule_file(&project))
        .await
        .expect("the file's lock key resolves");
    let project_rules = Arc::new(CodexProjectRuleFiles {
        checker: RuleChecker::Fixture(|_| Verdict::Accepted),
        home_folder: places.path("person"),
        repositories: Arc::new(PortRegistration::new("repositories")),
    });
    let (second_write_began, second_write_fails) =
        (Arc::new(Notify::new()), Arc::new(Notify::new()));

    let first_approval = tokio::spawn({
        let project_rules = Arc::clone(&project_rules);
        let codex_home = codex_home.clone();
        let folders = vec![project.clone(), places.path("second")];
        let began = Arc::clone(&second_write_began);
        let fails = Arc::clone(&second_write_fails);
        async move {
            let holds = hold_codex_project_rule_files(&folders)
                .await
                .expect("the files are held");
            write_into_project_folders(
                &folders,
                &allow_command("rm"),
                |project_folder, rule| {
                    let project_rules = Arc::clone(&project_rules);
                    let codex_home = codex_home.clone();
                    let hold = holds.hold_project_rule_file(project_folder);
                    let is_second = project_folder == folders[1];
                    let (began, fails) = (Arc::clone(&began), Arc::clone(&fails));
                    async move {
                        if is_second {
                            began.notify_one();
                            fails.notified().await;
                            return Err(CodexRulesError::ProjectIsCodexHome);
                        }
                        project_rules
                            .write(&codex_home, project_folder, rule, &hold)
                            .await
                    }
                    .boxed()
                },
                |project_folder, _rule, change| {
                    let project_rules = Arc::clone(&project_rules);
                    let hold = holds.hold_project_rule_file(project_folder);
                    async move { project_rules.take_back(change, &hold).await }.boxed()
                },
                Vec::new(),
            )
            .await
        }
    });
    second_write_began.notified().await;
    // The first approval still holds the file between its write and its rollback.
    let handles = RULE_FILE_LOCK.queue_handle_count(lock_key.clone());
    assert!(handles > 0);
    let second_approval = tokio::spawn({
        let project_rules = Arc::clone(&project_rules);
        let (codex_home, project) = (codex_home.clone(), project.clone());
        async move {
            let holds = hold_codex_project_rule_files(std::slice::from_ref(&project)).await?;
            project_rules
                .write(
                    &codex_home,
                    &project,
                    &allow_command("ls"),
                    &holds.hold_project_rule_file(&project),
                )
                .await
        }
    });
    RULE_FILE_LOCK.wait_for_queue_past(lock_key, handles).await;
    second_write_fails.notify_one();

    let failures = first_approval
        .await
        .expect("the first approval ran")
        .expect_err("the second folder's write fails");
    assert!(failures.cleanup_failures().is_empty());
    second_approval
        .await
        .expect("the second approval ran")
        .expect("the second approval's allow is written");
    let rules = places.read_rules().await;
    assert!(rules.contains(&block));
    assert!(rules.contains(&allow_command("ls")));
    assert!(!rules.contains(&allow_command("rm")));
}

#[rstest]
#[case::the_whole_of_git(ToolCallActionKind::Command, "git", None)]
#[case::a_push(ToolCallActionKind::Command, "git push", None)]
#[case::a_branch_change(ToolCallActionKind::Command, "git branch", None)]
#[case::no_word(
    ToolCallActionKind::Command,
    " \u{3000}",
    Some("a command rule names no word")
)]
#[case::a_url(ToolCallActionKind::Network, "https://x", Some("invalid host"))]
#[case::a_wildcard(ToolCallActionKind::Network, "*.example.com", Some("invalid host"))]
#[case::a_file(
    ToolCallActionKind::FileChange,
    "src/a.rs",
    Some("Codex keeps no project rule on a fileChange ask")
)]
#[tokio::test]
async fn an_allow_codex_would_stretch_or_refuse_leaves_the_file_untouched(
    #[case] action: ToolCallActionKind,
    #[case] subject: &str,
    #[case] refusal: Option<&str>,
) {
    let mut places = Places::new();
    places.checker = RuleChecker::Fixture(|text| {
        assert!(text.contains("network_rule(host="), "{text}");
        Verdict::Refused("invalid host".to_owned())
    });
    let project = places.path("project");
    let existing = "prefix_rule(pattern=[\"ls\"], decision=\"allow\")\n";
    fs::write(rule_file(&project), existing).expect("the rule file is written");

    let outcome = places
        .write_rule(None, &rule(RememberedRuleSense::Allow, action, subject))
        .await;

    assert_eq!(
        outcome
            .err()
            .map(|error| match error {
                CodexRulesError::Unloadable { reason, .. } => reason,
                error => error.to_string(),
            })
            .as_deref(),
        refusal
    );
    assert_eq!(
        fs::read_to_string(rule_file(&project)).expect("the rule file reads"),
        existing
    );
}

#[tokio::test]
async fn an_unavailable_checker_leaves_the_file_visible_without_running_it() {
    let machine = Machine::new();
    let endless = machine.write(
        "trusted/.codex/rules/a.rules",
        "for i in range(2000000000):\n    for j in range(2000000000):\n        pass\n",
    );
    let checker = RuleChecker::Fixture(|_| Verdict::Unavailable);
    let listed = tokio::time::timeout(Duration::from_secs(10), machine.list_with(&checker))
        .await
        .expect("the app never runs the loop");

    assert!(listed.rows.is_empty());
    assert_eq!(listed.ignored.len(), 1);
    assert_eq!(
        listed.ignored[0].file.as_ref().unwrap().as_str(),
        endless.to_str().unwrap()
    );
    assert_eq!(
        listed.ignored[0].message.as_str(),
        "Codex rule check unavailable"
    );
}

#[tokio::test]
async fn codex_names_a_refused_file_without_losing_other_files() {
    let machine = Machine::new();
    machine.write_rule_files();
    let checker = RuleChecker::Fixture(|text| {
        if text.contains("pattern = []") {
            Verdict::Refused("invalid pattern".to_owned())
        } else {
            Verdict::Accepted
        }
    });
    for file in ["home-a/codex/rules/broken.rules", "system/rules/base.rules"] {
        let broken = machine.write(file, "prefix_rule(pattern = [])\n");
        let listed = machine.list_with(&checker).await;
        assert_eq!(listed.ignored.len(), 1);
        let row = &listed.ignored[0];
        assert_eq!(
            row.file.as_ref().unwrap().as_str(),
            broken.to_str().unwrap()
        );
        assert_eq!(row.message.as_str(), "invalid pattern");
        assert!(listed.rows.iter().any(|row| row.text.as_str() == NPM_CALL));
        fs::remove_file(&broken).expect("the broken file goes");
    }
}

struct Places {
    scratch: tempfile::TempDir,
    checker: RuleChecker,
}

// The Codex home, the project folder and the person's home folder.
type SourcePaths = (PathBuf, PathBuf, PathBuf);

impl Places {
    fn new() -> Self {
        let scratch = tempfile::tempdir().expect("a scratch folder");
        for folder in [
            "system/rules",
            "home/rules",
            "project/.codex/rules",
            "person",
        ] {
            fs::create_dir_all(scratch.path().join(folder)).expect("the folder is made");
        }
        Self {
            scratch,
            checker: RuleChecker::Fixture(|_| Verdict::Accepted),
        }
    }

    fn path(&self, path: &str) -> PathBuf {
        self.scratch.path().join(path)
    }

    fn write(&self, file: &str, text: &str) -> PathBuf {
        let path = self.path(file);
        fs::write(&path, text).expect("the rule file is written");
        path
    }

    // The sources of the project's sessions, with `rule_folders` as the folders Codex reported.
    fn sources<'a>(
        &self,
        paths: &'a SourcePaths,
        rule_folders: &'a [CodexRuleFolder],
    ) -> CodexRuleSources<'a> {
        CodexRuleSources {
            rule_folders,
            project_folder: &paths.1,
            home_folder: &paths.2,
        }
    }

    fn paths(&self) -> SourcePaths {
        (self.path("home"), self.path("project"), self.path("person"))
    }

    // The folders Codex reports for the project's sessions, low to high: the system's, the home's
    // and the project's `.codex`.
    fn rule_folders(&self) -> Vec<CodexRuleFolder> {
        [
            ("system", RuleFileOrigin::System),
            ("home", RuleFileOrigin::Home),
            ("project/.codex", RuleFileOrigin::Project),
        ]
        .into_iter()
        .map(|(folder, origin)| CodexRuleFolder {
            folder: self.path(folder),
            origin,
            personal: None,
            login: None,
        })
        .collect()
    }

    async fn read_rules(&self) -> Vec<ProviderAskRule> {
        let text = fs::read_to_string(rule_file(&self.path("project"))).expect("the file reads");
        rule_calls(&text)
            .await
            .expect("the parser ran")
            .expect("the calls read")
            .into_iter()
            .filter_map(|call| call.grant)
            .collect()
    }

    async fn write_rule(
        &self,
        git_folder: Option<&Path>,
        rule: &ProviderAskRule,
    ) -> Result<CodexProjectRuleWrite, CodexRulesError> {
        let (codex_home, project, home) = self.paths();
        let holds = hold_codex_project_rule_files(std::slice::from_ref(&project)).await?;
        let hold = holds.hold_project_rule_file(&project);
        write_codex_project_rule(
            &self.checker,
            &home,
            &codex_home,
            &project,
            git_folder,
            rule,
            &hold,
        )
        .await
    }

    async fn remove_rule(&self, rule: &ProviderAskRule) -> Result<(), CodexRulesError> {
        let paths = self.paths();
        let rule_folders = self.rule_folders();
        remove_codex_project_rule(
            &paths.0,
            &self.sources(&paths, &rule_folders),
            rule,
            &self.checker,
        )
        .await
    }
}

fn rule(sense: RememberedRuleSense, action: ToolCallActionKind, subject: &str) -> ProviderAskRule {
    ProviderAskRule {
        command_patterns: Vec::new(),
        kind: RememberedScopeKind::Project,
        sense,
        action,
        subject: subject.to_owned(),
    }
}

fn allow_command(subject: &str) -> ProviderAskRule {
    rule(
        RememberedRuleSense::Allow,
        ToolCallActionKind::Command,
        subject,
    )
}

fn rule_file(project_folder: &Path) -> PathBuf {
    project_folder.join(".codex/rules/sidekicks.rules")
}
