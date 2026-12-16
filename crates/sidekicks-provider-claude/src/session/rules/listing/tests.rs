use std::fs;

use serde_json::json;
use sidekicks_contracts::provider::settings::rules::{
    ProviderStandingRuleRevokeOutcome, ProviderStandingRuleScope,
};

use sidekicks_provider::driver::schema::schema_parts;
use sidekicks_store::database::connection::read_pool::DatabaseReadPool;
use sidekicks_store::database::writer::test_file::TestDatabase;
use sidekicks_workspace::project::records::PROJECT_RECORDS_STATEMENT_CAPACITY;
use sidekicks_workspace::test_rows::{project_and_mount_rows, workspace_mount_id};

use super::{
    ClaudeRuleHome, ClaudeRuleListingSources, ClaudeRuleProject, list_claude_standing_rules,
    revoke_claude_standing_rule,
};
use crate::mcp::config::trust::sync_claude_project_trust;
use crate::session::rules::ClaudeRulesError;

// The repository grant follows attachment in the account home. Revoking a personal rule
// leaves every other byte alone and a managed rule cannot be revoked.
#[tokio::test]
async fn rules_follow_account_trust_and_revokes_leave_managed_settings_alone() {
    let scratch = tempfile::tempdir().expect("a scratch folder");
    let managed_folder = scratch.path().join("managed");
    let person_folder = scratch.path().join("person");
    fs::create_dir_all(&managed_folder).expect("the managed folder is made");
    fs::create_dir_all(&person_folder).expect("the person's folder is made");
    let managed_settings = managed_folder.join("managed-settings.json");
    let managed_before = json!({ "permissions": { "deny": ["Bash(curl:*)"] } }).to_string();
    fs::write(&managed_settings, &managed_before).expect("the managed settings are written");
    let person_settings = person_folder.join("settings.json");
    fs::write(
        &person_settings,
        concat!(
            "{\n  \"permissions\": {\"allow\": [\"Bash(mkdir:*)\", \"Bash(ls:*)\"]},\n",
            "  \"model\": \"x\"\n}\n",
        ),
    )
    .expect("the person's settings are written");
    let environment = [(
        "CLAUDE_CONFIG_DIR".to_owned(),
        person_folder.display().to_string(),
    )];
    let account = scratch.path().join("accounts").join("one");
    let config = account.join(".claude.json");
    let folder = scratch.path().join("project");
    let project = workspace_mount_id();
    fs::create_dir_all(&account).expect("the account folder is made");
    fs::create_dir_all(folder.join(".claude")).expect("the project folder is made");
    fs::write(
        folder.join(".claude/settings.json"),
        json!({"permissions":{"allow":["Bash(pwd)"]}}).to_string(),
    )
    .expect("the repository's allow is written");
    let sources = ClaudeRuleListingSources {
        managed_settings_folder: Some(&managed_folder),
        person: ClaudeRuleHome {
            home: scratch.path(),
            environment: &environment,
        },
        account_config: &config,
        projects: &[ClaudeRuleProject {
            repo_mount_id: project,
            folder: &folder,
        }],
        place: None,
    };
    let database = TestDatabase::new(schema_parts());
    let rows = (database.opener())().expect("the database opens");
    let pool = DatabaseReadPool::new(database.path(), PROJECT_RECORDS_STATEMENT_CAPACITY);
    let sync = || sync_claude_project_trust(&pool, scratch.path(), &account, &environment);
    sync().await.expect("no project was attached");
    let rules = list_claude_standing_rules(&sources)
        .await
        .expect("the settings files read");
    let scopes: Vec<_> = rules
        .iter()
        .map(|rule| (rule.text.as_str(), rule.scope.clone()))
        .collect();
    assert_eq!(
        scopes,
        [
            ("Bash(curl:*)", None),
            (
                "Bash(mkdir:*)",
                Some(ProviderStandingRuleScope::PersonHome {})
            ),
            ("Bash(ls:*)", Some(ProviderStandingRuleScope::PersonHome {})),
        ]
    );

    for statement in project_and_mount_rows(project.text().as_str(), None) {
        rows.execute_batch(&statement)
            .expect("the project is attached");
    }
    rows.execute(
        "UPDATE repo_mounts SET canonical_root = ?1",
        [folder.to_string_lossy()],
    )
    .expect("the project holds the folder");
    sync().await.expect("the account takes the grant");
    let attached = list_claude_standing_rules(&sources)
        .await
        .expect("the trusted rules read");
    assert_eq!(
        attached.last().expect("the project rule").text.as_str(),
        "Bash(pwd)"
    );
    assert!(!person_folder.join(".claude.json").exists());

    rows.execute("UPDATE repo_mounts SET state = 'detached'", [])
        .expect("the project is removed");
    sync().await.expect("the account drops the grant");
    assert_eq!(
        list_claude_standing_rules(&sources)
            .await
            .expect("the remaining rules read"),
        rules
    );

    let refusal = revoke_claude_standing_rule(&sources, &rules[0].rule_id)
        .await
        .expect_err("a managed rule is not revoked");
    let revoked = revoke_claude_standing_rule(&sources, &rules[1].rule_id)
        .await
        .expect("the person's rule is revoked");

    assert!(
        matches!(refusal, ClaudeRulesError::RuleInUneditedFile { .. }),
        "{refusal:?}"
    );
    assert_eq!(
        fs::read_to_string(managed_settings).expect("the managed settings read again"),
        managed_before
    );
    assert_eq!(revoked, ProviderStandingRuleRevokeOutcome::Revoked);
    assert_eq!(
        fs::read_to_string(person_settings).expect("the person's settings read again"),
        "{\n  \"permissions\": {\"allow\": [\"Bash(ls:*)\"]},\n  \"model\": \"x\"\n}\n",
    );
}
