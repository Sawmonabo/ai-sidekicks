//! A parked hook reports to the session task, in order with its other tools and turn end.

use std::sync::Arc;

use futures::future::BoxFuture;
use sidekicks_contracts::run::id::RunId;
use sidekicks_provider::driver::native_helpers::HelperMessages;
use sidekicks_provider::driver::ports::{DriverPorts, MessageTakenListener};
use sidekicks_std::port_registration::PortRegistration;

use super::{CodexPauseRunControl, CodexRunPauses, Conversation};
use crate::run::routes::CodexRunRoutes;
use crate::session::inbound::CodexSessionInbound;
use crate::session::lifecycle_call::CodexLifecycleCall;
use crate::session::slots::CodexSessionSlots;

struct PauseReports {
    routes: Arc<CodexRunRoutes>,
    slots: Arc<CodexSessionSlots>,
    message_taken: Arc<PortRegistration<Arc<dyn MessageTakenListener>>>,
}

impl CodexRunPauses {
    /// Holds tied to the session routes, reporting each stop and each delivery on the helper's run.
    pub(crate) fn for_runs(
        ports: &DriverPorts,
        routes: &Arc<CodexRunRoutes>,
        slots: &Arc<CodexSessionSlots>,
    ) -> Self {
        Self::new(
            Arc::new(PauseReports {
                routes: Arc::clone(routes),
                slots: Arc::clone(slots),
                message_taken: Arc::clone(&ports.message_taken),
            }),
            Arc::clone(&ports.agent_tree_lookup),
            Arc::clone(&routes.helper_holds),
        )
    }
}

impl CodexPauseRunControl for PauseReports {
    fn on_took_effect<'a>(
        &'a self,
        owner: &'a Conversation,
        turn_id: &'a str,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            // During adoption the hook route can become ready before the session queue does.
            let Ok((inbound, _hold)) = self.slots.require_live_settled(owner.0).await else {
                return;
            };
            let _closed = inbound
                .push(CodexSessionInbound::Lifecycle(
                    CodexLifecycleCall::HookHeld {
                        thread_id: owner.1.clone(),
                        turn_id: turn_id.to_owned(),
                    },
                ))
                .is_err();
        })
    }

    fn on_messages_taken(&self, messages: &HelperMessages) {
        if let Some(listener) = self.message_taken.port() {
            messages.report_taken(&**listener);
        }
    }

    fn owns_run(&self, owner: &Conversation, run_id: RunId, turn: Option<&str>) -> bool {
        self.routes
            .hook_run(owner.0, &owner.1, turn)
            .is_some_and(|run| run.run_id == run_id)
    }
}
