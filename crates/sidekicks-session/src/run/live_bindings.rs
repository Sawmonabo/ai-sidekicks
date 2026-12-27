//! An agent's live bindings, one per binding its live runs run under, which name the driver an
//! agent-addressed handler acts through and the binding each driver call names.

use rusqlite::Connection;
use sidekicks_contracts::agent::definition::AgentId;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::provider::driver::runtime_binding::RuntimeBindingId;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_provider::runtime_binding::store::read_binding;

use crate::run::agent::is_agent_named;
use crate::run::read::{read_run_provider, read_session_live_runs};

/// The statements live-binding reads prepare on a read connection: the session's live runs, each
/// run's provider, a binding and whether the log names the agent.
pub const LIVE_RUN_BINDINGS_STATEMENT_CAPACITY: usize = 4;

/// One binding an agent's live runs run under: the provider and account it runs on, and its one
/// live run of the agent, `None` when several are.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgentBinding {
    /// The separate conversation owning this binding, including for its native helpers.
    pub independent_agent: Option<AgentId>,
    /// The binding.
    pub binding_id: RuntimeBindingId,
    /// The provider it runs on.
    pub provider_name: ProviderId,
    /// The account its run was admitted against.
    pub provider_account_id: ProviderAccountId,
    /// The one live run of the agent on the binding; `None` when several are live.
    pub run_id: Option<RunId>,
}

/// An agent's live bindings as the addressed session sees them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AgentBindingResolution {
    /// The session's log names no such agent.
    UnknownAgent {},
    /// The agent has no live run on a binding.
    NoLiveBinding {},
    /// Each binding its live runs run under, in the order its runs were written.
    Bound(Vec<AgentBinding>),
}

/// `agent_id`'s live bindings in `session_id`, read on `reader` with the log read before
/// `read_bound`: each live run of the agent under its own binding, or a provider subagent's under
/// its parent's, grouped by binding. Fails as the reads do.
pub fn resolve_agent_bindings(
    reader: &Connection,
    session_id: &SessionId,
    agent_id: &AgentId,
    read_bound: i64,
) -> rusqlite::Result<AgentBindingResolution> {
    let mut bindings: Vec<AgentBinding> = Vec::new();
    let mut has_live_run = false;
    for live_run in read_session_live_runs(reader, session_id, read_bound)? {
        if live_run.agent_id.as_ref() != Some(agent_id) {
            continue;
        }
        has_live_run = true;
        let Some(bound) = read_run_provider(reader, &live_run.run_id)? else {
            continue;
        };
        if let Some(shared) = bindings
            .iter_mut()
            .find(|binding| binding.binding_id == bound.binding_id)
        {
            shared.run_id = None;
            continue;
        }
        let Some(binding) = read_binding(reader, &bound.binding_id)? else {
            continue;
        };
        bindings.push(AgentBinding {
            // A native helper is queued on its parent's agent, including below another helper.
            independent_agent: bound.independent_owner.map(|_| *agent_id),
            binding_id: bound.binding_id,
            provider_name: bound.provider,
            provider_account_id: binding.spawn_config.provider_account_id,
            run_id: Some(live_run.run_id),
        });
    }
    if !bindings.is_empty() {
        return Ok(AgentBindingResolution::Bound(bindings));
    }
    if has_live_run || is_agent_named(reader, session_id, agent_id, read_bound)? {
        Ok(AgentBindingResolution::NoLiveBinding {})
    } else {
        Ok(AgentBindingResolution::UnknownAgent {})
    }
}
