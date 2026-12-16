use std::fs;

use serde_json::json;
use sidekicks_contracts::provider::settings::rules::ProviderStandingRuleScope;

use super::{Attribution, Report, RuleRefusal};

// Claude Code reports which rules apply. Only the editable row's own file may change.
#[tokio::test]
async fn revokes_keep_other_rules_and_managed_settings_intact() {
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
    let report: Report = serde_json::from_value(json!({
        "home": scratch.path(),
        "person": person_settings,
        "rules": [
            {"source": "policySettings", "rule": "Bash(curl:*)", "behavior": "deny", "editability": "readonly"},
            {"source": "userSettings", "rule": "Bash(mkdir:*)", "behavior": "allow", "editability": "persistent"},
            {"source": "userSettings", "rule": "Bash(ls:*)", "behavior": "allow", "editability": "persistent"},
            {"source": "userSettings", "rule": "Bash(pwd)", "behavior": "allow", "editability": "persistent", "notInEffect": true}
        ],
        "sandbox": []
    })).expect("the reported rules");
    let files = Attribution {
        managed: vec![(
            managed_settings.clone(),
            serde_json::from_str(&managed_before).expect("managed settings"),
        )],
        ..Attribution::default()
    };
    let rules = report.list_from(&files, None).await.expect("listed").rules;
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

    assert!(matches!(
        report.list_from(&files, Some(&rules[0].rule_id)).await,
        Err(RuleRefusal::Uneditable)
    ));
    let revoked = report
        .list_from(&files, Some(&rules[1].rule_id))
        .await
        .expect("the person's rule is revoked");
    assert_eq!(
        fs::read_to_string(managed_settings).expect("the managed settings read again"),
        managed_before
    );
    assert!(revoked.revoked);
    assert_eq!(
        fs::read_to_string(person_settings).expect("the person's settings read again"),
        "{\n  \"permissions\": {\"allow\": [\"Bash(ls:*)\"]},\n  \"model\": \"x\"\n}\n",
    );
}
