//! Places held between an allowed Codex hook and the corresponding
//! helper start, failed call, or end of the calling turn.

use std::sync::Arc;

use serde_json::Value;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_provider::driver::ports::DriverPorts;
use sidekicks_provider::driver::run_control::{
    DaemonTurnBindingResolver, HelperOpening, NativeHelperStart,
};
use sidekicks_provider::port::agent_tree_lookup::AgentTreeLookup;
use sidekicks_std::port_registration::PortRegistration;

use super::{CodexHookRun, CodexRunRoutes, HookRegistration};
use crate::DESCRIPTOR;
use crate::hooks::pause::targets::{helper_target, target_name};
use crate::hooks::server::CodexHookInput;
use crate::service::supervisor::CodexService;
use crate::session::helper_roles::search::SearchCall;
use crate::transport::connection::read_codex_object;

pub(super) struct HelperPorts {
    admission: Arc<PortRegistration<Arc<dyn DaemonTurnBindingResolver>>>,
    tree: Arc<PortRegistration<Arc<dyn AgentTreeLookup>>>,
}

impl HelperPorts {
    pub(super) fn new(ports: &DriverPorts) -> Self {
        Self {
            admission: Arc::clone(&ports.daemon_turn_bindings),
            tree: Arc::clone(&ports.agent_tree_lookup),
        }
    }
}

pub(super) struct Opening {
    pub(super) session: SessionId,
    pub(super) run: RunId,
    thread: String,
    turn: String,
    call: String,
    recipient: Option<String>,
    place: Box<dyn HelperOpening>,
}

fn unavailable() -> String {
    "Couldn’t confirm which Sidekick would start.".to_owned()
}

impl CodexRunRoutes {
    /// Check only a call that passed the ordinary hook answers, including
    /// permission and pause. Recheck its exact caller after an awaited read.
    pub(crate) async fn reserve_helper(
        &self,
        service: &CodexService,
        input: &CodexHookInput,
        run: Option<CodexHookRun>,
    ) -> Result<(), String> {
        let Some(call) = SearchCall::read(input) else {
            return Ok(());
        };
        let Some(ports) = &self.helper_ports else {
            return Ok(());
        };
        let Some(gate) = ports
            .admission
            .port()
            .ok_or_else(unavailable)?
            .helper_admission()
        else {
            return Ok(());
        };
        let Some(CodexHookRun::Admitted(run)) = run else {
            return Ok(());
        };
        let session = input.owner.session_id;
        let recipient = match call {
            SearchCall::Spawn => None,
            SearchCall::Message => {
                let args = input
                    .tool_input
                    .as_deref()
                    .and_then(|raw| read_codex_object::<Value>(raw.get()))
                    .ok_or_else(unavailable)?;
                // The root and malformed calls do not launch a helper.
                let Some(target) = target_name(input, &args) else {
                    return Ok(());
                };
                let id = helper_target(
                    service,
                    ports.tree.port().map(Arc::as_ref),
                    input,
                    target.to_owned(),
                )
                .await
                .map_err(|_| unavailable())?;
                if id.is_some() && id == input.root_thread_id {
                    return Ok(());
                }
                id
            }
        };
        let turn = input.turn_id.as_deref().ok_or_else(unavailable)?;
        let call_id = input
            .tool_use_id
            .as_deref()
            .filter(|id| !id.is_empty())
            .ok_or_else(unavailable)?;
        let place = gate
            .reserve_helper(NativeHelperStart {
                session_id: session,
                parent: Some(run),
                call_id: call_id.to_owned(),
                exempt_from_parallel_limit: false,
                recipient: recipient.clone().map(|id| (DESCRIPTOR.provider_id(), id)),
            })
            .await
            .map_err(|refusal| refusal.message)?;
        let mut routes = self.lock();
        if !matches!(routes.hook_registration(session, &input.thread_id, Some(turn)), HookRegistration::Ready(current) if current.run_id == run)
        {
            return Err(unavailable());
        }
        if let Some(place) = place {
            routes.openings.push(Opening {
                session,
                run,
                thread: input.thread_id.clone(),
                turn: turn.to_owned(),
                call: call_id.to_owned(),
                recipient,
                place,
            });
        }
        Ok(())
    }

    /// An explicit message id wins. Some restored conversations instead
    /// report the recipient's new turn before the message item.
    pub(crate) fn take_helper_opening(
        &self,
        parent: RunId,
        call: Option<&str>,
        child: &str,
    ) -> Option<Box<dyn HelperOpening>> {
        let mut routes = self.lock();
        let index = routes.openings.iter().position(|entry| {
            entry.run == parent
                && call.map_or_else(
                    || entry.recipient.as_deref() == Some(child),
                    |id| entry.call == id,
                )
        })?;
        Some(routes.openings.swap_remove(index).place)
    }

    /// A failed tool never starts a helper.
    pub(crate) fn release_helper_call(&self, run: RunId, call: &str) {
        self.lock()
            .openings
            .retain(|entry| entry.run != run || entry.call != call);
    }

    /// An interrupted or refused call can be missing its completion.
    pub(crate) fn release_helper_turn(&self, session: SessionId, thread: &str, turn: &str) {
        self.lock().openings.retain(|entry| {
            entry.session != session || entry.thread != thread || entry.turn != turn
        });
    }
}
