use std::fs;

use serde_json::json;
use sidekicks_contracts::provider::settings::rules::{
    ProviderStandingRuleRevokeOutcome, ProviderStandingRuleScope,
};

use super::{
    ClaudeRuleHome, ClaudeRuleListingSources, list_claude_standing_rules,
    revoke_claude_standing_rule,
};
use crate::session::rules::ClaudeRulesError;

// Killed by a revoke that edits a managed settings file, or reads its rule as already absent; by
// the person's rules read under any scope but their own home, or from an account folder's copy;
// and by a revoke of one of them that leaves it in their file or changes any other byte of it.
#[tokio::test]
async fn a_revoke_takes_a_persons_rule_from_their_own_file_and_refuses_a_managed_one() {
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
    let sources = ClaudeRuleListingSources {
        managed_settings_folder: Some(&managed_folder),
        person: ClaudeRuleHome {
            home: scratch.path(),
            environment: &environment,
        },
        projects: &[],
        place: None,
    };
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
