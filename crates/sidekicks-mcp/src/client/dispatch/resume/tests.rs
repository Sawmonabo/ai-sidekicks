use std::sync::Arc;

use serde_json::json;
use sidekicks_contracts::mcp::server::config::McpServerAddress;
use tokio::time::{Duration, timeout};
use tokio_util::sync::CancellationToken;

use crate::client::connection::standing::McpStandingConnection;
use crate::client::dispatch::tests::{
    Fixture, StoredReceipt, receipt_without_task, silent_call_server, task_server,
};
use crate::client::dispatch::{McpCallCompletionError, McpToolDispatchError};
use crate::client::tasks::McpTaskContact::{NotConfigured, Reached, Reconfigured};
use crate::client::tasks::{McpServerEndpoint, McpToolCallEnd};
use crate::client::test_server::{
    Reply, Responder, board_answer, completed, contact, input_required, method_not_found,
    text_result, track_call, tracked_end, tracker_digest, v1_status_reply, v2_task_server,
    wait_for_contact,
};
use crate::sign_in::address_digest::{ServerAddressDigest, ServerAddressKey};

mod live;
mod restart;

// Mutations: in `follow_across_reconnects`, return the `ConnectionClosed` end instead of waiting
// for the replacement, keep polling the closed connection, or resume before the replacement is
// published, so the follow never ends; in `poll_once`, go on polling a closed connection.
#[tokio::test(start_paused = true)]
async fn a_task_whose_connection_a_reconnect_replaces_is_followed_on_the_new_one_to_its_end() {
    let fixture = fixture_at_address().await;
    let (standing, old) = fixture.connect(working_task_server()).await;
    let contact = contact();
    let uncanceled = CancellationToken::new();

    let (dispatched, new) = tokio::join!(
        fixture.dispatch.call(
            &standing,
            standing.current(),
            track_call(),
            &contact,
            &uncanceled
        ),
        async {
            old.wait_until(|old| !old.requests("tasks/get").is_empty())
                .await;
            // The Reconnect publishes the new connection, then closes the old one under the
            // follow.
            let (_, new) = fixture
                .connect(task_server(|method, _| match method {
                    "tasks/get" => v1_status_reply("completed"),
                    "tasks/result" => Reply::Answer(json!({ "result": text_result("tracked") })),
                    _ => method_not_found(),
                }))
                .await;
            new
        },
    );
    let (end, written) = dispatched.expect("the call is dispatched").complete().await;

    assert_eq!(end.expect("the call ends"), tracked_end());
    written.expect("the caller writes the end");
    assert_eq!(
        fixture.receipts(),
        [address_task_receipt("completed", true)]
    );
    assert_eq!(
        old.requests("tasks/get").len(),
        1,
        "no poll after the close"
    );
    assert_eq!(
        new.requests("tasks/get").len(),
        1,
        "the next poll is on the new one"
    );
    assert_eq!(*contact.borrow(), Reached);
}

// Mutations: in `wait_for_replacement`, leave the contact as it was while the server is
// reconfigured; in `V2TaskAnswer::send`, wait for a connection of the task's endpoint, send over
// whatever connection is live, or report the answer sent.
#[tokio::test(start_paused = true)]
async fn a_question_answered_while_its_servers_address_changed_fails_at_once_and_sends_nothing() {
    let fixture = fixture_at_address().await;
    let (standing, old) = fixture
        .connect(v2_task_server(|_, _, _| input_required(&["k1"])))
        .await;
    let contact = contact();
    let uncanceled = CancellationToken::new();

    let (dispatched, (other, answered)) = tokio::join!(
        fixture.dispatch.call(
            &standing,
            standing.current(),
            track_call(),
            &contact,
            &uncanceled
        ),
        async {
            fixture.card.wait_until_taken(1).await;
            let (opened, other) = fixture
                .open(v2_task_server(|_, _, _| completed()), Some(&other_digest()))
                .await;
            fixture.client.add_connection(opened).await;
            let mut seen = contact.subscribe();
            seen.wait_for(|state| *state == Reconfigured)
                .await
                .expect("the contact stays open");
            let answered = timeout(
                Duration::from_secs(1),
                fixture.card.try_answer_open(board_answer()),
            )
            .await
            .expect("the answer fails at once");
            assert_eq!(
                fixture.card.open_questions().len(),
                1,
                "the question stays open to answer after the re-bind"
            );
            fixture.client.close_session(fixture.session_id).await;
            (other, answered)
        },
    );
    let (end, written) = dispatched.expect("the call is dispatched").complete().await;

    assert!(answered.is_err(), "the answer has no connection to go over");
    assert!(
        old.requests("tasks/update").is_empty(),
        "nothing is answered over the closed connection"
    );
    assert!(
        other.requests("tasks/update").is_empty(),
        "nothing is answered at another address"
    );
    assert!(
        other.requests("tasks/get").is_empty(),
        "nothing is polled at another address"
    );
    assert_eq!(
        end.expect("the call ends"),
        McpToolCallEnd::ConnectionClosed
    );
    assert!(matches!(written, Err(McpCallCompletionError::Settled)));
    let [stored] = <[_; 1]>::try_from(fixture.receipts()).expect("one receipt");
    assert_eq!(
        (stored.status.as_str(), stored.is_completed),
        ("unknown", true)
    );
}

// Mutation: in `call`, write the session's close row under the stop, which a backgrounded call
// takes too.
#[tokio::test(start_paused = true)]
async fn a_backgrounded_plain_call_cut_by_the_clients_stop_stays_in_flight() {
    let fixture = fixture_at_address().await;
    let (standing, server) = fixture.connect(silent_call_server()).await;
    let contact = contact();
    let uncanceled = CancellationToken::new();

    let (dispatched, ()) = tokio::join!(
        fixture.dispatch.call(
            &standing,
            standing.current(),
            track_call(),
            &contact,
            &uncanceled
        ),
        async {
            server
                .wait_until(|server| server.requests("tools/call").len() == 1)
                .await;
            fixture.move_to_background("command-1");
            fixture.client.stop().await;
        },
    );

    assert!(matches!(
        dispatched,
        Err(McpToolDispatchError::ClientStopping)
    ));
    assert_eq!(
        fixture.receipts(),
        [receipt_without_task("accepted", false)]
    );
}

// Mutation: in `wait_for_replacement`, write the caller's cancel through the session's close,
// which completes a backgrounded call without its hand-off.
#[tokio::test(start_paused = true)]
async fn a_backgrounded_task_canceled_while_waiting_for_its_replacement_keeps_its_hand_off_owed() {
    let fixture = fixture_at_address().await;
    let (standing, feed) = McpStandingConnection::new(CancellationToken::new());
    let (opened, server) = fixture
        .open(working_task_server(), fixture.address_digest.as_ref())
        .await;
    let connection = Arc::new(opened);
    feed.publish(Some(Arc::clone(&connection)));
    let contact = contact();
    let cancellation = CancellationToken::new();

    let (dispatched, ()) = tokio::join!(
        fixture.dispatch.call(
            &standing,
            standing.current(),
            track_call(),
            &contact,
            &cancellation
        ),
        async {
            server
                .wait_until(|server| !server.requests("tasks/get").is_empty())
                .await;
            fixture.move_to_background("command-1");
            feed.publish(None);
            connection.close().await;
            wait_for_contact(&contact, NotConfigured).await;
            cancellation.cancel();
        },
    );
    let (end, written) = dispatched.expect("the call is dispatched").complete().await;

    assert_eq!(
        end.expect("the call ends"),
        McpToolCallEnd::ConnectionClosed
    );
    assert!(
        matches!(written, Err(McpCallCompletionError::Write(_))),
        "a backgrounded call's end waits for its hand-off"
    );
    assert_eq!(
        fixture.receipts(),
        [address_task_receipt("accepted", false)],
        "the receipt stays in flight until handed over"
    );
}

/// A fixture whose connections reach the server `tracker` at its address.
async fn fixture_at_address() -> Fixture {
    let mut fixture = Fixture::new().await;
    fixture.address_digest = Some(tracker_digest());
    fixture
}

/// The keyed digest of another address the session's server `tracker` can be configured at.
fn other_digest() -> ServerAddressDigest {
    ServerAddressKey::of_test_fill(1)
        .digest(&McpServerAddress::new("https://other.example.com/mcp").expect("an address"))
}

/// A 2025-11-25 server whose task `task-1` reads `working` at every poll.
fn working_task_server() -> Responder {
    task_server(|method, _| match method {
        "tasks/get" => v1_status_reply("working"),
        _ => method_not_found(),
    })
}

/// The receipt of task `task-1` on the 2025-11-25 server `tracker` at its address, at `status`.
fn address_task_receipt(status: &str, is_completed: bool) -> StoredReceipt {
    let endpoint = McpServerEndpoint::at_address(&tracker_digest());
    StoredReceipt {
        status: status.to_owned(),
        is_started: true,
        is_completed,
        task: ["task-1", "v1", "tracker", endpoint.as_str()].map(|column| Some(column.to_owned())),
    }
}
