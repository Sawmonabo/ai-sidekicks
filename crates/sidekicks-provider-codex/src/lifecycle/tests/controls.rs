//! A live session's service restarted after the executor's end, and a compaction the person
//! asked for, run in a turn of Codex's own that holds back the session's turns, settled on Codex's
//! compaction item in that turn, past another turn Codex started first, or failed in Codex's
//! words, through the driver.

use std::future::poll_fn;
use std::pin::pin;
use std::sync::{Arc, OnceLock};
use std::task::Poll;
use std::time::Duration;

use serde_json::{Value, json};
use sidekicks_contracts::event::usage::SessionContextCompactedPayload;
use sidekicks_contracts::provider::driver::compaction::{CompactionAnswer, CompactionFailure};
use sidekicks_contracts::run::control::ProcessExit;
use sidekicks_provider::driver::contract::error::read_provider_words;
use sidekicks_provider::driver::contract::params_and_results::CompactContextParams;
use sidekicks_provider::port::run_host::test_host::EngineCall;

use super::super::service_events::CodexDriverServiceEvents;
use super::LiveCodexSession;
use super::sessions::turn_request;
use crate::run::start::CODEX_TURN_START_TIMEOUT;
use crate::run::turn_end_waiters::CodexTurnEndDeadline;
use crate::service::supervisor::{
    CodexService,
    events::{CodexServiceEvents, CodexServiceRecoveryCause},
    start::compose_exec_relay,
    test_service::start_scripted_account_service_reporting_to,
};
use crate::session::errors::CodexError;
use crate::session::test_fixture::TEST_THREAD;
use crate::session::test_fixture::messages::{turn_completed, turn_reply, turn_started};

/// The turn Codex runs a compaction in.
const COMPACTION_TURN: &str = "turn-compaction";

/// A turn Codex starts by itself just before its compaction's, such as a goal's next turn.
const GOAL_TURN: &str = "turn-goal";

/// How long a test watches for a turn start the compaction holds back.
const HELD_START_WATCH: Duration = Duration::from_millis(300);

// A service's events that reach the driver's only for an executor's end, once the driver is
// built on the service.
#[derive(Default)]
struct DriverExecutorEnds(OnceLock<CodexDriverServiceEvents>);

// Driven through the callback the service's relay is composed with, so killed by that callback or
// the driver's handler restarting the service outside the recovery's mark, as the supervisor's own
// planned restart does, which resumes none of the home's live sessions.
#[tokio::test]
async fn an_executor_s_end_restarts_its_service_under_the_recovery_s_mark() {
    let ends = Arc::new(DriverExecutorEnds::default());
    let held = start_scripted_account_service_reporting_to(Arc::clone(&ends) as _);
    held.mark_started();
    let LiveCodexSession {
        driver, scripted, ..
    } = LiveCodexSession::on_held_service(held, &[]).await;
    let parts = Arc::clone(driver.parts().expect("the driver composes"));
    assert!(
        ends.0
            .set(CodexDriverServiceEvents::new(Arc::clone(&driver.link)))
            .is_ok()
    );
    let relay = scripted
        .service
        .exec_relay_or_insert_with(|| compose_exec_relay(&scripted.service));

    relay.report_executor_ended();

    assert!(
        parts.recovery.is_restarting(scripted.service.id()),
        "the restart runs under the recovery's mark"
    );
}

// A compaction ends applied once Codex completes its compaction item, which lands the session's
// compacted row on the session itself, since no run takes the compaction's turn. Killed by waiting
// on any frame Codex does not send, which leaves the wait unsettled until the timeout fails it, and
// by opening a run for the compaction's turn instead of holding it: no turn is then proven the
// compaction's, so its item settles nothing and the compaction never ends applied.
#[tokio::test]
async fn a_compaction_ends_applied_on_codexs_compaction_item() {
    let LiveCodexSession {
        driver,
        session_id,
        mut scripted,
        engine,
        ..
    } = LiveCodexSession::idle().await;
    let compacting = driver.compact_context(CompactContextParams {
        session_id,
        run_id: None,
    });
    let answering = async {
        let request = scripted.next_request("thread/compact/start").await;
        let script = &scripted.script;
        script.answer(&request, &json!({}));
        script.send(&turn_started(COMPACTION_TURN));
        for method in ["item/started", "item/completed"] {
            script.send(&compaction_item_frame(method));
        }
        let turn_end = turn_completed(TEST_THREAD, COMPACTION_TURN, "completed");
        script.send(&turn_end);
    };

    // The wait has no limit of its own, so a miss fails here rather than hanging.
    let (compacted, ()) = tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(compacting, answering)
    })
    .await
    .expect("the compaction settles");

    assert_eq!(
        compacted.expect("the compaction is answered"),
        CompactionAnswer::Applied {}
    );
    // The wait settles before the item's row goes out, so the row is waited for.
    let compacted_row = tokio::time::timeout(
        Duration::from_secs(10),
        engine.wait_until(|calls| {
            calls.iter().find_map(|call| {
                let EngineCall::Deliver(delivery) = call else {
                    return None;
                };
                let payload = delivery.payload.as_ref()?;
                // Only the compacted row reads as one, its members closed to any other's.
                let is_compacted_row = delivery.kind == "sessionEvent"
                    && serde_json::from_value::<SessionContextCompactedPayload>(payload.clone())
                        .is_ok();
                is_compacted_row.then(|| payload.clone())
            })
        }),
    )
    .await
    .expect("the compacted row goes out");
    assert_eq!(compacted_row["provider"], "codex");
    assert!(compacted_row.get("runId").is_none(), "{compacted_row}");
}

// A compaction whose turn fails ends `failed {notCompacted}` with Codex's reason, its framing
// taken off, and a run's turn start asked for meanwhile waits until the compaction's turn ends
// before it goes out. Killed by settling on a turn the compaction does not run in, by keeping
// Codex's framing, and by sending the turn while the compaction is marked: the start's begin call
// reaches the session's task ahead of Codex's compaction frames, so a start that does not wait
// sends its turn before those frames are read, which the watch sees.
#[tokio::test]
async fn a_failed_codex_compaction_ends_not_compacted_with_codexs_words() {
    let LiveCodexSession {
        driver,
        session_id,
        run_id,
        binding_id,
        mut scripted,
        ..
    } = LiveCodexSession::idle().await;
    let parts = Arc::clone(driver.parts().expect("the driver composes"));
    let inbound = parts
        .slots
        .require_live(session_id)
        .expect("the session is live");
    let compacting = driver.compact_context(CompactContextParams {
        session_id,
        run_id: None,
    });
    let failure = json!({
        "message": "Error running remote compact task: You’ve hit your usage limit.",
        "codexErrorInfo": "usageLimitExceeded",
    });
    let deadline = CodexTurnEndDeadline::new(CODEX_TURN_START_TIMEOUT);
    let answering = async {
        let request = scripted.next_request("thread/compact/start").await;
        let start = parts.run_start.start_turn(
            &inbound,
            run_id,
            binding_id,
            turn_request(),
            None,
            &deadline,
        );
        let mut start = pin!(start);
        // Polled once with the compaction marked, before Codex answers, so its begin call is
        // queued on the session's task ahead of every compaction frame below.
        poll_fn(|context| {
            assert!(
                start.as_mut().poll(context).is_pending(),
                "the start waits on its task"
            );
            Poll::Ready(())
        })
        .await;
        let compaction_turn = async {
            let script = &scripted.script;
            script.answer(&request, &json!({}));
            script.send(&turn_started(COMPACTION_TURN));
            script.send(&compaction_item_frame("item/started"));
            script.send(&compaction_frame(
                "error",
                json!({"error": failure, "willRetry": false}),
            ));
            assert!(
                scripted
                    .script
                    .next_sent_within(HELD_START_WATCH)
                    .await
                    .is_none(),
                "no turn starts while the compaction is marked"
            );
            let turn_end = json!({
                "turn": {"id": COMPACTION_TURN, "items": [], "status": "failed", "error": failure},
            });
            scripted
                .script
                .send(&compaction_frame("turn/completed", turn_end));
            let turn_start = scripted.next_request("turn/start").await;
            scripted.script.answer(&turn_start, &turn_reply("turn-2"));
        };
        let (started, ()) = tokio::join!(start, compaction_turn);
        started
    };

    let (compacted, started) = tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(compacting, answering)
    })
    .await
    .expect("the compaction settles");

    started.expect("the run's turn starts once the compaction's turn ended");
    assert_eq!(
        compacted.expect("the compaction is answered"),
        CompactionAnswer::Failed {
            reason: CompactionFailure::NotCompacted,
            detail: read_provider_words("You’ve hit your usage limit."),
        }
    );
}

// A compaction asked as Codex starts another turn by itself, which Codex's compaction replaces,
// ends applied on the compaction item of its own turn: the replaced turn, given back at its end,
// has its run's opening attempted, which fails on this session with no binding to open, the
// compaction's own turn has none attempted, and no turn is interrupted. Killed by deleting the
// proof: the compaction's turn then ends unproven and is given back too, a second opening is
// attempted, and the wait never settles.
#[tokio::test]
async fn a_codex_compaction_settles_on_the_turn_its_item_confirms() {
    let LiveCodexSession {
        driver,
        session_id,
        mut scripted,
        engine,
        ..
    } = LiveCodexSession::idle().await;
    let compacting = driver.compact_context(CompactContextParams {
        session_id,
        run_id: None,
    });
    let answering = async {
        let request = scripted.next_request("thread/compact/start").await;
        let script = &scripted.script;
        script.answer(&request, &json!({}));
        script.send(&turn_started(GOAL_TURN));
        script.send(&turn_completed(TEST_THREAD, GOAL_TURN, "interrupted"));
        script.send(&turn_started(COMPACTION_TURN));
        for method in ["item/started", "item/completed"] {
            script.send(&compaction_item_frame(method));
        }
        script.send(&turn_completed(TEST_THREAD, COMPACTION_TURN, "completed"));
    };

    let (compacted, ()) = tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(compacting, answering)
    })
    .await
    .expect("the compaction settles");

    assert_eq!(
        compacted.expect("the compaction is answered"),
        CompactionAnswer::Applied {}
    );
    // The compaction's turn ends after the wait settled, so its frames are given time to apply.
    let sent = scripted.script.next_sent_within(HELD_START_WATCH).await;
    assert!(sent.is_none(), "no turn is interrupted: {sent:?}");
    let run_opens = engine
        .calls()
        .iter()
        .filter(|call| matches!(call, EngineCall::StartDaemonTurn(_)))
        .count();
    assert_eq!(run_opens, 1, "only the replaced turn's run is attempted");
}

impl CodexServiceEvents for DriverExecutorEnds {
    fn process_exited(&self, _service: &Arc<CodexService>, _exit: Option<&ProcessExit>) {}

    fn recovered(&self, _service: &Arc<CodexService>, _cause: CodexServiceRecoveryCause) {}

    fn crash_loop(&self, _service: &Arc<CodexService>, _start_failure: Option<Arc<CodexError>>) {}

    fn start_failed(&self, _service: &Arc<CodexService>) {}

    fn rate_limits_observed(&self, _service: &Arc<CodexService>) {}

    fn planned_restart_requested(&self, _service: &Arc<CodexService>) {}

    fn restart_in_place_requested(&self, service: &Arc<CodexService>) {
        if let Some(events) = self.0.get() {
            events.restart_in_place_requested(service);
        }
    }

    fn retired(&self, _service: &Arc<CodexService>) {}
}

// One `method` frame of the compaction turn's compaction item, as Codex sends it.
fn compaction_item_frame(method: &str) -> Value {
    compaction_frame(
        method,
        json!({"item": {"type": "contextCompaction", "id": "compaction-1"}}),
    )
}

// One `method` frame of the compaction's turn on the session's conversation, carrying `members`.
fn compaction_frame(method: &str, mut members: Value) -> Value {
    members["threadId"] = json!(TEST_THREAD);
    members["turnId"] = json!(COMPACTION_TURN);
    json!({"jsonrpc": "2.0", "method": method, "params": members})
}
