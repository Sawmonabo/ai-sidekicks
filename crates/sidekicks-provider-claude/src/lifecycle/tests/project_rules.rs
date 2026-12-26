//! A project rule an answer made, handed to the live processes of the project's sessions.

use std::sync::Arc;

use serde_json::{Value, json};
use sidekicks_contracts::approval::{RememberedRuleSense, RememberedScopeKind};
use sidekicks_contracts::provider::tool_call::ToolCallActionKind;
use sidekicks_platforms::PathRules;
use sidekicks_policy::ask_rule::{CommandPattern, ProviderAskRule};
use sidekicks_provider::driver::contract::ProviderDriver;
use sidekicks_provider::driver::contract::params_and_results::{
    ProviderRequestAnswer, RespondToRequestParams,
};
use sidekicks_provider::driver::session_control::RefreshRulesParams;
use sidekicks_provider::driver::test_registry::new_run_id;
use sidekicks_provider::port::permission_ask::{ProviderAnswerRule, ProviderPermissionAnswer};

use super::RecordedRule;
use crate::run::routes::ClaudeTurnOpener;
use crate::session::rules::compose_claude_session_rule_lists;
use crate::session::scripted::channel::ScriptedChannel;
use crate::session::scripted::daemon_services::PortCall;
use crate::session::scripted::driver::ScriptedDriver;
use crate::session::scripted::{binding_id, settle};
use crate::session::transport::inbound::ClaudeControlFrameReader;

// A project allow answered in one session reaches the flag settings of another live session of the
// project from its next call, with no new launch, and no session of another project. Killed by
// keeping a project rule in the settings files alone, and by resending to every live session.
#[tokio::test(start_paused = true)]
async fn a_project_rule_kept_in_one_session_reaches_another_live_session_of_the_project() {
    let fixture = ScriptedDriver::new();
    let asking_channel = Arc::new(ScriptedChannel::default());
    let asking = fixture.create(&asking_channel).await;
    let asking_start = fixture.next_start().await;
    let peer_channel = Arc::new(ScriptedChannel::default());
    let peer = fixture.create(&peer_channel).await;
    let elsewhere_channel = Arc::new(ScriptedChannel::default());
    fixture.create(&elsewhere_channel).await;
    let parts = fixture.driver.composed_parts().expect("composed");
    let asking_live = parts
        .slots()
        .live_session(asking)
        .expect("the asking session is live");
    let run_id = new_run_id();
    parts
        .run_start
        .routes
        .hold_turn(run_id, asking, binding_id("lead"), ClaudeTurnOpener::Daemon)
        .expect("the session's turn is free");
    let ask = json!({
        "type": "control_request",
        "request_id": "ask",
        "request": {
            "subtype": "can_use_tool",
            "tool_name": "Bash",
            "input": {"command": "git status && npm test"},
            "permission_suggestions": [{
                "type": "addRules",
                "rules": [{"toolName": "Bash", "ruleContent": "npm test:*"}],
                "destination": "session",
                "behavior": "allow",
            }],
            "tool_use_id": "call-1",
        },
    });
    let event = ClaudeControlFrameReader::new(
        asking_start.account.clone(),
        asking_live.provider_session_id.clone(),
    )
    .read_request(&ask.to_string())
    .expect("the ask reads");
    asking_start.listener.take_request(event);
    settle().await;
    let calls = fixture.ports.calls();
    let [PortCall::Ask(delivery)] = calls.as_slice() else {
        panic!("the approval service receives the one request");
    };
    let rule = ProviderAskRule {
        command_patterns: vec![CommandPattern {
            native: "npm test:*".to_owned(),
            prefix: Some("npm test".to_owned()),
        }],
        kind: RememberedScopeKind::Project,
        sense: RememberedRuleSense::Allow,
        action: ToolCallActionKind::Command,
        subject: "npm test".to_owned(),
    };
    let peer_sent_before = peer_channel.control_requests().len();
    let elsewhere_sent_before = elsewhere_channel.control_requests().len();

    fixture
        .driver
        .respond_to_request(RespondToRequestParams {
            run_id,
            request_id: delivery.clone(),
            response: ProviderRequestAnswer::Permission(ProviderPermissionAnswer::Allow {
                correction: None,
                made_rule: Some(ProviderAnswerRule {
                    rule: rule.clone(),
                    project_folders: Vec::new(),
                    project_sessions: vec![asking, peer],
                }),
                answered_by_rule: None,
                agent_notes: None,
            }),
        })
        .await
        .expect("the answer goes and its rule is kept");

    assert!(
        fixture
            .services
            .ports
            .session_rules
            .register(Arc::new(RecordedRule(rule.clone())))
            .is_ok()
    );
    for session_id in [asking, peer] {
        fixture
            .driver
            .refresh_rules(RefreshRulesParams {
                session_id,
                revoked: None,
            })
            .await
            .expect("the process reads the committed rules");
    }
    let response = asking_channel
        .written_answer("ask")
        .expect("the answer went");
    let mut proposed = ask["request"]["permission_suggestions"].clone();
    proposed[0]["destination"] = json!("localSettings");
    assert_eq!(response["updatedPermissions"], proposed);
    let flag_settings = |channel: &ScriptedChannel, sent_before: usize| -> Vec<Value> {
        channel
            .control_requests()
            .split_off(sent_before)
            .into_iter()
            .filter(|request| request["subtype"] == "apply_flag_settings")
            .collect()
    };
    let peer_sent = flag_settings(&peer_channel, peer_sent_before);
    assert_eq!(peer_sent.len(), 1, "{peer_sent:?}");
    let allow = peer_sent[0]["settings"]["permissions"]["allow"]
        .as_array()
        .expect("the permissions carry an allow list");
    let [made_allow] = <[String; 1]>::try_from(
        compose_claude_session_rule_lists(&[rule], PathRules::NATIVE)
            .expect("the rule composes")
            .allow,
    )
    .expect("the command allow is one entry");
    assert!(
        allow.iter().any(|sent| *sent == made_allow.as_str()),
        "{allow:?} holds {made_allow}"
    );
    assert_eq!(
        flag_settings(&elsewhere_channel, elsewhere_sent_before),
        Vec::<Value>::new()
    );
}
