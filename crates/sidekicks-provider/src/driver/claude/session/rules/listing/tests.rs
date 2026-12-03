use std::fs;

use super::{
    ClaudeRuleHome, ClaudeRuleListingSources, list_claude_standing_rules,
    revoke_claude_standing_rule,
};
use crate::driver::claude::session::rules::ClaudeRulesError;
use serde_json::json;

// Killed by a revoke that edits a managed settings file, or reads its rule as already absent.
#[tokio::test]
async fn a_managed_rule_s_revoke_is_refused_and_its_file_left_as_it_was() {
    let home = tempfile::tempdir().expect("a scratch settings folder");
    let settings = home.path().join("managed-settings.json");
    let before = json!({ "permissions": { "deny": ["Bash(curl:*)"] } }).to_string();
    fs::write(&settings, &before).expect("the managed settings are written");
    let sources = ClaudeRuleListingSources {
        managed_settings_folder: Some(home.path()),
        account_homes: &[],
        person: ClaudeRuleHome {
            home: home.path(),
            environment: &[],
        },
        projects: &[],
        place: None,
    };
    let rules = list_claude_standing_rules(&sources)
        .await
        .expect("the settings files read");

    let refusal = revoke_claude_standing_rule(&sources, &rules[0].rule_id)
        .await
        .expect_err("a managed rule is not revoked");

    assert!(
        matches!(refusal, ClaudeRulesError::RuleInUneditedFile { .. }),
        "{refusal:?}"
    );
    assert_eq!(
        fs::read_to_string(settings).expect("the managed settings read again"),
        before
    );
}
