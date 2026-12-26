use std::sync::Arc;

use rstest::rstest;
use serde_json::{Value, json};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_provider::driver::test_registry::new_session_id;
use sidekicks_provider::runtime_binding::test_store::test_provider_account_id;

use crate::config_read::permission_profiles::CODEX_READ_ONLY_PROFILE;
use crate::service::supervisor::test_service::{
    ScriptedCodexService, start_scripted_codex_service,
};
use crate::session::inbound::{CodexSessionInboundReceiver, codex_session_inbound};
use crate::session::test_fixture::messages::{answer_personal_permissions_reads, fork_reply};
use crate::session::test_fixture::{TestCodexSession, test_thread_settings};

const THREAD: &str = "thread-1";

// Fails when a session's close leaves a command of a conversation it moved off running, skips a
// page of the list, does not have Codex drop the ended commands' records, or lets go of the
// conversation while its list still shows a command.
#[tokio::test]
async fn ending_a_session_terminates_every_listed_command_then_cleans_then_unsubscribes() {
    let mut scripted = start_scripted_codex_service();
    let (session_id, _received) = hold_with_a_running_command(&mut scripted, None).await;

    let release = Arc::clone(&scripted.dependencies.release);
    let forgotten = tokio::spawn(async move { release.forget_session(&session_id, None).await });
    let first_page = next_thread_request(&mut scripted, "thread/backgroundTerminals/list").await;
    scripted.script.answer(
        &first_page,
        &json!({"data": [{"processId": "41"}], "nextCursor": "page-2"}),
    );
    let second_page = next_thread_request(&mut scripted, "thread/backgroundTerminals/list").await;
    scripted
        .script
        .answer(&second_page, &json!({"data": [{"processId": "42"}]}));
    let mut terminated = Vec::new();
    for _command in 0..2 {
        let terminate =
            next_thread_request(&mut scripted, "thread/backgroundTerminals/terminate").await;
        terminated.push(terminate["params"]["processId"].clone());
        scripted
            .script
            .answer(&terminate, &json!({"terminated": true}));
    }
    let clean = next_thread_request(&mut scripted, "thread/backgroundTerminals/clean").await;
    scripted.script.answer(&clean, &json!({}));
    let after_clean = next_thread_request(&mut scripted, "thread/backgroundTerminals/list").await;
    scripted
        .script
        .answer(&after_clean, &json!({"data": [{"processId": "42"}]}));
    forgotten.await.expect("the close ends");

    assert_eq!(second_page["params"]["cursor"], "page-2");
    assert_eq!(terminated, [json!("41"), json!("42")]);
    assert!(
        scripted.script.sent.try_recv().is_err(),
        "the conversation was let go while a command ran"
    );
}

// A held conversation resumes with the session's switch, even when its project uses the legacy key.
#[rstest]
#[case::set_on(Some(true), false, false)]
#[case::set_off(Some(false), false, false)]
#[case::never_set(None, false, false)]
#[case::released_while_reading(Some(true), true, false)]
#[case::closed_while_disconnected(Some(true), false, true)]
#[tokio::test]
async fn a_held_conversations_resume_carries_the_sessions_memory_switch(
    #[case] auto_memory: Option<bool>,
    #[case] is_released: bool,
    #[case] is_closing: bool,
) {
    let mut session = TestCodexSession::start().await;
    let services = Arc::clone(&session.task.calls.forks.services);
    let scripted = &mut session.scripted;
    let (session_id, _held) = hold_with_a_running_command(scripted, auto_memory).await;

    let release = Arc::clone(&scripted.dependencies.release);
    if is_closing {
        let connection = scripted.publish_reconnecting();
        release.forget_session(&session_id, None).await;
        let mut drained = std::pin::pin!(release.when_none_held_on(scripted.service.id()));
        assert!(futures::poll!(drained.as_mut()).is_pending());
        scripted.publish_up(connection);
    }
    let service = Arc::clone(&scripted.service);
    let resubscribing =
        tokio::spawn(async move { release.resubscribe_service(&service, &services).await });
    answer_personal_permissions_reads(&mut scripted.script).await;
    let read = scripted.next_request("config/read").await;
    assert_eq!(read["params"]["cwd"], "/work/repository", "{read}");
    if is_released {
        scripted.script.send(&json!({
            "jsonrpc": "2.0", "method": "thread/status/changed",
            "params": {"threadId": THREAD, "status": {"type": "idle"}},
        }));
        let listed = next_thread_request(scripted, "thread/backgroundTerminals/list").await;
        scripted.script.answer(&listed, &json!({"data": []}));
        let unsubscribed = next_thread_request(scripted, "thread/unsubscribe").await;
        scripted.script.answer(&unsubscribed, &json!({}));
    }
    scripted.script.answer(
        &read,
        &json!({
            "config": {"features": {"memory_tool": false}},
            "origins": {"features.memory_tool": {"name": {"type": "project"}}},
        }),
    );
    if is_released {
        resubscribing.await.expect("the stale resume ends");
        assert_eq!(
            scripted.service.threads_of(&session_id),
            [] as [std::string::String; 0]
        );
        assert!(scripted.script.sent.try_recv().is_err());
        return;
    }
    let resume = next_thread_request(scripted, "thread/resume").await;
    scripted
        .script
        .answer(&resume, &fork_reply(THREAD, &resume));
    if is_closing {
        let listed = next_thread_request(scripted, "thread/backgroundTerminals/list").await;
        scripted
            .script
            .answer(&listed, &json!({"data": [{"processId": "41"}]}));
        let terminate = next_thread_request(scripted, "thread/backgroundTerminals/terminate").await;
        assert_eq!(terminate["params"]["processId"], "41");
        scripted
            .script
            .answer(&terminate, &json!({"terminated": true}));
        let clean = next_thread_request(scripted, "thread/backgroundTerminals/clean").await;
        scripted.script.answer(&clean, &json!({}));
    }
    let listed = next_thread_request(scripted, "thread/backgroundTerminals/list").await;
    scripted.script.answer(&listed, &json!({"data": []}));
    let unsubscribe = next_thread_request(scripted, "thread/unsubscribe").await;
    scripted.script.answer(&unsubscribe, &json!({}));
    resubscribing.await.expect("the idle thread is released");
    assert!(scripted.service.threads_of(&session_id).is_empty());

    let config = &resume["params"]["config"];
    let profile = resume["params"]["permissions"].as_str().expect("a profile");
    assert_eq!(
        config["permissions"][profile]["extends"],
        CODEX_READ_ONLY_PROFILE
    );
    let feature = auto_memory.map(Value::Bool);
    assert_eq!(
        config.get("features.memories"),
        feature.as_ref(),
        "{resume}"
    );
    assert_eq!(
        config.get("features.memory_tool"),
        feature.as_ref(),
        "{resume}"
    );
    if let Some(switch) = auto_memory {
        assert_eq!(config["memories.use_memories"], json!(switch), "{resume}");
        assert_eq!(
            config["memories.generate_memories"],
            json!(switch),
            "{resume}"
        );
    } else {
        assert!(config.get("memories.use_memories").is_none(), "{resume}");
        assert!(
            config.get("memories.generate_memories").is_none(),
            "{resume}"
        );
    }
}

// Holds `THREAD` for a session with a queue attached and the memory switch `auto_memory`,
// answering the first list read with one running command.
async fn hold_with_a_running_command(
    scripted: &mut ScriptedCodexService,
    auto_memory: Option<bool>,
) -> (SessionId, CodexSessionInboundReceiver) {
    let session_id = new_session_id();
    let (queue, received) = codex_session_inbound(session_id);
    scripted.service.attach_session(queue.clone());
    scripted
        .service
        .register_thread(THREAD.to_owned(), session_id);
    let release = Arc::clone(&scripted.dependencies.release);
    let service = Arc::clone(&scripted.service);
    let held = tokio::spawn(async move {
        let mut settings = test_thread_settings();
        settings.auto_memory = auto_memory;
        release
            .let_go(
                &service,
                THREAD.to_owned(),
                &queue,
                test_provider_account_id(),
                settings,
            )
            .await;
    });
    let list = next_thread_request(scripted, "thread/backgroundTerminals/list").await;
    scripted
        .script
        .answer(&list, &json!({"data": [{"processId": "41"}]}));
    held.await.expect("the hold ends");
    (session_id, received)
}

// The next request the connection sent, which must be `method` on `THREAD`.
async fn next_thread_request(scripted: &mut ScriptedCodexService, method: &str) -> Value {
    let request = scripted.next_request(method).await;
    assert_eq!(request["params"]["threadId"], THREAD, "{request}");
    request
}
