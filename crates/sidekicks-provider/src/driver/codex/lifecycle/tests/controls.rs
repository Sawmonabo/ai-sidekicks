//! A live session's service restarted after the executor's end, and a compaction the person
//! asked for settled on Codex's compaction item, through the driver.

use std::sync::{Arc, OnceLock};
use std::time::Duration;

use serde_json::{Value, json};
use sidekicks_contracts::provider::driver::compaction::AgentRunContextCompactResponse;
use sidekicks_contracts::run::control::ProcessExit;

use super::super::service_events::CodexDriverServiceEvents;
use super::LiveCodexSession;
use crate::driver::codex::service::supervisor::{
    CodexService,
    events::{CodexServiceEvents, CodexServiceRecoveryCause},
    start::compose_exec_relay,
    test_service::start_scripted_account_service_reporting_to,
};
use crate::driver::codex::session::errors::CodexError;
use crate::driver::codex::session::test_fixture::{TEST_THREAD, turn_completed, turn_started};
use crate::driver::contract::params_and_results::CompactContextParams;

/// The turn Codex runs a compaction in.
const COMPACTION_TURN: &str = "turn-compaction";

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

// A compaction ends applied, with no boundary position, once Codex completes its compaction item.
// The compaction's turn opens a run of its own, which takes the turn's end, so the turn's end
// settles nothing and only the item's completion ends the wait. Killed by waiting on any frame
// Codex does not send, which leaves the wait unsettled until the timeout fails it, or by answering
// a boundary position the item never states.
#[tokio::test]
async fn a_compaction_ends_applied_on_codexs_compaction_item() {
    let LiveCodexSession {
        driver,
        session_id,
        binding_id,
        mut scripted,
        daemon_turn_bindings,
        ..
    } = LiveCodexSession::idle().await;
    // The daemon gives a turn Codex starts on an idle session a run of its own, as it does the
    // compaction's turn.
    daemon_turn_bindings.open_on(binding_id.clone());
    let compacting = driver.compact_context(CompactContextParams {
        session_id,
        binding_id,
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
        AgentRunContextCompactResponse::Applied {
            boundary_position: None,
        }
    );
}

impl CodexServiceEvents for DriverExecutorEnds {
    fn process_exited(&self, _service: &Arc<CodexService>, _exit: Option<&ProcessExit>) {}

    fn recovered(&self, _service: &Arc<CodexService>, _cause: CodexServiceRecoveryCause) {}

    fn crash_loop(&self, _service: &Arc<CodexService>, _start_failure: Option<Arc<CodexError>>) {}

    fn start_failed(&self, _service: &Arc<CodexService>) {}

    fn rate_limits_observed(&self, _service: &Arc<CodexService>) {}

    fn planned_restart_requested(&self, _service: &Arc<CodexService>) {}

    fn executor_ended(&self, service: &Arc<CodexService>) {
        if let Some(events) = self.0.get() {
            events.executor_ended(service);
        }
    }
}

// One `method` frame of the compaction turn's compaction item, as Codex sends it.
fn compaction_item_frame(method: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "method": method,
        "params": {
            "threadId": TEST_THREAD,
            "turnId": COMPACTION_TURN,
            "item": { "type": "contextCompaction", "id": "compaction-1" },
        },
    })
}
