//! Resolve a message against the same conversations used by the run queue.
//! A helper has its own address but shares its parent's native messaging domain.

use std::collections::HashSet;

use rusqlite::Connection;
use sidekicks_contracts::agent::definition::AgentId;
use sidekicks_contracts::agent::tree::ChildHandle;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::queued::ChildRunProvenance;
use sidekicks_contracts::run::state::RunState;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_provider::driver::native_helpers::IdleHelperTarget;

use super::read::{AgentTreeReadError, resolve_child};
use super::{agent_queue_handle, child_queue_agent, latest_child_run};
use crate::agents::projection::AgentRow;
use crate::queue_store::{AgentMessageRoute, QueueItemReader, bridge};
use crate::run::agent::{RunAgentReader, read_session_lead};
use crate::run::read::{RunStateReader, read_run_provider};

/// Where a message can enter this conversation. A native helper stays
/// on its original parent's provider and follows that process's payer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Participant {
    /// The session's original lead.
    Lead,
    /// A conversation started by a delegation.
    Direct,
    /// A provider-owned helper, including the last run its parent carried.
    Native(IdleHelperTarget),
}

/// One authorized tree relationship. Tool authority and provider availability
/// must still hold when the queue accepts the message.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Discussion {
    /// The authenticated caller and addressed conversation.
    pub route: AgentMessageRoute,
    /// The destination's independent agent, also the binding owner for a native helper.
    pub agent: AgentRow,
    /// The latest run in the addressed conversation.
    pub run_id: RunId,
    /// Whether the message can steer or needs a new turn.
    pub state: RunState,
    /// Which queue owns the input.
    pub participant: Participant,
    /// A helper's own name or role where the provider supplies one.
    pub helper_name: Option<String>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Root {
    Lead(AgentId),
    Workflow(RunId),
}

// A workflow step starts its own delegation tree. Keep the same root across
// ordinary lead turns, even when an earlier child is still working.
fn root(
    reader: &Connection,
    session: SessionId,
    mut run_id: RunId,
) -> Result<Option<Root>, AgentTreeReadError> {
    let runs = RunStateReader::new(reader);
    let mut seen = HashSet::new();
    while seen.insert(run_id) {
        let Some(run) = runs
            .read_run_parentage(&run_id)?
            .filter(|run| run.session_id == session)
        else {
            return Ok(None);
        };
        match (run.parent_run_id, run.reached_by) {
            (Some(_), Some(ChildRunProvenance::WorkflowStep)) => {
                return Ok(Some(Root::Workflow(run_id)));
            }
            (
                Some(parent),
                Some(ChildRunProvenance::BridgeRun | ChildRunProvenance::ProviderSubagent),
            ) => run_id = parent,
            (None, None) => {
                return Ok(Some(Root::Lead(
                    RunAgentReader::new(reader).read_agent(&session, &run_id)?,
                )));
            }
            _ => break,
        }
    }
    Ok(None)
}

/// Resolve an exact address with no name lookup. A closed conversation, a
/// different tree or a native sibling is outside this route.
pub fn resolve_discussion(
    reader: &Connection,
    session: SessionId,
    bound: i64,
    caller: RunId,
    recipient: &ChildHandle,
) -> Result<Option<Discussion>, AgentTreeReadError> {
    let agents = RunAgentReader::new(reader);
    let Some(lead) = read_session_lead(reader, &session, bound)? else {
        return Ok(None);
    };
    let (run_id, state, mut participant, helper_name) = match child_queue_agent(recipient) {
        Some(id) if lead.agent_id == id => {
            let Some(run) = QueueItemReader::new(reader).read_current_lead_run(&session)? else {
                return Ok(None);
            };
            (run.run_id, run.state, Participant::Lead, None)
        }
        Some(id) => {
            let Some(run) = latest_child_run(reader, session, id, bound)? else {
                return Ok(None);
            };
            if !run.can_steer
                || run.provenance != ChildRunProvenance::BridgeRun
                || !bridge::is_open(reader, session, id)?
            {
                return Ok(None);
            }
            (run.run_id, run.state, Participant::Direct, None)
        }
        None => {
            let Some(child) = resolve_child(reader, &session, recipient)? else {
                return Ok(None);
            };
            (
                child.node.own_run_id,
                child.state,
                Participant::Native(IdleHelperTarget {
                    session_id: session,
                    subagent_id: child.node.subagent_id,
                    parent: child.parent_run_id,
                    previous: child.node.own_run_id,
                    account_pin: None,
                }),
                child.node.name.or(child.node.role),
            )
        }
    };
    let (agent, helper) = agents.read_conversation_binding(&session, &run_id)?;
    if let Participant::Native(target) = &mut participant {
        let Some(carrier) = read_run_provider(reader, &run_id)? else {
            return Ok(None);
        };
        target
            .account_pin
            .clone_from(&agent.binding.provider_account_id);
        if carrier.provider != agent.binding.provider_name
            || target
                .account_pin
                .as_ref()
                .is_some_and(|pin| *pin != carrier.account)
        {
            return Ok(None);
        }
    }
    let (sender, native) = agents.read_conversation_binding(&session, &caller)?;
    if agent.agent_id == sender.agent_id
        || helper.unwrap_or_else(|| agent_queue_handle(agent.agent_id)) != *recipient
    {
        return Ok(None);
    }
    let Some(origin) = root(reader, session, caller)? else {
        return Ok(None);
    };
    let owner = match origin {
        Root::Lead(id) if id == lead.agent_id => id,
        Root::Lead(_) => return Ok(None),
        Root::Workflow(step) => agents.read_agent(&session, &step)?,
    };
    // A native callback may outlive the independent conversation that
    // admitted it. Require open membership at both ends of the exchange.
    if root(reader, session, run_id)? != Some(origin)
        || (sender.agent_id != owner && !bridge::is_open(reader, session, sender.agent_id)?)
        || (matches!(participant, Participant::Native(_))
            && agent.agent_id != owner
            && !bridge::is_open(reader, session, agent.agent_id)?)
    {
        return Ok(None);
    }
    Ok(Some(Discussion {
        route: AgentMessageRoute {
            sender_run_id: caller,
            grant: None,
            sender: native.unwrap_or_else(|| agent_queue_handle(sender.agent_id)),
            recipient: recipient.clone(),
        },
        agent,
        run_id,
        state,
        participant,
        helper_name,
    }))
}
