//! A fileless worker belongs to its account. A known session keeps its
//! late readings at shutdown. A reviewer retains its own billing identity.

use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_provider::bounded_poll::poll_until;
use sidekicks_provider::driver::daemon_stop::{DaemonStopIntent, daemon_stop_deadline};
use sidekicks_provider::driver::diagnostics::RecordedEvents;
use sidekicks_provider::runtime_binding::test_store::test_provider_account_id;
use sidekicks_std::mutex_lock::lock;
use sidekicks_std::unix_time::read_unix_time_ms;
use tokio::sync::oneshot;

use super::export_usage::{ExportingSession, counts, stamped_record};
use super::{TEST_TURN, answer_stopping_request};
use crate::run::turn_end_waiters::CodexRecordExit;
use crate::session::inbound::CodexSessionInbound;
use crate::session::lifecycle_call::CodexLifecycleCall;
use crate::session::test_fixture::TEST_THREAD;
use crate::telemetry::completed_response::CodexCompletedResponse;
use crate::telemetry::exported_response::{CodexExportedResponse, CodexOffStreamPlacement};
use crate::telemetry::exports::tests::refused;

/// The thread of a memory consolidation worker, which Codex holds neither loaded nor stored.
const WORKER_THREAD: &str = "worker-1";

// A response on a thread no listing names, which nothing joins and Codex holds neither loaded nor
// stored, is its account's spend outside any session: handed to the repricing once on the
// service's account, and on no session's receipt; the thread's next response is charged from the
// launch's memory with no walk, lookup or region read, and the first is not charged again. Killed
// by refusing it (nothing handed), by charging a thread with no lookup (no `thread/read`), by a
// placement or region forgotten (a request no one answers, so nothing more is handed) and by a
// charge repeated (three handed).
#[tokio::test]
async fn a_response_no_session_will_ever_hold_is_charged_to_its_account_once() {
    let recorded = RecordedEvents::default();
    let _recording = recorded.record_until_dropped();
    let mut session = ExportingSession::start(&[TEST_TURN]).await;
    session.register_repricing();
    // Observed before the session's turn began, so no turn covers it.
    let before_the_turn = read_unix_time_ms() - 60_000;

    session
        .export_unlisted(WORKER_THREAD, before_the_turn)
        .await;
    let read = session.live.scripted.next_request("thread/read").await;
    session.live.scripted.script.send(&json!({
        "jsonrpc": "2.0",
        "id": read["id"],
        "error": {"code": -32600, "message": format!("thread not loaded: {WORKER_THREAD}")},
    }));
    poll_until(|| sessionless(&session).len(), |handed| *handed >= 1).await;
    session
        .export_records(vec![stamped_record(
            WORKER_THREAD,
            &counts(40, 4),
            before_the_turn,
        )])
        .await;
    poll_until(|| sessionless(&session).len(), |handed| *handed >= 2).await;
    tokio::time::sleep(Duration::from_millis(10)).await;

    assert_eq!(
        sessionless(&session),
        [(Some(300), Some(20)), (Some(40), Some(4))]
    );
    assert!(
        lock(&session.usage.sessionless)
            .iter()
            .all(|request| request.provider_account_id == test_provider_account_id())
    );
    assert!(lock(&session.usage.metered).is_empty());
    assert_eq!(refused(&recorded), 0);
}

// A charge the session's task makes once the daemon's stop began, of a hand-over its record let go
// can no longer file, is written before the driver's shutdown ends, since the shutdown waits for
// the sessions' tasks before the export tasks their charges are written on. Real time once the
// session is set up, under the stop's own bound. Killed by waiting on the export tasks first
// (nothing written as the shutdown ends).
#[tokio::test]
async fn a_charge_a_session_makes_as_the_daemon_stops_is_written_before_the_stop_ends() {
    let mut session = ExportingSession::start(&[TEST_TURN]).await;
    session.register_repricing();
    // The daemon's driver writes its sessions' charges on its own export tasks, as here.
    let spend = Arc::clone(
        session
            .live
            .scripted
            .service
            .dependencies()
            .exports
            .sessionless_spend(),
    );
    session.live.driver.export_tasks = spend.tasks().clone();
    let hand_over = vec![off_stream_response(read_unix_time_ms())];
    let region_read = let_go_ahead_of(&mut session, hand_over).await;
    tokio::time::resume();
    let parts = Arc::clone(session.live.driver.parts().expect("the driver composes"));

    let shutdown = session
        .live
        .driver
        .shutdown(DaemonStopIntent::Restart, daemon_stop_deadline());
    tokio::pin!(shutdown);
    // The stop leaves the session's slot just before it waits on the driver's tasks.
    tokio::select! {
        () = &mut shutdown => panic!("the stop waits for the session's charge"),
        _left = poll_until(|| parts.slots.held_sessions(), Vec::is_empty) => {}
    }
    session
        .live
        .scripted
        .script
        .answer(&region_read, &json!({"config": {}, "origins": {}}));
    shutdown.await;

    assert_eq!(
        sessionless(&session),
        Vec::<(Option<u64>, Option<u64>)>::new()
    );
    let rows = lock(&session.usage.metered);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].session_id, session.live.session_id);
    assert_eq!(
        rows[0].provider_account_id,
        Some(test_provider_account_id())
    );
    assert_eq!(rows[0].delta.axis_deltas.input, Some(300));
    assert_eq!(rows[0].delta.axis_deltas.output, Some(20));
}

#[test]
fn a_review_filed_on_a_session_turn_never_bills_the_parent_turn() {
    let mut review = off_stream_response(0);
    review.response.conversation_id = WORKER_THREAD.to_owned();
    let filing_turn = Some(TEST_TURN.to_owned());
    let fileless = review.meter(filing_turn.clone());
    assert_eq!(fileless.attributed_turn_id, filing_turn);
    assert!(fileless.billing_turn.is_none());

    review.placed = Some(CodexOffStreamPlacement::OnTurn {
        turn_id: TEST_TURN.to_owned(),
        binding_id: None,
        is_fileless: false,
    });
    let pending = review
        .meter(filing_turn.clone())
        .billing_turn
        .expect("a file may identify it");
    assert_eq!(pending.thread_id.as_str(), WORKER_THREAD);
    assert!(pending.turn_id.is_none());

    review.response.turn_id = Some("review-turn".to_owned());
    let own = review
        .meter(filing_turn)
        .billing_turn
        .expect("the reviewer named a turn");
    assert_eq!(own.thread_id, pending.thread_id);
    assert_eq!(own.turn_id.expect("a turn").as_str(), "review-turn");
}

// A response on the session's turn that no stream states, of 300 input and 20 output tokens at
// `at_ms`, on the test's account.
fn off_stream_response(at_ms: u64) -> CodexExportedResponse {
    CodexExportedResponse {
        response: CodexCompletedResponse {
            conversation_id: TEST_THREAD.to_owned(),
            turn_id: None,
            request_model: true,
            effort: None,
            model_id: FreeFormText::new("gpt-5".to_owned()).expect("the model fits"),
            service_tier: None,
            counts: counts(300, 20),
            observed_at_ms: at_ms,
            provider_account_id: Some(test_provider_account_id()),
        },
        placed: Some(CodexOffStreamPlacement::OnTurn {
            turn_id: TEST_TURN.to_owned(),
            binding_id: None,
            is_fileless: true,
        }),
        rollout: None,
    }
}

// Lets the session's record go with `exported` queued behind the let-go, so the session's task
// takes the hand-over once the record is gone; answers what the let-go sends, and answers the
// region read the hand-over's charge then waits on unanswered.
async fn let_go_ahead_of(
    session: &mut ExportingSession,
    exported: Vec<CodexExportedResponse>,
) -> Value {
    let service = &session.live.scripted.service;
    let session_id = session.live.session_id;
    let (reply, let_go) = oneshot::channel();
    let let_go_call = CodexLifecycleCall::LetGo {
        exit: CodexRecordExit::SessionClosed,
        reply,
    };
    let lifecycle = CodexSessionInbound::Lifecycle(let_go_call);
    assert!(service.push_session_item(&session_id, lifecycle).is_ok());
    let hand_over = CodexSessionInbound::ExportedResponses(exported);
    assert!(service.push_session_item(&session_id, hand_over).is_ok());
    tokio::pin!(let_go);
    let script = &mut session.live.scripted.script;
    let mut is_let_go = false;
    let mut region_read = None;
    while !is_let_go || region_read.is_none() {
        tokio::select! {
            gone = &mut let_go, if !is_let_go => {
                gone.expect("the record is let go");
                is_let_go = true;
            }
            sent = script.next_sent(), if region_read.is_none() => {
                if sent["method"] == "config/read" {
                    region_read = Some(sent);
                } else {
                    answer_stopping_request(script, &sent);
                }
            }
        }
    }
    region_read.expect("the hand-over's charge reads its region")
}

impl ExportingSession {
    // Registers the session's usage record as its service's repricing intake.
    pub(super) fn register_repricing(&self) {
        let spend = self
            .live
            .scripted
            .service
            .dependencies()
            .exports
            .sessionless_spend();
        let repricing = Arc::clone(&self.usage);
        assert!(spend.request_held().register(repricing as _).is_ok());
    }

    // Exports one response on `thread_id` observed at `observed_at_ms`, then answers the two
    // walks of its thread, the export's and the next export's retry, with a listing that lacks it.
    async fn export_unlisted(&mut self, thread_id: &str, observed_at_ms: u64) {
        let record = stamped_record(thread_id, &counts(300, 20), observed_at_ms);
        self.export_records(vec![record]).await;
        let unlisted = json!({"data": [], "nextCursor": null});
        let list = self.live.scripted.next_request("thread/list").await;
        self.live.scripted.script.answer(&list, &unlisted);
        self.export_records(Vec::new()).await;
        let list = self.live.scripted.next_request("thread/list").await;
        self.live.scripted.script.answer(&list, &unlisted);
    }
}

// The input and output of each request handed to the repricing as no session's.
fn sessionless(session: &ExportingSession) -> Vec<(Option<u64>, Option<u64>)> {
    lock(&session.usage.sessionless)
        .iter()
        .map(|request| {
            let count = |figure: Option<SafeInt<0>>| figure.map(SafeInt::get);
            (
                count(request.spend.input_tokens),
                count(request.spend.output_tokens),
            )
        })
        .collect()
}
