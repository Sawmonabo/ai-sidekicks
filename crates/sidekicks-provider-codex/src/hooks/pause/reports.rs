//! The first held call reports the run paused. A callback taking words settles each queue item.

use std::sync::Arc;

use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::state::RunState;
use sidekicks_provider::driver::delivery_dispatch::{DeliveryOrigin, dispatch_delivery};
use sidekicks_provider::driver::native_helpers::HelperMessages;
use sidekicks_provider::driver::ports::{DriverPorts, MessageTakenListener};
use sidekicks_provider::port::inbound_dispatch::InboundDispatch;
use sidekicks_provider::run::delivery::{DeliveryBinding, InboundDelivery};
use sidekicks_provider::run::state_entry::{RunStateEntry, RunStateReport};
use sidekicks_std::port_registration::PortRegistration;
use tokio_util::task::TaskTracker;

use super::{CodexHookPause, CodexPauseRunControl, CodexRunPauses};
use crate::DESCRIPTOR;
use crate::hooks::server::CodexHookEvent;
use crate::run::routes::CodexRunRoutes;

struct PauseReports {
    routes: Arc<CodexRunRoutes>,
    dispatch: Arc<PortRegistration<Arc<dyn InboundDispatch>>>,
    message_taken: Arc<PortRegistration<Arc<dyn MessageTakenListener>>>,
    tasks: TaskTracker,
}

impl CodexRunPauses {
    /// Holds tied to the session routes, reporting each stop and each delivery on the helper's run.
    pub(crate) fn for_runs(
        ports: &DriverPorts,
        routes: &Arc<CodexRunRoutes>,
        tasks: &TaskTracker,
    ) -> Self {
        Self::new(
            Arc::new(PauseReports {
                routes: Arc::clone(routes),
                dispatch: Arc::clone(&ports.inbound_dispatch),
                message_taken: Arc::clone(&ports.message_taken),
                tasks: tasks.clone(),
            }),
            Arc::clone(&ports.agent_tree_lookup),
            Arc::clone(&routes.helper_holds),
        )
    }
}

impl CodexPauseRunControl for PauseReports {
    fn on_took_effect(&self, pause: &CodexHookPause) {
        let run_id = pause.run_id;
        let Some(route) = self.routes.helper_route(run_id) else {
            return;
        };
        let Some(dispatch) = self.dispatch.port().cloned() else {
            return;
        };
        self.tasks.spawn(async move {
            dispatch_delivery(
                &*dispatch,
                DeliveryOrigin {
                    provider: DESCRIPTOR.provider_id(),
                    provider_account_id: Some(route.provider_account_id),
                    raw_wire_type: Some(CodexHookEvent::PreToolUse.config_name()),
                },
                InboundDelivery::RunLifecycle {
                    binding: DeliveryBinding {
                        binding_id: route.binding_id,
                        operation: None,
                    },
                    change: RunStateReport {
                        expected_state: Some(RunState::Pausing),
                        ..RunStateReport::new(run_id, RunStateEntry::Paused)
                    },
                    turn_end: None,
                    is_daemon_interrupt_end: false,
                },
            )
            .await;
        });
    }

    fn on_messages_taken(&self, messages: &HelperMessages) {
        if let Some(listener) = self.message_taken.port() {
            messages.report_taken(&**listener);
        }
    }

    fn owns_run(&self, owner: &super::Conversation, run_id: RunId, turn: Option<&str>) -> bool {
        self.routes
            .hook_run(owner.0, &owner.1, turn)
            .is_some_and(|run| run.run_id == run_id)
    }
}
