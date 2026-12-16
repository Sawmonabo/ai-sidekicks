use std::path::Path;
use std::sync::Arc;

use rstest::rstest;
use serde_json::{Value, json};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_provider::driver::test_registry::new_session_id;

use crate::service::supervisor::test_service::{
    ScriptedCodexService, start_scripted_codex_service,
};
use crate::session::inbound::{CodexSessionInboundReceiver, codex_session_inbound};

use crate::thread::settings::memories::CodexMemorySwitch;

const THREAD: &str = "thread-1";

// Fails when a session's close leaves a command of a conversation it moved off running, skips a
// page of the list, does not have Codex drop the ended commands' records, or lets go of the
// conversation while its list still shows a command.
#[tokio::test]
async fn ending_a_session_terminates_every_listed_command_then_cleans_then_unsubscribes() {
    let mut scripted = start_scripted_codex_service();
    let (session_id, _received) = hold_with_a_running_command(&mut scripted, None).await;

    let release = Arc::clone(&scripted.dependencies.release);
    let forgotten = tokio::spawn(async move { release.forget_session(&session_id).await });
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
        scripted.script.answer(&terminate, &json!({}));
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

// Fails when the resume of a held conversation on a connection opened again drops the session's
// memory switch, so the reloaded conversation runs on the home's memory setting instead of the
// session's: a set switch sends both keys, a never-set one none.
#[rstest]
#[case::set_on(Some(true))]
#[case::set_off(Some(false))]
#[case::never_set(None)]
#[tokio::test]
async fn a_held_conversations_resume_carries_the_sessions_memory_switch(
    #[case] auto_memory: Option<bool>,
) {
    let mut scripted = start_scripted_codex_service();
    let _held = hold_with_a_running_command(&mut scripted, auto_memory).await;

    let release = Arc::clone(&scripted.dependencies.release);
    let service = Arc::clone(&scripted.service);
    let resubscribing = tokio::spawn(async move { release.resubscribe_service(&service).await });
    if auto_memory == Some(true) {
        let read = scripted.next_request("config/read").await;
        assert_eq!(read["params"]["cwd"], "/project");
        scripted
            .script
            .answer(&read, &json!({"config": {}, "origins": {}}));
    }
    let resume = next_thread_request(&mut scripted, "thread/resume").await;
    resubscribing.abort();

    let config = &resume["params"]["config"];
    match auto_memory {
        Some(switch) => {
            assert_eq!(config["memories.use_memories"], json!(switch), "{resume}");
            assert_eq!(
                config["memories.generate_memories"],
                json!(switch),
                "{resume}"
            );
        }
        None => assert!(config.is_null(), "{resume}"),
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
    scripted.service.attach_session(queue);
    let release = Arc::clone(&scripted.dependencies.release);
    let service = Arc::clone(&scripted.service);
    let held = tokio::spawn(async move {
        release
            .let_go(
                &service,
                THREAD.to_owned(),
                session_id,
                CodexMemorySwitch::of(auto_memory, Path::new("/project")),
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
