use std::fs;
use std::path::Path;

use rstest::rstest;
use sidekicks_contracts::approval::{RememberedRuleSense, RememberedScopeKind};
use sidekicks_contracts::provider::tool_call::ToolCallActionKind;
use sidekicks_platforms::PathRules;
use sidekicks_policy::ask_rule::{CommandPattern, ProviderAskRule};

use super::{
    ClaudeProjectFolder, ClaudeRulesError, compose_claude_project_allow_update,
    compose_claude_session_rule_lists, local_settings_path, write_claude_project_rule,
};
use crate::session::settings_file::ClaudeSettingsFileError;

fn rule(sense: RememberedRuleSense, action: ToolCallActionKind, subject: &str) -> ProviderAskRule {
    ProviderAskRule {
        kind: RememberedScopeKind::Project,
        sense,
        action,
        subject: subject.to_owned(),
        command_patterns: if action == ToolCallActionKind::Command {
            vec![CommandPattern {
                native: format!("{subject} *"),
                prefix: Some(subject.to_owned()),
            }]
        } else {
            Vec::new()
        },
    }
}

fn allow_command(subject: &str) -> ProviderAskRule {
    rule(
        RememberedRuleSense::Allow,
        ToolCallActionKind::Command,
        subject,
    )
}

fn read(file: &Path) -> String {
    fs::read_to_string(file).expect("the settings file reads")
}

#[tokio::test]
async fn an_edit_keeps_every_other_byte_and_a_block_moves_the_allow_out() {
    let folder = tempfile::tempdir().expect("a project folder");
    let file = local_settings_path(folder.path());
    fs::create_dir_all(file.parent().expect("the file has a folder")).expect("the folder is made");
    fs::write(
        &file,
        concat!(
            "{\n    \"model\": \"opus\",\n    \"permissions\": {\n",
            "        \"allow\": [\"WebFetch(domain:example.com)\", \"Read\"],\n",
            "        \"deny\": [\"Bash(rm *)\"]\n    }\n}\n",
        ),
    )
    .expect("the file is written");
    let folders = [ClaudeProjectFolder {
        working_folder: folder.path(),
        repository: None,
    }];

    write_claude_project_rule(
        &folders,
        folder.path(),
        PathRules::Posix,
        &rule(
            RememberedRuleSense::Block,
            ToolCallActionKind::Network,
            "example.com",
        ),
        None,
    )
    .await
    .expect("the block is written");

    assert_eq!(
        read(&file),
        concat!(
            "{\n    \"model\": \"opus\",\n    \"permissions\": {\n",
            "        \"allow\": [\"Read\"],\n",
            "        \"deny\": [\"Bash(rm *)\", \"WebFetch(domain:example.com)\"]\n    }\n}\n",
        )
    );
}

// A block on a command stands in the first folder's file; an allow for the same command moves it
// out and lands there, then fails on the second folder's file, which is no settings object, so the
// rollback puts the first file back byte for byte with the block in it. Killed by a take-back that
// only takes the allow's entries out.
#[tokio::test]
async fn a_failed_writes_rollback_brings_back_the_entry_it_moved() {
    let first = tempfile::tempdir().expect("a project folder");
    let second = tempfile::tempdir().expect("a project folder");
    let home = tempfile::tempdir().expect("a home folder");
    let block_text = "{\"permissions\": {\"deny\": [\"Bash(rm *)\"]}}";
    for (folder, text) in [(first.path(), block_text), (second.path(), "[]")] {
        let file = local_settings_path(folder);
        fs::create_dir_all(file.parent().expect("the file has a folder"))
            .expect("the folder is made");
        fs::write(&file, text).expect("the file is written");
    }
    let folders = [first.path(), second.path()].map(|working_folder| ClaudeProjectFolder {
        working_folder,
        repository: None,
    });

    let outcome = write_claude_project_rule(
        &folders,
        home.path(),
        PathRules::Posix,
        &allow_command("rm"),
        None,
    )
    .await;

    let failure = outcome.expect_err("the second file is refused");
    assert!(matches!(
        failure.original(),
        ClaudeRulesError::SettingsFile(ClaudeSettingsFileError::Refused { .. })
    ));
    assert!(failure.cleanup_failures().is_empty());
    assert_eq!(read(&local_settings_path(first.path())), block_text);
}

#[rstest]
#[case::a_trailing_comma("{\"permissions\": {\"allow\": [],}}")]
#[case::a_list_not_an_array("{\"permissions\": {\"allow\": \"Read\"}}")]
#[tokio::test]
async fn a_file_that_is_not_a_strict_settings_object_is_refused_unchanged(#[case] text: &str) {
    let folder = tempfile::tempdir().expect("a project folder");
    let file = local_settings_path(folder.path());
    fs::create_dir_all(file.parent().expect("the file has a folder")).expect("the folder is made");
    fs::write(&file, text).expect("the file is written");
    let folders = [ClaudeProjectFolder {
        working_folder: folder.path(),
        repository: None,
    }];

    let outcome = write_claude_project_rule(
        &folders,
        folder.path(),
        PathRules::Posix,
        &allow_command("ls"),
        None,
    )
    .await;

    let failure = outcome.expect_err("the file is refused");
    assert!(matches!(
        failure.original(),
        ClaudeRulesError::SettingsFile(ClaudeSettingsFileError::Refused { .. })
    ));
    assert!(text.trim().is_empty() || !failure.to_string().contains(text.trim()));
    assert_eq!(read(&file), text);
}

#[tokio::test]
async fn two_writes_to_one_file_at_once_both_land() {
    let folder = tempfile::tempdir().expect("a project folder");
    let folders = [ClaudeProjectFolder {
        working_folder: folder.path(),
        repository: None,
    }];
    let write = |subject: &'static str| {
        let folders = &folders;
        let home = folder.path();
        async move {
            write_claude_project_rule(
                folders,
                home,
                PathRules::Posix,
                &allow_command(subject),
                None,
            )
            .await
        }
    };

    let (first, second) = tokio::join!(write("npm test"), write("cargo build"));
    first.expect("the first write lands");
    second.expect("the second write lands");

    let text = read(&local_settings_path(folder.path()));
    assert!(text.contains("Bash(npm test *)") && text.contains("Bash(cargo build *)"));
}

#[rstest]
#[case::a_wildcard("npm *")]
#[tokio::test]
async fn an_allow_that_would_stretch_is_never_handed_over(#[case] subject: &str) {
    let folder = tempfile::tempdir().expect("a project folder");
    let folders = [ClaudeProjectFolder {
        working_folder: folder.path(),
        repository: None,
    }];
    let allow = allow_command(subject);

    write_claude_project_rule(&folders, folder.path(), PathRules::Posix, &allow, None)
        .await
        .expect("nothing is written");

    assert!(!local_settings_path(folder.path()).exists());
    assert_eq!(
        compose_claude_project_allow_update(&allow, PathRules::Posix)
            .expect("a command's rule composes"),
        None
    );
    assert_eq!(
        compose_claude_session_rule_lists(&[allow], PathRules::Posix)
            .expect("a command's rule composes")
            .allow,
        Vec::<String>::new()
    );
}

#[test]
fn a_project_allow_rides_the_answer_as_claude_codes_own_update() {
    let update = compose_claude_project_allow_update(&allow_command("npm test"), PathRules::Posix)
        .expect("a command's rule composes")
        .expect("the allow is handed over");

    assert_eq!(
        serde_json::to_value(update).expect("the update serializes"),
        serde_json::json!({
            "type": "addRules",
            "rules": [{"toolName": "Bash", "ruleContent": "npm test *"}],
            "behavior": "allow",
            "destination": "localSettings",
        })
    );
}
