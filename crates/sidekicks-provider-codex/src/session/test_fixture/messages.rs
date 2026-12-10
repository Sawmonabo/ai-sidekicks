//! The app-server messages a test's scripted service sends: turn notifications, the replies to a
//! turn's start and a turn page, and the fork's exchange.

use serde_json::{Value, json};

use super::TEST_THREAD;
use crate::permission_level::compose_codex_profile_name;
use crate::thread::settings::CodexThreadSettings;
use crate::transport::connection::scripted_service::ScriptedService;

/// A `thread/fork` reply naming `thread_id` under the profile `settings` asks for.
pub(crate) fn fork_reply(thread_id: &str, settings: &CodexThreadSettings) -> Value {
    json!({
        "thread": {"id": thread_id, "sessionId": "codex-session"},
        "activePermissionProfile": {
            "id": compose_codex_profile_name(settings.level, &settings.profile_folders),
        },
    })
}

/// Answers, as the service, the two `config/read`s a start, resume or fork sends first, of its
/// folder and of no folder, each with an empty config.
pub(crate) async fn answer_loaded_servers_reads(script: &mut ScriptedService) {
    answer_config_reads(script, 2).await;
}

/// Answers, as the service, the two `config/read`s of the person's Codex settings a start or
/// resume sends before its servers' reads, on the account's home and on the person's own folder,
/// each with an empty config.
pub(crate) async fn answer_personal_denies_reads(script: &mut ScriptedService) {
    answer_config_reads(script, 2).await;
}

// Answers the next `count` sent messages, each a `config/read`, with an empty config and layers.
async fn answer_config_reads(script: &mut ScriptedService, count: usize) {
    for _ in 0..count {
        let read = script.next_sent().await;
        assert_eq!(read["method"], "config/read");
        script.answer(&read, &json!({"config": {}, "origins": {}, "layers": []}));
    }
}

/// Answers, as the service, a fork of [`TEST_THREAD`] onto `fork_thread_id` under `settings`
/// and the let-go of the conversation left, answering the fork's model to the caller.
pub(crate) async fn answer_fork(
    script: &mut ScriptedService,
    fork_thread_id: &str,
    settings: &CodexThreadSettings,
) -> Value {
    answer_loaded_servers_reads(script).await;
    let forked = script.next_sent().await;
    assert_eq!(forked["method"], "thread/fork");
    assert_eq!(forked["params"]["threadId"], TEST_THREAD);
    script.answer(&forked, &fork_reply(fork_thread_id, settings));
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
