//! The app-server messages a test's scripted service sends: turn notifications, the replies to a
//! turn's start and a turn page, and the fork's exchange.

use serde_json::{Value, json};

use super::TEST_THREAD;
use crate::transport::connection::scripted_service::ScriptedService;

/// A fork, resume or read under the requested profile and selected default environment.
pub(crate) fn fork_reply(thread_id: &str, request: &Value) -> Value {
    let mut thread = json!({"id": thread_id, "sessionId": "codex-session"});
    if let Some(environments) = request["params"]["environments"].as_array() {
        thread["environments"] = Value::Array(
            environments
                .iter()
                .map(|environment| {
                    let mut reported = environment.clone();
                    reported["runtimeWorkspaceRoots"] = json!([environment["cwd"]]);
                    reported
                })
                .collect(),
        );
    }
    json!({
        "thread": thread,
        "activePermissionProfile": {
            "id": request["params"]["permissions"],
        },
    })
}

/// Answers the conversation's project, plugin catalog and account settings reads.
pub(crate) async fn answer_loaded_servers_reads(script: &mut ScriptedService) {
    answer_config_read(script).await;
    let listing = script.next_sent().await;
    assert_eq!(listing["method"], "plugin/installed");
    script.answer(&listing, &json!({"marketplaces": []}));
    answer_config_read(script).await;
}

/// Answers the account and personal settings reads with no denies or extra folders.
pub(crate) async fn answer_personal_permissions_reads(script: &mut ScriptedService) {
    for _ in 0..2 {
        answer_config_read(script).await;
        let read = script.next_sent().await;
        assert_eq!(read["method"], "configRequirements/read");
        script.answer(&read, &json!({"requirements": null}));
    }
}

async fn answer_config_read(script: &mut ScriptedService) {
    let read = script.next_sent().await;
    assert_eq!(read["method"], "config/read");
    script.answer(&read, &json!({"config": {}, "origins": {}, "layers": []}));
}

/// Answers, as the service, a fork of [`TEST_THREAD`] onto `fork_thread_id`
/// and the let-go of the conversation left, answering the fork's model to the caller.
pub(crate) async fn answer_fork(script: &mut ScriptedService, fork_thread_id: &str) -> Value {
    answer_personal_permissions_reads(script).await;
    answer_loaded_servers_reads(script).await;
    let forked = script.next_sent().await;
    assert_eq!(forked["method"], "thread/fork");
    assert_eq!(forked["params"]["threadId"], TEST_THREAD);
    script.answer(&forked, &fork_reply(fork_thread_id, &forked));
    let selected = script.next_sent().await;
    assert_eq!(selected["method"], "thread/settings/update");
    script.answer(&selected, &json!({}));
    let read = script.next_sent().await;
    assert_eq!(read["method"], "thread/read");
    script.answer(&read, &fork_reply(fork_thread_id, &selected));
    let mode = script.next_sent().await;
    assert_eq!(mode["method"], "thread/settings/update");
    script.answer(&mode, &json!({}));
    let turns = script.next_sent().await;
    assert_eq!(turns["method"], "thread/turns/list");
    script.answer(&turns, &no_turns());
    let listed = script.next_sent().await;
    assert_eq!(listed["method"], "thread/backgroundTerminals/list");
    script.answer(&listed, &json!({"data": []}));
    let unsubscribed = script.next_sent().await;
    assert_eq!(unsubscribed["method"], "thread/unsubscribe");
    assert_eq!(unsubscribed["params"]["threadId"], TEST_THREAD);
    script.answer(&unsubscribed, &json!({"status": "unsubscribed"}));
    forked["params"]["model"].clone()
}

/// A `thread/turns/list` page with no turns on it.
pub(crate) fn no_turns() -> Value {
    json!({"data": [], "nextCursor": null})
}

/// A `turn/started` of `turn_id` on [`TEST_THREAD`], as the service sends it.
pub(crate) fn turn_started(turn_id: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "method": "turn/started",
        "params": {
            "threadId": TEST_THREAD,
            "turn": {"id": turn_id, "items": [], "status": "inProgress"},
        },
    })
}

/// A `turn/completed` of `turn_id` on `thread_id` ending `status`, as the service sends it.
pub(crate) fn turn_completed(thread_id: &str, turn_id: &str, status: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "method": "turn/completed",
        "params": {
            "threadId": thread_id,
            "turn": {"id": turn_id, "items": [], "status": status},
        },
    })
}

/// A `turn/start` reply naming `turn_id`.
pub(crate) fn turn_reply(turn_id: &str) -> Value {
    json!({"turn": {"id": turn_id, "items": [], "status": "inProgress"}})
}
