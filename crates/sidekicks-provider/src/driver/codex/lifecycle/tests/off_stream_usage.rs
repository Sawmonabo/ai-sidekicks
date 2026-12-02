//! An exported response on a thread no session streams: a search its thread's rollout file states
//! charged once while the export arrives, a search copied into a fork's file never, a thread no
//! session will ever hold charged to its account, a held response counted on its session once its
//! thread is listed, its file found wherever Codex keeps it, and a response kept as its launch ends
//! or handed to a session as it closes charged to its account once, its file's line passed over,
//! and written before the daemon's stop ends.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_std::mutex_lock::lock;
use sidekicks_std::unix_time::read_unix_time_ms;
use tokio::sync::oneshot;

use super::export_usage::{ExportingSession, counts, stamped_record};
use super::{TEST_TURN, answer_stopping_request};
use crate::bounded_poll::poll_until;
use crate::driver::codex::run::turn_end_waiters::CodexRecordExit;
use crate::driver::codex::service::supervisor::test_service::ScriptedCodexService;
use crate::driver::codex::session::inbound::CodexSessionInbound;
use crate::driver::codex::session::lifecycle_call::CodexLifecycleCall;
use crate::driver::codex::session::test_fixture::TEST_THREAD;
use crate::driver::codex::telemetry::completed_response::CodexCompletedResponse;
use crate::driver::codex::telemetry::exported_response::{
    CodexExportedResponse, CodexOffStreamPlacement,
};
use crate::driver::codex::telemetry::exports::tests::refused;
use crate::driver::daemon_stop::{DaemonStopIntent, daemon_stop_deadline};
use crate::driver::diagnostics::RecordedEvents;
use crate::runtime_binding::test_store::test_provider_account_id;
use crate::usage_delta_accountant::UsageAxisCounts;

/// The thread of a memory consolidation worker, which Codex holds neither loaded nor stored.
const WORKER_THREAD: &str = "worker-1";

/// The thread of a fork no listing names at first, which a later listing places below the
/// session's thread.
const LATE_LISTED_THREAD: &str = "fork-3";

impl ExportingSession {
    // Registers the session's usage record as its service's repricing intake.
    pub(super) fn register_repricing(&self) {
        let dependencies = self.live.scripted.service.dependencies();
        let repricing = Arc::clone(&self.usage);
        assert!(dependencies.request_held.register(repricing as _).is_ok());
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

// Answers the next two requests, the recorder's region read and the placed thread's lookup, which
// run on separate tasks, in whichever order they come: the lookup names `path`.
async fn answer_region_read_and_lookup(scripted: &mut ScriptedCodexService, path: &Path) {
    for _ in 0..2 {
        let request = scripted.script.next_sent().await;
        let result = match request["method"].as_str() {
            Some("config/read") => json!({"config": {}, "origins": {}}),
            Some("thread/read") => json!({"thread": {"id": LATE_LISTED_THREAD, "path": path}}),
            _ => panic!("an unasked request: {request}"),
        };
        scripted.script.answer(&request, &result);
    }
}

impl ExportingSession {
    // Exports one response of `counts` on the late-listed fork at `observed_at_ms`, answers its
    // walk with a listing that names it below the session's thread, then the recorder's region
    // read and the lookup of its file at `path`, which the placement's read of the file makes.
    async fn export_listed(&mut self, counts: &UsageAxisCounts, observed_at_ms: u64, path: &Path) {
        self.export_records(vec![stamped_record(
            LATE_LISTED_THREAD,
            counts,
            observed_at_ms,
        )])
        .await;
        let list = self.live.scripted.next_request("thread/list").await;
        self.live.scripted.script.answer(
            &list,
            &json!({
                "data": [{"id": LATE_LISTED_THREAD, "parentThreadId": TEST_THREAD}],
                "nextCursor": null,
            }),
        );
        answer_region_read_and_lookup(&mut self.live.scripted, path).await;
    }
}

// A response on the session's turn that no stream states, of 300 input and 20 output tokens at
// `at_ms`, on the test's account.
fn off_stream_response(at_ms: u64) -> CodexExportedResponse {
    CodexExportedResponse {
        response: CodexCompletedResponse {
            conversation_id: TEST_THREAD.to_owned(),
            model_id: FreeFormText::new("gpt-5".to_owned()).expect("the model fits"),
            service_tier: None,
            counts: counts(300, 20),
            observed_at_ms: at_ms,
            provider_account_id: Some(test_provider_account_id()),
        },
        placed: Some(CodexOffStreamPlacement::OnTurn {
            turn_id: TEST_TURN.to_owned(),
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

    assert_eq!(sessionless(&session), [(Some(300), Some(20))]);
}
