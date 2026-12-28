use std::sync::Arc;

use rstest::rstest;
use serde_json::json;
use sidekicks_provider::driver::daemon_stop::{DaemonStopIntent, daemon_stop_deadline};
use sidekicks_provider::driver::test_registry::new_session_id;
use sidekicks_provider::runtime_binding::test_store::test_provider_account_id;
use tokio::task::JoinHandle;

use super::CodexServiceRegistry;
use crate::service::supervisor::test_service::{
    ScriptedCodexService, start_scripted_terminal_service,
};

mod account_home;
mod former_services;
mod hooks;
mod socket_link;
mod stand_in;
mod switching_home;

const THREAD: &str = "thread-1";

// Fails when the switch-off waits for the service to be free before it answers, or when its
// retirement reads the conversations inside the service, or stops it, before a conversation a
// session moved off it lets go once its command ends.
#[tokio::test]
async fn the_switch_off_retires_once_a_held_conversation_lets_go() {
    let mut scripted = start_scripted_terminal_service();
    let registry = CodexServiceRegistry::holding(&scripted);
    hold_with_a_running_command(&mut scripted).await;

    let retiring = switch_off(&registry);
    let_the_hold_go(&mut scripted).await;
    let loaded = scripted.next_request("thread/loaded/list").await;
    let is_retired_before_the_read = retiring.is_finished();
    scripted.script.answer(&loaded, &json!({"data": []}));
    // Retirement checks again after taking the terminal switch lock.
    let recheck = scripted.next_request("thread/loaded/list").await;
    scripted.script.answer(&recheck, &json!({"data": []}));
    retiring.await.expect("the retirement ends");

    assert!(!is_retired_before_the_read);
    assert!(!scripted.service.is_serving());
}

// A failed wait keeps the service available for a later stop without accepting new messages
// on it or displacing a service the folder took meanwhile.
#[rstest]
#[case::the_slot_left_empty(false)]
#[case::the_slot_filled_meanwhile(true)]
#[tokio::test]
async fn a_failed_switch_off_wait_keeps_the_service_without_reclaiming_its_slot(
    #[case] is_slot_filled: bool,
) {
    let mut scripted = start_scripted_terminal_service();
    let registry = CodexServiceRegistry::holding(&scripted);

    let retiring = switch_off(&registry);
    let loaded = scripted.next_request("thread/loaded/list").await;
    let filling = if is_slot_filled {
        Some(
            registry
                .service_for(&test_provider_account_id())
                .await
                .expect("the home resolves"),
        )
    } else {
        None
    };
    scripted
        .script
        .send(&json!({"jsonrpc": "2.0", "id": loaded["id"],
        "error": {"code": -32603, "message": "the read failed"}}));
    retiring.await.expect("the retirement ends");
    let registered = registry.services();
    let lasting = registry.lasting_services();
    registry
        .shutdown(DaemonStopIntent::Stop, daemon_stop_deadline())
        .await;

    assert_eq!(
        lasting
            .iter()
            .filter(|service| Arc::ptr_eq(service, &scripted.service))
            .count(),
        1,
        "the retiring service must remain registered exactly once"
    );
    if let Some(expected) = filling {
        assert!(
            registered.len() == 1 && Arc::ptr_eq(&registered[0], &expected),
            "the folder's service is not the one expected"
        );
    } else {
        assert!(registered.is_empty(), "the switch is off");
    }
}

// Holds `THREAD` on the scripted service for a session, answering the first list read with one
// running command.
async fn hold_with_a_running_command(scripted: &mut ScriptedCodexService) {
    let session_id = new_session_id();
    let (sender, _receiver) = crate::session::inbound::codex_session_inbound(session_id);
    scripted.service.attach_session(sender.clone());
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
                &sender,
                test_provider_account_id(),
                None,
            )
            .await;
        service.detach_session(&sender);
    });
    let list = scripted
        .next_request("thread/backgroundTerminals/list")
        .await;
    scripted
        .script
        .answer(&list, &json!({"data": [{"processId": "41"}]}));
    held.await.expect("the hold ends");
}

// Lets the held conversation go: it goes idle with no command left, and Codex unsubscribes it.
async fn let_the_hold_go(scripted: &mut ScriptedCodexService) {
    scripted
        .script
        .send(&json!({"jsonrpc": "2.0", "method": "thread/status/changed",
        "params": {"threadId": THREAD, "status": {"type": "idle"}}}));
    let list = scripted
        .next_request("thread/backgroundTerminals/list")
        .await;
    scripted.script.answer(&list, &json!({"data": []}));
    let unsubscribe = scripted.next_request("thread/unsubscribe").await;
    scripted
        .script
        .answer(&unsubscribe, &json!({"status": "unsubscribed"}));
}

// Turns the folder's terminal service off, which answers before the service is free: it leaves
// the folder at once, and its retirement's task is answered.
fn switch_off(registry: &CodexServiceRegistry) -> JoinHandle<()> {
    let retiring = registry
        .stop_terminal_service(None)
        .expect("the folder's terminal service is retired");
    assert!(
        registry.services().is_empty(),
        "the service still holds the folder"
    );
    retiring
}
