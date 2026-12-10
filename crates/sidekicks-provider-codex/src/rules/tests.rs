use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use futures::FutureExt;
use rstest::rstest;
use sidekicks_contracts::approval::{RememberedRuleSense, RememberedScopeKind};
use sidekicks_contracts::provider::tool_call::ToolCallActionKind;
use sidekicks_platforms::PathRules;
use sidekicks_policy::ask_rule::ProviderAskRule;
use sidekicks_provider::project_rule_folders::write_into_project_folders;
use sidekicks_std::port_registration::PortRegistration;
use tokio::sync::Notify;

use super::file_holds::hold_codex_project_rule_files;
use super::loading::{CodexRuleFolder, RuleFileOrigin};
use super::{
    CodexProjectRule, CodexProjectRuleFiles, CodexProjectRuleWrite, CodexRuleSources,
    CodexRulesError, RULE_EVALUATION_TIME_LIMIT, RULE_FILE_LOCK, read_codex_project_rules,
    remove_codex_project_rule, resolve_lock_key, write_codex_project_rule,
};
use crate::delivery::asks::CodexProjectRules as _;

// A revoke takes the rule out of each project and home file that makes it, every other call kept,
// and refuses, changing nothing, a rule a system file makes or one a call makes beside another
// rule. Killed by a revoke that edits only the daemon's own file, that edits a system file, that
// takes a loop's call and with it the loop's other rules, or that reads a rule no file makes as
// revoked.
#[tokio::test]
async fn a_revoke_takes_the_rule_out_of_each_home_and_project_file_and_never_a_system_one() {
    let places = Places::new();
    let own_file = places.write(
        "project/.codex/rules/sidekicks.rules",
        "prefix_rule(pattern=[\"ls\"])\nprefix_rule(pattern=[\"pnpm\", \"test\"])\n",
    );
    let team_file = places.write(
        "project/.codex/rules/team.rules",
        "prefix_rule(pattern=[\"pnpm\", \"test\"])\nprefix_rule(pattern=[\"make\"])\n",
    );
    let loop_text = "for tool in [\"npm\", \"yarn\"]:\n    prefix_rule(pattern=[tool, \"test\"])\n";
    let loop_file = places.write("project/.codex/rules/loop.rules", loop_text);
    let persons_file = places.write(
        "home/rules/default.rules",
        "prefix_rule(pattern=[\"cargo\", \"build\"], decision=\"allow\")\n\
         prefix_rule(pattern=[\"git\", \"status\"])\n",
    );
    let system_text = "prefix_rule(pattern=[\"go\", \"vet\"], decision=\"allow\")\n";
    let system_file = places.write("system/rules/base.rules", system_text);

    let in_project_files = places.remove_rule(&allow_command("pnpm test")).await;
    let in_persons_file = places.remove_rule(&allow_command("cargo build")).await;
    let in_a_loop = places.remove_rule(&allow_command("npm test")).await;
    let in_system_file = places.remove_rule(&allow_command("go vet")).await;
    let nowhere = places.remove_rule(&allow_command("make install")).await;

    assert!(in_project_files.is_ok(), "{in_project_files:?}");
    assert!(in_persons_file.is_ok(), "{in_persons_file:?}");
    assert!(
        matches!(
            &in_a_loop,
            Err(CodexRulesError::RevokeRefused { path, .. }) if *path == loop_file
        ),
        "{in_a_loop:?}"
    );
    assert!(matches!(
        in_system_file,
        Err(CodexRulesError::RuleInUneditedFile { path }) if path == system_file
    ));
    assert!(matches!(nowhere, Err(CodexRulesError::RuleNotFound)));
    let read = |file: &Path| fs::read_to_string(file).expect("the rule file reads");
    assert_eq!(read(&own_file), "prefix_rule(pattern=[\"ls\"])\n");
    assert_eq!(read(&team_file), "prefix_rule(pattern=[\"make\"])\n");
    assert_eq!(
        read(&persons_file),
        "prefix_rule(pattern=[\"git\", \"status\"])\n"
    );
    assert_eq!(read(&loop_file), loop_text);
    assert_eq!(read(&system_file), system_text);
}

// A revoke across two files whose second edit would leave a file Codex refuses writes neither, so
// the rule's copy in the home file is not lost while the project's still applies. Killed by
// writing each file before the next one's edit is checked.
#[tokio::test]
async fn a_revoke_one_of_whose_edits_would_break_its_file_changes_no_file() {
    let places = Places::new();
    let home_text = "prefix_rule(pattern=[\"cargo\", \"build\"])\n";
    let home_file = places.write("home/rules/default.rules", home_text);
    // The call is a loop's one statement, so taking it out leaves a loop with no body.
    let team_text = "for tool in [\"cargo\"]:\n    prefix_rule(pattern=[tool, \"build\"])\n";
    let team_file = places.write("project/.codex/rules/team.rules", team_text);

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
#[case::a_url(
    ToolCallActionKind::Network,
    "https://x",
    Some(
        "Codex refuses this network rule's host: network_rule host must be a hostname or IP \
         literal (without scheme or path)"
    )
)]
#[case::a_wildcard(
    ToolCallActionKind::Network,
    "*.example.com",
    Some(
        "Codex refuses this network rule's host: network_rule host must be a specific host; \
         wildcards are not allowed"
    )
)]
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
    let places = Places::new();
    let project = places.path("project");
    let existing = "prefix_rule(pattern=[\"ls\"], decision=\"allow\")\n";
    fs::write(rule_file(&project), existing).expect("the rule file is written");

    let outcome = places
        .write_rule(None, &rule(RememberedRuleSense::Allow, action, subject))
        .await;

    assert_eq!(
        outcome
            .err()
            .map(|error: CodexRulesError| error.to_string())
            .as_deref(),
        refusal
    );
    assert_eq!(
        fs::read_to_string(rule_file(&project)).expect("the rule file reads"),
        existing
    );
}

#[tokio::test]
async fn a_file_that_runs_past_the_time_limit_drops_every_rule() {
    let mut places = Places::new();
    places.evaluation_time_limit = Duration::from_millis(50);
    let endless = places.write(
        "project/.codex/rules/a.rules",
        "for i in range(2000000000):\n    for j in range(2000000000):\n        pass\n",
    );

    let rule_folders = places.rule_folders();
    let outcome = tokio::time::timeout(Duration::from_secs(10), places.read(&rule_folders))
        .await
        .expect("the read stops at the time limit");

    assert!(
        matches!(
            &outcome,
            Err(CodexRulesError::Unloadable { path, reason })
                if *path == endless && reason == "did not finish"
        ),
        "{outcome:?}"
    );
}

#[tokio::test]
async fn a_broken_system_or_persons_file_drops_project_rules() {
    let places = Places::new();
    let rule_folders = places.rule_folders();
    places.write(
        "project/.codex/rules/a.rules",
        "prefix_rule(pattern = [\"ls\"])\n",
    );

    let broken = places.write("home/rules/default.rules", "prefix_rule(pattern = [])\n");
    assert!(matches!(
        places.read(&rule_folders).await,
        Err(CodexRulesError::Unloadable { path, .. }) if path == broken
    ));
    fs::remove_file(&broken).expect("the broken file goes");

    let broken = places.write("system/rules/base.rules", "prefix_rule(pattern = [])\n");
    assert!(matches!(
        places.read(&rule_folders).await,
        Err(CodexRulesError::Unloadable { path, .. }) if path == broken
    ));
}

// The places a project's sessions read rules from: a system settings folder, a Codex home, a
// project folder and the person's home folder, all under one scratch folder, and how long a read
// may evaluate.
struct Places {
    scratch: tempfile::TempDir,
    evaluation_time_limit: Duration,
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
            evaluation_time_limit: RULE_EVALUATION_TIME_LIMIT,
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
            path_rules: PathRules::Posix,
            evaluation_time_limit: self.evaluation_time_limit,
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
        })
        .collect()
    }

    async fn read(
        &self,
        rule_folders: &[CodexRuleFolder],
    ) -> Result<Vec<CodexProjectRule>, CodexRulesError> {
        let paths = self.paths();
        read_codex_project_rules(&self.sources(&paths, rule_folders)).await
    }

    async fn read_rules(&self) -> Vec<ProviderAskRule> {
        let rule_folders = self.rule_folders();
        let read = self.read(&rule_folders).await.expect("the rules read");
        read.into_iter().map(|kept| kept.rule).collect()
    }

    async fn write_rule(
        &self,
        git_folder: Option<&Path>,
        rule: &ProviderAskRule,
    ) -> Result<CodexProjectRuleWrite, CodexRulesError> {
        let (codex_home, project, _) = self.paths();
        let holds = hold_codex_project_rule_files(std::slice::from_ref(&project)).await?;
        let hold = holds.hold_project_rule_file(&project);
        write_codex_project_rule(&codex_home, &project, git_folder, rule, &hold).await
    }

    async fn remove_rule(&self, rule: &ProviderAskRule) -> Result<(), CodexRulesError> {
        let paths = self.paths();
        let rule_folders = self.rule_folders();
        remove_codex_project_rule(&paths.0, &self.sources(&paths, &rule_folders), rule).await
    }
}

fn rule(sense: RememberedRuleSense, action: ToolCallActionKind, subject: &str) -> ProviderAskRule {
    ProviderAskRule {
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
