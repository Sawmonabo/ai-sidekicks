//! A live session's level and mode moves Codex refuses, its switch of its tool servers, a settle
//! as the session opens and while it comes back, with the resume its service's return owes it, its
//! service's restart after the executor's end, and the helper move Codex has no form of, through
//! the driver.

use std::sync::{Arc, OnceLock};

use sidekicks_contracts::run::control::ProcessExit;

use super::super::service_events::CodexDriverServiceEvents;
use super::LiveCodexSession;
use crate::driver::codex::service::supervisor::CodexService;
use crate::driver::codex::service::supervisor::events::{
    CodexServiceEvents, CodexServiceRecoveryCause,
};
use crate::driver::codex::service::supervisor::start::compose_exec_relay;
use crate::driver::codex::service::supervisor::test_service::start_scripted_account_service_reporting_to;
use crate::driver::codex::session::errors::CodexError;
use crate::driver::contract::ProviderDriver as _;

// A service's events that reach the driver's only for an executor's end, once the driver is
// built on the service.
#[derive(Default)]
struct DriverExecutorEnds(OnceLock<CodexDriverServiceEvents>);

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
