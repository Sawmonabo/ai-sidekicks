use std::sync::Arc;

use rstest::rstest;
use serde_json::{Value, json};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_provider::driver::test_registry::new_session_id;
use sidekicks_provider::runtime_binding::test_store::test_provider_account_id;

use crate::service::supervisor::test_service::{
    ScriptedCodexService, start_scripted_codex_service,
};
use crate::session::inbound::{CodexSessionInboundReceiver, codex_session_inbound};

const THREAD: &str = "thread-1";

// Fails when a session's close leaves a command of a conversation it moved off running, skips a
// page of the list, does not have Codex drop the ended commands' records, or lets go of the
// conversation while its list still shows a command.
#[tokio::test]
async fn ending_a_session_terminates_every_listed_command_then_cleans_then_unsubscribes() {
    let mut scripted = start_scripted_codex_service();
    let (session_id, _received) = hold_with_a_running_command(&mut scripted).await;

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

// Recover a hold via the live command list alone. A stale read cannot revive a released hold.
#[rstest]
#[case::running(false, false)]
#[case::released_while_reading(true, false)]
#[case::closed_while_disconnected(false, true)]
#[tokio::test]
async fn a_held_conversation_checks_commands_without_loading_the_thread(
    #[case] is_released: bool,
    #[case] is_closing: bool,
) {
    let scripted = &mut start_scripted_codex_service();
    let (session_id, _held) = hold_with_a_running_command(scripted).await;

    let release = Arc::clone(&scripted.dependencies.release);
    if is_closing {
        let connection = scripted.publish_reconnecting();
        release.forget_session(&session_id, None).await;
        let mut drained = std::pin::pin!(release.when_none_held_on(scripted.service.id()));
        assert!(futures::poll!(drained.as_mut()).is_pending());
        scripted.publish_up(connection);
    }
    let service = Arc::clone(&scripted.service);
    let reconciling = tokio::spawn(async move { release.reconcile_service(service.id()).await });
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
    if is_released {
        scripted.script.send(&json!({
            "jsonrpc": "2.0", "method": "thread/status/changed",
            "params": {"threadId": THREAD, "status": {"type": "idle"}},
        }));
    }
    scripted.script.answer(&listed, &json!({"data": []}));
    let unsubscribe = next_thread_request(scripted, "thread/unsubscribe").await;
    scripted.script.answer(&unsubscribe, &json!({}));
    reconciling.await.expect("the idle thread is released");
    assert_eq!(
        scripted.service.threads_of(&session_id),
        Vec::<String>::new()
    );
    assert!(scripted.script.sent.try_recv().is_err());
}

// Hold `THREAD` for the original queue, with one running command.
async fn hold_with_a_running_command(
    scripted: &mut ScriptedCodexService,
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
        release
            .let_go(
                &service,
                &service.connection().expect("connected"),
                THREAD.to_owned(),
                &queue,
                test_provider_account_id(),
                None,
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
