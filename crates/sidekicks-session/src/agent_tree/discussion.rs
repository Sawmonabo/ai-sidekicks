//! Resolve a message against the same conversations used by the run queue.
//! A helper has its own address but shares its parent's native messaging domain.

use std::collections::HashSet;

use rusqlite::Connection;
use sidekicks_contracts::agent::definition::AgentId;
use sidekicks_contracts::agent::tree::ChildHandle;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::queued::ChildRunProvenance;
use sidekicks_contracts::run::state::RunState;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_provider::driver::native_helpers::IdleHelperTarget;

use super::lookup::{HelperBindings, HelperCarrier, helper_owner};
use super::read::{AgentTreeReadError, ResolvedChild, resolve_child};
use super::store::{AgentTreeNode, read_node};
use super::{HelperConversation, agent_queue_handle, child_queue_agent, latest_child_run};
use crate::agents::projection::AgentRow;
use crate::queue_store::{AgentMessageRoute, QueueItemReader, bridge};
use crate::run::agent::{RunAgentReadError, RunAgentReader, read_session_lead};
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

fn native_target(
    reader: &Connection,
    child: &ResolvedChild,
    agent: &AgentRow,
    direct: Option<(AgentId, RunId)>,
) -> rusqlite::Result<Option<IdleHelperTarget>> {
    let run = child.node.own_run_id;
    let Some(carrier) = read_run_provider(reader, &run)? else {
        return Ok(None);
    };
    let pin = &agent.binding.provider_account_id;
    if carrier.provider != child.node.provider_name
        || carrier.provider != agent.binding.provider_name
        // A finished turn can predate a payer change. Check the current pin
        // against the new carrier before handing over the opening.
        || ((direct.is_none() || !child.state.is_terminal())
            && pin.as_ref().is_some_and(|pin| *pin != carrier.account))
    {
        return Ok(None);
    }
    Ok(Some(IdleHelperTarget {
        session_id: agent.session_id,
        direct_owner: direct.map(|(owner, _)| owner),
        subagent_id: child.node.subagent_id.clone(),
        parent: direct.map_or(child.parent_run_id, |(_, parent)| parent),
        previous: run,
        account_pin: pin.clone(),
    }))
}

/// A sibling may have messaged this helper and carried its most recent turn.
/// Device input belongs under the native parent's current run, even at rest.
pub(crate) fn direct_parent(
    reader: &Connection,
    node: &AgentTreeNode,
    owner: AgentId,
    bound: i64,
) -> Result<Option<RunId>, RunAgentReadError> {
    let session = node.session_id;
    let provider = &node.provider_name;
    let lead = read_session_lead(reader, &session, bound)?.map(|lead| lead.agent_id);
    let Some(conversation) = HelperConversation::resolve(owner, lead, |agent| {
        latest_child_run(reader, session, agent, bound)
    })?
    else {
        return Ok(None);
    };
    if let Some(handle) = &node.parent_child_handle {
        let Some(parent) = read_node(reader, handle)?.filter(|parent| {
            parent.session_id == session
                && parent.provider_name == *provider
                && parent.child_handle != node.child_handle
                && Some(&parent.subagent_id) == node.parent_subagent_id.as_ref()
        }) else {
            return Ok(None);
        };
        let run = parent.own_run_id;
        return Ok(
            (helper_owner(reader, session, run, provider, bound)? == Some(owner)).then_some(run),
        );
    }
    if node.parent_subagent_id.is_some() {
        return Ok(None);
    }
    let run = match conversation {
        HelperConversation::Agent { run, .. } => run.run_id,
        HelperConversation::Lead => {
            let Some(lead) = QueueItemReader::new(reader).read_current_lead_run(&session)? else {
                return Ok(None);
            };
            lead.run_id
        }
    };
    let Some(row) = RunStateReader::new(reader).read_run_parentage(&run)? else {
        return Ok(None);
    };
    let carrier = HelperCarrier::new(run, row.parent_run_id);
    Ok((row.session_id == session
        && RunAgentReader::new(reader).read_agent(&session, &run)? == owner
        && HelperBindings::new(reader, session, bound).carries(
            owner,
            Some(provider),
            provider,
            carrier,
        )?)
    .then_some(run))
}

/// Bind a device message to the specified turn, native address and original
/// agent. A switch to another carrier cannot redirect this input.
pub fn resolve_direct_helper(
    reader: &Connection,
    session: SessionId,
    bound: i64,
    recipient: &ChildHandle,
    run: RunId,
) -> Result<Option<(IdleHelperTarget, ProviderId)>, AgentTreeReadError> {
    let Some(child) =
        resolve_child(reader, &session, recipient)?.filter(|child| child.node.own_run_id == run)
    else {
        return Ok(None);
    };
    let provider = child.node.provider_name.clone();
    let Some(owner) = helper_owner(reader, session, run, &provider, bound)? else {
        return Ok(None);
    };
    let (agent, address) = RunAgentReader::new(reader).read_conversation_binding(&session, &run)?;
    if owner != agent.agent_id
        || address.as_ref() != Some(recipient)
        || agent.pending_switch.is_some()
    {
        return Ok(None);
    }
    let Some(parent) = direct_parent(reader, &child.node, owner, bound)? else {
        return Ok(None);
    };
    Ok(
        native_target(reader, &child, &agent, Some((owner, parent)))?
            .map(|target| (target, provider)),
    )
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
    let (run_id, state, native_child) = match child_queue_agent(recipient) {
        Some(id) if lead.agent_id == id => {
            let Some(run) = QueueItemReader::new(reader).read_current_lead_run(&session)? else {
                return Ok(None);
            };
            (run.run_id, run.state, None)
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
            (run.run_id, run.state, None)
        }
        None => {
            let Some(child) = resolve_child(reader, &session, recipient)? else {
                return Ok(None);
            };
            (child.node.own_run_id, child.state, Some(child))
        }
    };
    let (agent, helper) = agents.read_conversation_binding(&session, &run_id)?;
    let (participant, helper_name) = if let Some(child) = native_child {
        let Some(target) = native_target(reader, &child, &agent, None)? else {
            return Ok(None);
        };
        (
            Participant::Native(target),
            child.node.name.or(child.node.role),
        )
    } else if agent.agent_id == lead.agent_id {
        (Participant::Lead, None)
    } else {
        (Participant::Direct, None)
    };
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
