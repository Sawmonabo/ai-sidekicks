//! The bindings and the admission of each turn the daemon starts on a test session.

use std::sync::{Arc, Mutex};

use futures::FutureExt as _;
use futures::future::BoxFuture;
use sidekicks_contracts::agent::definition::AgentId;
use sidekicks_contracts::provider::driver::capabilities::ExecutionPosture;
use sidekicks_contracts::provider::driver::runtime_binding::RuntimeBindingId;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_provider::driver::run_control::{
    DaemonTurnAdmission, DaemonTurnBinding, DaemonTurnBindingError, DaemonTurnBindingResolver,
    DaemonTurnProcess, HelperReservation, NativeHelperStart,
};
use sidekicks_provider::run::posture::{ExecutionPostureService, RunDelivery};
use sidekicks_provider::runtime_binding::test_store::test_provider_account_id;
use sidekicks_std::mutex_lock::lock;
use sidekicks_workspace::run_setup_gates::{RunSetupContext, RunSetupGate};

use super::test_record_posture;

/// Opens each turn the daemon starts on the binding the test names, for the session's lead, and
/// admits each on the account and at the posture a test session runs on.
pub(crate) struct TestDaemonTurnBindings {
    /// The session's lead.
    pub(crate) agent_id: AgentId,
    binding_id: Mutex<Option<RuntimeBindingId>>,
    authority: Arc<ExecutionPostureService>,
}

impl TestDaemonTurnBindings {
    /// Opens no turn until [`Self::open_on`] names a binding.
    pub(crate) fn new(agent_id: AgentId, authority: Arc<ExecutionPostureService>) -> Self {
        Self {
            agent_id,
            binding_id: Mutex::new(None),
            authority,
        }
    }

    /// Opens every later turn on `binding_id`.
    pub(crate) fn open_on(&self, binding_id: RuntimeBindingId) {
        *self.lock() = Some(binding_id);
    }

    /// Admit a test run on the same gate the session checks when it starts a turn.
    pub(crate) async fn admit(
        &self,
        session_id: SessionId,
        run_id: RunId,
        execution_posture: ExecutionPosture,
    ) {
        self.authority
            .assert_run_ready(&RunSetupContext {
                run_id,
                session_id,
                opening_words: None,
                workspace_id: None,
                parent_run: None,
                execution_posture,
            })
            .await
            .expect("the test run is admitted");
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Option<RuntimeBindingId>> {
        lock(&self.binding_id)
    }
}

impl DaemonTurnBindingResolver for TestDaemonTurnBindings {
    fn helper_admission(
        &self,
    ) -> Option<&dyn sidekicks_provider::driver::run_control::HelperAdmission> {
        None
    }

    fn reserve_approved_helper(
        &self,
        _start: NativeHelperStart,
    ) -> BoxFuture<'_, HelperReservation> {
        Box::pin(std::future::ready(Ok(None)))
    }

    fn open_daemon_turn_binding(
        &self,
        run_id: RunId,
        session_id: SessionId,
        _provider: ProviderId,
        _process: DaemonTurnProcess,
    ) -> BoxFuture<'_, Result<DaemonTurnBinding, DaemonTurnBindingError>> {
        let binding = self.lock().clone();
        async move {
            let binding_id =
                binding.ok_or(DaemonTurnBindingError::NoProviderSession { session_id })?;
            self.admit(session_id, run_id, test_record_posture()).await;
            Ok(DaemonTurnBinding {
                delivery: RunDelivery::new(Arc::clone(&self.authority)),
                binding_id,
                agent_id: self.agent_id,
                step_bound: None,
            })
        }
        .boxed()
    }

    fn admit_daemon_turn(
        &self,
        _session_id: SessionId,
        _provider: ProviderId,
    ) -> BoxFuture<'_, Result<DaemonTurnAdmission, DaemonTurnBindingError>> {
        async {
            Ok(DaemonTurnAdmission {
                admitted_provider_account_id: test_provider_account_id(),
                execution_posture: test_record_posture(),
            })
        }
        .boxed()
    }
}
