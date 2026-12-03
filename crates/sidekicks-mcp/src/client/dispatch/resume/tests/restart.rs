use rstest::rstest;
use serde_json::json;
use sidekicks_provider::port::question::is_tool_server_request_id;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

use super::live::task_elicitation;
use super::{address_task_receipt, fixture_at_address};
use crate::client::connection::standing::McpStandingConnection;
use crate::client::dispatch::McpDispatchedCall;
use crate::client::dispatch::tests::{Fixture, left_in_flight, task_server};
use crate::client::tasks::{McpServerEndpoint, McpTaskContact, McpTaskGeneration, McpToolCallEnd};
use crate::client::test_server::{
    Reply, Responder, board_accepted, board_answer, completed, contact, input_required,
    method_not_found, text_result, tracked_end, tracker_digest, v1_status_reply, v2_task_server,
};
use crate::command_receipts::InFlightReceipt;

/// The receipt of a 2025-11-25 task on the tracker at its address, left in flight.
async fn v1_left_in_flight(fixture: &Fixture) -> InFlightReceipt {
    let endpoint = McpServerEndpoint::at_address(&tracker_digest());
    left_in_flight(fixture, Some((McpTaskGeneration::V1, endpoint))).await
}

/// Resumes `receipt` over `standing` as the restart's sweep does.
async fn resume(
    fixture: &Fixture,
    standing: &McpStandingConnection,
    receipt: InFlightReceipt,
    contact: &watch::Sender<McpTaskContact>,
    cancellation: &CancellationToken,
) -> McpDispatchedCall {
    Box::pin(
        fixture
            .dispatch
            .resume(standing, receipt, contact, cancellation),
    )
    .await
    .expect("the receipt is resumed")
}

/// A 2025-11-25 server's error answer with `code`.
fn error_reply(code: i64) -> Reply {
    Reply::Answer(json!({ "error": { "code": code, "message": "not now" } }))
}

/// The answer to `tasks/result` once the task ended: the result [`text_result`] `tracked`.
fn tracked_result() -> Reply {
    Reply::Answer(json!({ "result": text_result("tracked") }))
}

/// A 2025-11-25 server whose task `task-1` waits on input at every poll, its held `tasks/result`
/// asking [`task_elicitation`] and never answering, and whose `tasks/cancel` is answered through
/// `cancel_reply` with how many came before.
fn waiting_task_server(mut cancel_reply: impl FnMut(usize) -> Reply + Send + 'static) -> Responder {
    task_server(move |method, earlier| match method {
        "tasks/get" => v1_status_reply("input_required"),
        "tasks/result" => Reply::AskThenSilent {
            request: task_elicitation("first"),
        },
        "tasks/cancel" => cancel_reply(earlier),
        _ => method_not_found(),
    })
}

// Mutations: in `resume_task`, skip a 2026-07-28 task's inputs after a restart, or adopt asked
// keys no watch holds.
#[tokio::test(start_paused = true)]
async fn a_2026_07_28_task_resumed_waiting_on_input_asks_it_anew() {
    let fixture = fixture_at_address().await;
    let (standing, server) = fixture
        .connect(v2_task_server(|_, updates, _| {
            if updates == 0 {
                input_required(&["k1"])
            } else {
                completed()
            }
        }))
        .await;
    let contact = contact();
    let endpoint = McpServerEndpoint::at_address(&tracker_digest());
    let receipt = left_in_flight(&fixture, Some((McpTaskGeneration::V2, endpoint))).await;

    let uncanceled = CancellationToken::new();
    let (dispatched, ()) = tokio::join!(
        resume(&fixture, &standing, receipt, &contact, &uncanceled),
        async {
            fixture.card.wait_until_taken(1).await;
            fixture.card.answer_open(board_answer()).await;
        },
    );
    let (end, written) = dispatched.complete().await;

    let taken = fixture.card.taken();
    assert_eq!(taken.len(), 1, "the input is asked once");
    assert!(
        is_tool_server_request_id(&taken[0].request_id),
        "under an id the client mints"
    );
    let updates = server.requests("tasks/update");
    assert_eq!(updates.len(), 1);
    assert_eq!(
        updates[0].1["params"]["inputResponses"]["k1"],
        board_accepted()
    );
    assert_eq!(end.expect("the call ends"), tracked_end());
    written.expect("the caller writes the end");
    let [stored] = <[_; 1]>::try_from(fixture.receipts()).expect("one receipt");
    assert_eq!(
        (stored.status.as_str(), stored.is_completed),
        ("completed", true)
    );
}

// Mutations: in `poll_once`, hold `tasks/result` before the restart's cancel is answered; in
// `follow_task`, owe no cancel after a restart; in `cancel_after_restart`, settle the cancel when
// its send fails, or hold `tasks/result` until it is sent again; in `outcome_of`, write `failed`
// for a lost input.
#[rstest]
#[case::taken(|_| v1_status_reply("cancelled"), 1)]
#[case::sent_again_after_a_failed_send(
    |earlier| if earlier == 0 { error_reply(-32603) } else { v1_status_reply("cancelled") },
    2
)]
#[tokio::test(start_paused = true)]
async fn a_task_resumed_waiting_on_input_is_canceled_before_its_result_is_held(
    #[case] cancel_reply: fn(usize) -> Reply,
    #[case] expected_cancels: usize,
) {
    let fixture = fixture_at_address().await;
    let (standing, server) = fixture.connect(waiting_task_server(cancel_reply)).await;
    let contact = contact();
    let receipt = v1_left_in_flight(&fixture).await;

    let dispatched = resume(
        &fixture,
        &standing,
        receipt,
        &contact,
        &CancellationToken::new(),
    )
    .await;
    let (end, written) = dispatched.complete().await;

    assert_eq!(server.requests("tasks/cancel").len(), expected_cancels);
    assert!(
        server.requests("tasks/result").is_empty(),
        "no result is held while the cancel is owed"
    );
    assert!(
        fixture.card.taken().is_empty(),
        "the server's question never reaches the card"
    );
    assert_eq!(end.expect("the call ends"), McpToolCallEnd::InputLost);
    written.expect("the caller writes the end");
    assert_eq!(fixture.receipts(), [address_task_receipt("unknown", true)]);
}

// Mutation: in `cancel_after_restart`, keep the cancel owed when a poll reads another status, so
// the later `input_required` cancels again instead of holding the result.
#[tokio::test(start_paused = true)]
async fn a_failed_restart_cancel_is_owed_no_more_once_the_task_stops_waiting_on_input() {
    let fixture = fixture_at_address().await;
    let (standing, server) = fixture
        .connect(task_server(|method, earlier| match (method, earlier) {
            ("tasks/get", 0 | 2) => v1_status_reply("input_required"),
            ("tasks/get", 1) => v1_status_reply("working"),
            ("tasks/get", _) => v1_status_reply("completed"),
            ("tasks/result", 0) => Reply::Silent,
            ("tasks/result", _) => tracked_result(),
            ("tasks/cancel", _) => error_reply(-32603),
            _ => method_not_found(),
        }))
        .await;
    let contact = contact();
    let receipt = v1_left_in_flight(&fixture).await;

    let dispatched = resume(
        &fixture,
        &standing,
        receipt,
        &contact,
        &CancellationToken::new(),
    )
    .await;
    let (end, written) = dispatched.complete().await;

    assert_eq!(
        server.requests("tasks/cancel").len(),
        1,
        "only the failed one"
    );
    assert_eq!(
        server.requests("tasks/result").len(),
        2,
        "held at the later input_required, then read at the end"
    );
    assert_eq!(end.expect("the call ends"), tracked_end());
    written.expect("the caller writes the end");
    assert_eq!(
        fixture.receipts(),
        [address_task_receipt("completed", true)]
    );
}
