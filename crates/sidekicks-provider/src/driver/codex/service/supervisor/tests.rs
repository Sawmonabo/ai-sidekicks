use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};
use sidekicks_contracts::run::control::ProcessExit;

use super::test_service::{ExitsHeard, start_scripted_account_service_reporting_to};
use crate::driver::codex::session::inbound::CodexSessionInbound;
use crate::driver::codex::session::state::CODEX_THREAD_FRAME_ROUTER_CONFIG;
use crate::driver::codex::session::test_fixture::{TEST_THREAD, TestCodexSession};

/// How long the test waits for a free check that must come, long enough for a loaded machine.
const CHECK_WAIT: Duration = Duration::from_secs(10);

// A request the service leaves unanswered from 0 s times out at 60 s, and the service is ended at
// 120 s with 120 silent seconds. Killed by a watch that waits its whole limit after the timeout,
// which ends the service at 180 s.
#[tokio::test(start_paused = true)]
async fn a_service_silent_since_a_request_is_ended_at_the_limit_after_its_send() {
    let (heard, mut exits, _recoveries) = ExitsHeard::new();
    let scripted = start_scripted_account_service_reporting_to(Arc::new(heard));
    scripted.mark_started();
    let connection = scripted
        .service
        .connection()
        .expect("the scripted connection is up");
    let sent = tokio::time::Instant::now();
    tokio::spawn(async move { connection.request("thread/read", &json!({})).await });

    let exit = exits.recv().await.expect("the service's end is told");
    let ended_after = sent.elapsed();

    assert_eq!(ended_after, Duration::from_secs(120));
    let Some(ProcessExit::Silent(silent)) = exit else {
        panic!("the service ended as {exit:?}");
    };
    assert_eq!(silent.silent_seconds.get(), 120);
}

// A frame of a conversation no session registers is reported at its deadline, though no later
// frame is routed, so a registration after the deadline releases nothing. Killed by an expiry run
// only as the next frame is routed (the late registration hands the frame to the session).
#[tokio::test(start_paused = true)]
async fn a_held_frame_expires_at_its_deadline_with_no_later_frame() {
    let mut session = TestCodexSession::start().await;
    let send = |session: &TestCodexSession, method: &str, params: Value| {
        session
            .scripted
            .script
            .send(&json!({"jsonrpc": "2.0", "method": method, "params": params}));
    };
    let marker = |session: &TestCodexSession, status: &str| {
        send(
            session,
            "thread/status/changed",
            json!({"threadId": TEST_THREAD, "status": {"type": status}}),
        );
    };
    send(
        &session,
        "turn/started",
        json!({"threadId": "late-helper",
            "turn": {"id": "turn-late", "items": [], "status": "inProgress"}}),
    );
    marker(&session, "active");
    reached_until(&mut session, "active").await;
    tokio::time::sleep(
        CODEX_THREAD_FRAME_ROUTER_CONFIG.pending_registration_timeout + Duration::from_secs(1),
    )
    .await;
    session
        .task
        .record
        .service
        .register_thread("late-helper".to_owned(), session.task.record.session_id);
    marker(&session, "idle");

    assert_eq!(reached_until(&mut session, "idle").await, Vec::new());
}

// The frames that reach the session up to the marker `status`, each by its method and thread.
async fn reached_until(session: &mut TestCodexSession, status: &str) -> Vec<(String, Value)> {
    let mut reached = Vec::new();
    loop {
        let item = tokio::time::timeout(CHECK_WAIT, session.task.next_item())
            .await
            .expect("the marker reaches the session");
        let CodexSessionInbound::Frame { method, params } = item else {
            continue;
        };
        let params: Value = serde_json::from_str(params.get()).expect("the params are JSON");
        if method == "thread/status/changed" && params["status"]["type"] == status {
            return reached;
        }
        reached.push((method, params["threadId"].clone()));
    }
}
