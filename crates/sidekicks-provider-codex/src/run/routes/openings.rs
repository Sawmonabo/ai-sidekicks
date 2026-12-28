//! Places held between an allowed Codex hook and the corresponding
//! helper start, failed call, or end of the calling turn.

use std::sync::Arc;

use serde_json::Value;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_ipc::redaction::sanitize_failure_chain;
use sidekicks_provider::driver::mcp_server::status::FAILURE_TEXT_MAX_CODE_POINTS;
use sidekicks_provider::driver::ports::DriverPorts;
use sidekicks_provider::driver::prior_usage::read_prior_emitted;
use sidekicks_provider::driver::run_control::{
    DaemonTurnBindingResolver, HelperOpening, NativeHelperStart,
};
use sidekicks_provider::port::agent_tree_lookup::{
    AgentTreeLookup, HelperRecipient, RestingHelper,
};
use sidekicks_provider::port::usage_sink::UsageSink;
use sidekicks_provider::usage_delta_accountant::UsageAxisCounts;
use sidekicks_std::port_registration::PortRegistration;
use tokio_util::sync::CancellationToken;

use super::{CodexHookRun, CodexRunRoutes, HookRegistration};
use crate::DESCRIPTOR;
use crate::delivery::rows::CodexRowRun;
use crate::hooks::pause::targets::{helper_target, target_name};
use crate::hooks::server::CodexHookInput;
use crate::service::supervisor::CodexService;
use crate::session::helper_roles::search::SearchCall;
use crate::transport::connection::read_codex_object;

pub(super) struct HelperPorts {
    admission: Arc<PortRegistration<Arc<dyn DaemonTurnBindingResolver>>>,
    tree: Arc<PortRegistration<Arc<dyn AgentTreeLookup>>>,
    usage: Arc<PortRegistration<Arc<dyn UsageSink>>>,
}

impl HelperPorts {
    pub(super) fn new(ports: &DriverPorts) -> Self {
        Self {
            admission: Arc::clone(&ports.daemon_turn_bindings),
            tree: Arc::clone(&ports.agent_tree_lookup),
            usage: Arc::clone(&ports.usage),
        }
    }
}

/// Evidence and any reserved place held until this exact start settles.
pub(crate) struct Opening {
    pub(super) session: SessionId,
    pub(super) run: RunId,
    thread: String,
    turn: String,
    call: String,
    recipient: Option<String>,
    _place: Option<Box<dyn HelperOpening>>,
    /// The native arguments would apply the default if the completed item is V1.
    pub(crate) unnamed_nonfork: bool,
}

fn unavailable() -> String {
    "Couldn’t confirm which Sidekick would start.".to_owned()
}

impl CodexRunRoutes {
    /// A direct approval can arrive before its helper is in this driver's routes.
    pub(crate) fn helper_tree(&self) -> Option<&dyn AgentTreeLookup> {
        self.helper_ports.as_ref()?.tree.port().map(Arc::as_ref)
    }

    /// Look up a recipient missing from this actor's routes after restart. Only an
    /// eligible helper on the sender's branch needs its prior spend restored.
    pub(crate) async fn resting_helper(
        &self,
        sender: &CodexRowRun,
        thread: &str,
    ) -> Option<(RestingHelper, UsageAxisCounts)> {
        let ports = self.helper_ports.as_ref()?;
        let helper = ports
            .tree
            .port()?
            .resting_helper(HelperRecipient {
                session_id: sender.session_id,
                provider: DESCRIPTOR.provider_id(),
                sender: sender.run_id,
                binding: sender.binding_id.clone(),
                subagent_id: thread.to_owned(),
            })
            .await
            .inspect_err(|error| {
                tracing::warn!(%thread, %error, "could not read the Codex message recipient");
            })
            .ok()??;
        Some((helper, self.helper_usage(sender.session_id, thread).await?))
    }

    /// Restore the original thread's meter before replaying any held frames.
    pub(crate) async fn helper_usage(
        &self,
        session: SessionId,
        thread: &str,
    ) -> Option<UsageAxisCounts> {
        Some(
            read_prior_emitted(
                &self.helper_ports.as_ref()?.usage,
                DESCRIPTOR.provider_id(),
                session,
                thread,
            )
            .await,
        )
    }

    /// Check only a call that passed the ordinary hook answers, including
    /// permission and pause. Recheck its exact caller after an awaited read.
    pub(crate) async fn reserve_helper(
        &self,
        service: &CodexService,
        input: &CodexHookInput,
        run: Option<CodexHookRun>,
        copy: Option<&Arc<CancellationToken>>,
    ) -> Result<(), String> {
        let Some(call) = SearchCall::read(input) else {
            return Ok(());
        };
        let Some(ports) = &self.helper_ports else {
            return Ok(());
        };
        let gate = ports
            .admission
            .port()
            .ok_or_else(unavailable)?
            .helper_admission();
        // V1's completed item identifies the child but omits the spawn arguments.
        // Keep only this fact until that exact call completes, even without limits.
        let unnamed_nonfork = matches!(call, SearchCall::Spawn)
            && copy.is_none()
            && matches!(run, Some(CodexHookRun::Admitted(_)))
            && input.turn_id.is_some()
            && input.tool_use_id.is_some()
            && input
                .tool_input
                .as_deref()
                .and_then(|raw| read_codex_object::<Value>(raw.get()))
                .is_some_and(|args| {
                    crate::session::helper_roles::implicit_v1_default(input, &args)
                });
        if gate.is_none() && !unnamed_nonfork {
            return Ok(());
        }
        let parent = match (run, copy) {
            (Some(CodexHookRun::Admitted(run)), None) => Some(run),
            (None, Some(_)) if input.owner.is_side_question => None,
            _ => return Err(unavailable()),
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
                if let Some(owner) = copy
                    && service.copy_helper_active(&input.thread_id, owner, target)
                {
                    return Ok(());
                }
                let id = helper_target(
                    service,
                    ports.tree.port().map(Arc::as_ref),
                    input,
                    target.to_owned(),
                )
                .await
                .map_err(|error| {
                    let error =
                        sanitize_failure_chain(error.as_ref(), FAILURE_TEXT_MAX_CODE_POINTS);
                    tracing::warn!(%error, "could not resolve the Codex helper recipient");
                    unavailable()
                })?;
                if id.is_some() && id == input.root_thread_id {
                    return Ok(());
                }
                id
            }
        };
        let call_id = input
            .tool_use_id
            .as_deref()
            .filter(|id| !id.is_empty())
            .ok_or_else(unavailable)?;
        let place = if let Some(gate) = gate {
            gate.reserve_helper(NativeHelperStart {
                session_id: session,
                parent,
                call_id: call_id.to_owned(),
                exempt_from_parallel_limit: false,
                recipient: recipient.clone().map(|id| (DESCRIPTOR.provider_id(), id)),
            })
            .await
            .map_err(|refusal| refusal.message)?
        } else {
            None
        };
        if let Some(owner) = copy {
            return service
                .keep_copy_opening(&input.thread_id, owner, session, call_id, place)
                .then_some(())
                .ok_or_else(unavailable);
        }
        let run = parent.ok_or_else(unavailable)?;
        let turn = input.turn_id.as_deref().ok_or_else(unavailable)?;
        let mut routes = self.lock();
        if !matches!(routes.hook_registration(session, &input.thread_id, Some(turn)), HookRegistration::Ready(current) if current.run_id == run)
        {
            return Err(unavailable());
        }
        if place.is_some() || unnamed_nonfork {
            routes.openings.push(Opening {
                session,
                run,
                thread: input.thread_id.clone(),
                turn: turn.to_owned(),
                call: call_id.to_owned(),
                recipient,
                _place: place,
                unnamed_nonfork,
            });
        }
        Ok(())
    }

    /// An explicit message id wins. Some restored conversations instead
    /// report the recipient's new turn before the message item.
    pub(crate) fn take_helper_opening(
        &self,
        parent: RunId,
        thread: &str,
        call: Option<&str>,
        child: &str,
    ) -> Option<Opening> {
        let mut routes = self.lock();
        let index = routes.openings.iter().position(|entry| {
            entry.run == parent
                && entry.thread == thread
                && call.map_or_else(
                    || entry.recipient.as_deref() == Some(child),
                    |id| entry.call == id,
                )
        })?;
        Some(routes.openings.swap_remove(index))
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
