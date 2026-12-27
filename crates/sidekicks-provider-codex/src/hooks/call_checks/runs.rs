//! The run a Codex hook call belongs to, read from the driver's own records, and the limit it
//! reached, read from the run engine. The emitting service already identified the session.

use std::sync::Arc;

use sidekicks_contracts::session::id::SessionId;
use sidekicks_provider::driver::run_control::HelperStopReason;
use sidekicks_provider::port::run_host::RunHost;
use sidekicks_std::port_registration::PortRegistration;

use crate::hooks::call_checks::{CodexCallRuns, CodexHookCallRun};
use crate::run::routes::CodexRunRoutes;

/// The runs the driver's hook calls belong to, and the token limit each reached, once the run
/// engine is registered.
pub(crate) struct CodexEngineCallRuns {
    /// Which run a helper's conversation and a lead's turn belong to.
    run_routes: Arc<CodexRunRoutes>,
    /// The run engine, which keeps each run's reached token limit until the run ends.
    engine: Arc<PortRegistration<Arc<dyn RunHost>>>,
}

impl CodexEngineCallRuns {
    /// The runs read from `run_routes`, their limits from `engine`.
    pub(crate) fn new(
        run_routes: Arc<CodexRunRoutes>,
        engine: Arc<PortRegistration<Arc<dyn RunHost>>>,
    ) -> Self {
        Self { run_routes, engine }
    }
}

impl CodexCallRuns for CodexEngineCallRuns {
    fn proxy(
        &self,
        session_id: SessionId,
        thread_id: &str,
    ) -> Option<Arc<crate::mcp::proxy::CodexProxy>> {
        self.run_routes.proxy(session_id, thread_id)
    }

    fn helper_search(
        &self,
        session: SessionId,
    ) -> Option<crate::session::helper_roles::search::SearchCheck> {
        self.run_routes.helper_search(session)
    }

    fn find_call_run(
        &self,
        session_id: SessionId,
        thread_id: &str,
        turn_id: &str,
    ) -> Option<CodexHookCallRun> {
        self.run_routes
            .hook_run(session_id, thread_id, Some(turn_id))
    }

    /// The reason to refuse further tools on this turn, once a limit takes effect.
    fn read_limit_refusal(&self, run: &CodexHookCallRun) -> Option<String> {
        let engine = self.engine.port()?;
        if engine.has_reached_token_limit(run.run_id) {
            return Some(HelperStopReason::TokenLimit.sentence());
        }
        engine
            .has_reached_turn_cap(run.run_id)
            .then(|| sidekicks_provider::port::run_host::TURN_CAP_REASON.to_owned())
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use sidekicks_contracts::run::id::RunId;
    use sidekicks_contracts::wire::id::mint_uuid_v7;
    use sidekicks_provider::driver::run_control::HelperStopReason;
    use sidekicks_provider::port::run_host::RunHost;
    use sidekicks_provider::port::run_host::test_host::RecordingRunEngine;
    use sidekicks_std::port_registration::PortRegistration;

    use super::CodexEngineCallRuns;
    use crate::hooks::call_checks::CodexCallRuns;
    use crate::run::routes::CodexRunBinding;
    use crate::session::test_fixture::{TEST_THREAD, TestCodexSession};

    // Killed by the engine's limit never read (the call at its limit passing), by every run read
    // at its limit (the one under it refused), and by a lead's turn never bound to its run.
    #[tokio::test]
    async fn a_lead_call_is_refused_once_the_engine_reads_its_run_at_the_token_limit() {
        let session = TestCodexSession::start().await;
        let at_limit = RunId::try_from(mint_uuid_v7()).expect("a minted UUID is a run id");
        let under_limit = RunId::try_from(mint_uuid_v7()).expect("a minted UUID is a run id");
        let run_routes = Arc::clone(&session.task.run_routes);
        let binding = CodexRunBinding {
            session_id: session.task.record.session_id,
            binding_id: session.record_binding().await,
            agent_id: session.task.record.lead_agent_id,
            step_bound: None,
        };
        for (turn, run) in [
            ("turn-at-limit", at_limit),
            ("turn-under-limit", under_limit),
        ] {
            run_routes.bind_run_delivery(run, binding.clone());
            run_routes.bind_turn(&session.task.record, turn, run);
        }
        let engine = Arc::new(RecordingRunEngine::default());
        engine.reach_token_limit(at_limit);
        let registration: Arc<PortRegistration<Arc<dyn RunHost>>> =
            Arc::new(PortRegistration::new("run engine"));
        let host: Arc<dyn RunHost> = engine;
        assert!(registration.register(host).is_ok());
        let runs = CodexEngineCallRuns::new(run_routes, registration);
        let refusal = |turn_id: &str| {
            let run = runs.find_call_run(session.task.record.session_id, TEST_THREAD, turn_id)?;
            runs.read_limit_refusal(&run)
        };

        assert_eq!(
            refusal("turn-at-limit"),
            Some(HelperStopReason::TokenLimit.sentence())
        );
        assert_eq!(refusal("turn-under-limit"), None);
    }
}
