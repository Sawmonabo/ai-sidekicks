//! The run a Codex hook call belongs to, read from the driver's own records, and the limit it
//! reached, read from the run engine: a conversation's session from the service that holds it, a
//! helper's run by its own conversation, a lead's by the turn the call names.

use std::sync::Arc;

use sidekicks_contracts::session::id::SessionId;
use sidekicks_provider::driver::run_control::HelperStopReason;
use sidekicks_provider::port::run_host::RunHost;
use sidekicks_std::port_registration::PortRegistration;

use crate::hooks::call_checks::{CodexCallRuns, CodexHookCallRun};
use crate::run::routes::CodexRunRoutes;
use crate::service::registry::CodexServiceRegistry;

/// The runs the driver's hook calls belong to, and the token limit each reached, once the run
/// engine is registered.
pub(crate) struct CodexEngineCallRuns {
    /// Every service, whose table names the session holding a conversation.
    services: Arc<CodexServiceRegistry>,
    /// Which run a helper's conversation and a lead's turn belong to.
    run_routes: Arc<CodexRunRoutes>,
    /// The run engine, which keeps each run's reached token limit until the run ends.
    engine: Arc<PortRegistration<Arc<dyn RunHost>>>,
}

impl CodexEngineCallRuns {
    /// The runs read from `services` and `run_routes`, their limits from `engine`.
    pub(crate) fn new(
        services: Arc<CodexServiceRegistry>,
        run_routes: Arc<CodexRunRoutes>,
        engine: Arc<PortRegistration<Arc<dyn RunHost>>>,
    ) -> Self {
        Self {
            services,
            run_routes,
            engine,
        }
    }
}

impl CodexCallRuns for CodexEngineCallRuns {
    /// The session whose service holds the conversation, a side question's copy included.
    fn find_call_session(&self, thread_id: &str) -> Option<SessionId> {
        self.services
            .services()
            .iter()
            .find_map(|service| service.session_of_thread(thread_id))
    }

    /// A helper's call belongs to its child run, found by its own conversation; a lead's to the
    /// run its turn is routed to. `None` for a conversation no service holds, or a call naming no
    /// live turn of a run.
    fn find_call_run(&self, thread_id: &str, turn_id: Option<&str>) -> Option<CodexHookCallRun> {
        let session_id = self.find_call_session(thread_id)?;
        let run_id = self
            .run_routes
            .helper_run_on(session_id, thread_id)
            .or_else(|| {
                turn_id.and_then(|turn_id| self.run_routes.run_of_turn(session_id, turn_id))
            })?;
        Some(CodexHookCallRun { session_id, run_id })
    }

    /// The token limit's sentence once the engine reads `run` at its limit; `None` while the
    /// engine is not registered, which no run has reached a limit under.
    fn read_limit_refusal(&self, run: &CodexHookCallRun) -> Option<String> {
        self.engine
            .port()?
            .has_reached_token_limit(run.run_id)
            .then(|| HelperStopReason::TokenLimit.sentence())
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
    use crate::run::routes::CodexRunRoutes;
    use crate::service::registry::CodexServiceRegistry;
    use crate::session::test_fixture::{TEST_THREAD, TestCodexSession};

    // Killed by the engine's limit never read (the call at its limit passing), by every run read
    // at its limit (the one under it refused), and by a lead's turn never bound to its run.
    #[tokio::test]
    async fn a_lead_call_is_refused_once_the_engine_reads_its_run_at_the_token_limit() {
        let session = TestCodexSession::start().await;
        let session_id = session.task.record.session_id;
        let at_limit = RunId::try_from(mint_uuid_v7()).expect("a minted UUID is a run id");
        let under_limit = RunId::try_from(mint_uuid_v7()).expect("a minted UUID is a run id");
        let run_routes = Arc::new(CodexRunRoutes::default());
        run_routes.bind_turn(session_id, "turn-at-limit", at_limit);
        run_routes.bind_turn(session_id, "turn-under-limit", under_limit);
        let engine = Arc::new(RecordingRunEngine::default());
        engine.reach_token_limit(at_limit);
        let registration: Arc<PortRegistration<Arc<dyn RunHost>>> =
            Arc::new(PortRegistration::new("run engine"));
        let host: Arc<dyn RunHost> = engine;
        assert!(registration.register(host).is_ok());
        let runs = CodexEngineCallRuns::new(
            CodexServiceRegistry::holding(&session.scripted),
            run_routes,
            registration,
        );
        let refusal = |turn_id: &str| {
            let run = runs.find_call_run(TEST_THREAD, Some(turn_id))?;
            runs.read_limit_refusal(&run)
        };

        assert_eq!(
            refusal("turn-at-limit"),
            Some(HelperStopReason::TokenLimit.sentence())
        );
        assert_eq!(refusal("turn-under-limit"), None);
    }
}
