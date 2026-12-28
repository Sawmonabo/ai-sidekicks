//! Admission against the session's live tree. Native helpers share their
//! caller's provider. A bridge child adds a provider and keeps its ancestors.

use std::collections::{HashMap, HashSet};
use std::hash::BuildHasher;

use rusqlite::Connection;
use sidekicks_contracts::agent::definition::AgentId;
use sidekicks_contracts::agent::tree::AgentTreeMember;
use sidekicks_contracts::machine::settings::ProviderKnobValues;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::queued::ChildRunProvenance;
use sidekicks_contracts::run::state::RunState;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_provider::driver::run_control::NativeHelperStart;

use super::{AgentTreeReadError, AncestryWalk, SessionTree};
use crate::agents::projection::read_agent_row;
use crate::run::agent::{RunAgentReader, read_session_lead};

/// A start under the queue's session hold. A new direct run is queued before release.
pub enum ChildStart {
    /// A new conversation or another turn of an existing one.
    Direct {
        /// The caller's own run, including a native helper's run.
        parent: RunId,
        /// The existing conversation, if any.
        target: Option<AgentId>,
    },
    /// Another opening after a child released its place. Keep the original parent.
    Restart(RunId),
    /// A provider tool call about to be allowed.
    Native(NativeHelperStart),
}

/// Whether this start needs a reservation, or why it cannot start.
pub enum Capacity {
    /// A running recipient or a start without a cap needs no reservation.
    Unmetered,
    /// A new helper may start.
    Available,
    /// An applicable limit was reached.
    Full(&'static str),
}

/// Check the caller and each ancestor against the same snapshot as the
/// currently running children. Fails if a required relationship cannot be read.
pub fn child_capacity<Hasher: BuildHasher>(
    reader: &Connection,
    session_id: SessionId,
    read_bound: i64,
    limits: &ProviderKnobValues,
    pending: &[NativeHelperStart],
    starting: &HashSet<RunId, Hasher>,
    start: ChildStart,
) -> Result<Capacity, AgentTreeReadError> {
    let tree = SessionTree::read(reader, &session_id, read_bound)?;
    let (parent, target) = match &start {
        ChildStart::Direct { parent, target } => (Some(*parent), *target),
        ChildStart::Restart(run_id) => {
            let run = tree.run(*run_id)?;
            // A held native callback continues in its existing provider process.
            if run.reached_by == Some(ChildRunProvenance::ProviderSubagent) {
                return Ok(Capacity::Unmetered);
            }
            let agent = RunAgentReader::new(reader).read_agent(&session_id, run_id)?;
            (Some(super::own_run_parent(run.parent_run_id)?), Some(agent))
        }
        ChildStart::Native(call) => (call.parent, None),
    };
    let mut ancestry = AncestryWalk {
        tree: &tree,
        agents: RunAgentReader::new(reader),
        session_id: &session_id,
        agent_of_run: HashMap::new(),
    };
    let mut path = |parent| -> Result<_, AgentTreeReadError> {
        if let Some(run_id) = parent {
            return ancestry.run_ancestry(run_id);
        }
        let lead = read_session_lead(reader, &session_id, read_bound)?
            .ok_or(rusqlite::Error::QueryReturnedNoRows)?;
        Ok(vec![AgentTreeMember::Agent {
            agent_id: lead.agent_id,
        }])
    };
    let caller = path(parent)?;
    let mut applying_exception =
        matches!(&start, ChildStart::Native(call) if call.exempt_from_parallel_limit);
    let mut remaining = HashMap::new();
    let mut depth_exceeded = false;
    for (index, member) in caller.iter().enumerate().rev() {
        if let AgentTreeMember::Agent { agent_id } = member {
            let agent = read_agent_row(reader, agent_id)?
                .filter(|agent| agent.session_id == session_id)
                .ok_or(rusqlite::Error::QueryReturnedNoRows)?;
            let knobs = limits.knobs_of(&agent.binding.provider_name);
            if let Some(limit) = knobs.helpers_at_once_limit() {
                if limit.get() == 0 && !matches!(&start, ChildStart::Native(_)) {
                    return Ok(Capacity::Full(
                        "Sidekick delegation is turned off for this provider.",
                    ));
                }
                if !applying_exception || limit.get() == 0 {
                    remaining.insert(*agent_id, (limit.get(), HashSet::new()));
                }
            }
            // A native exception never lifts a different conversation's cap.
            applying_exception = false;
            if let Some(depth) = knobs.helper_depth() {
                depth_exceeded |= (caller.len() - index) as u64 > depth.get();
            }
        }
    }
    if remaining.is_empty() && !depth_exceeded {
        return Ok(Capacity::Unmetered);
    }

    // A conversation can have queued turns under different parents. Charge it once to
    // each ancestor on any of those routes, regardless of which turn we read first.
    let mut count = |parents: Vec<AgentTreeMember>, bridge: Option<AgentId>| {
        for (&agent_id, (places, active)) in &mut remaining {
            if parents.contains(&AgentTreeMember::Agent { agent_id })
                && bridge.is_none_or(|agent| active.insert(agent))
            {
                *places = places.saturating_sub(1);
            }
        }
    };
    // Snapshot pending calls before reading the tree. A start recorded in
    // between belongs to the tree alone, even if its run has already ended.
    for call in pending {
        if let Some(run_id) = call.parent
            && tree.nodes.iter().enumerate().any(|(place, node)| {
                node.start_call_id
                    .as_ref()
                    .is_some_and(|id| id.as_str() == call.call_id)
                    && tree.carrying_run(place).ok() == Some(run_id)
            })
        {
            continue;
        }
        count(path(call.parent)?, None);
    }

    // Workflow steps have their own trees and do not consume a helper place.
    for (&run_id, run) in &tree.runs {
        // Settlement rechecks the opening before granting it a place. Its own waiting
        // message cannot grant that place, but an already admitted start holds one.
        let restarting = run.state == RunState::Interrupted
            && (starting.contains(&run_id)
                || (run.pending_bridge_opening
                    && !matches!(&start, ChildStart::Restart(id) if *id == run_id)));
        if run.reached_by != Some(ChildRunProvenance::BridgeRun)
            || (run.state.is_terminal() && !restarting)
        {
            continue;
        }
        let agent = ancestry.agents.read_agent(&session_id, &run_id)?;
        count(
            ancestry.run_ancestry(super::own_run_parent(run.parent_run_id)?)?,
            Some(agent),
        );
    }
    let recipient = if let ChildStart::Native(call) = start {
        call.recipient
    } else {
        None
    };
    for (place, node) in tree.nodes.iter().enumerate() {
        if tree.run(node.own_run_id)?.state.is_terminal() {
            continue;
        }
        if let Some((provider, id)) = &recipient
            && *provider == node.provider_name
            && id == node.subagent_id.as_str()
        {
            return Ok(Capacity::Unmetered);
        }
        count(ancestry.node_ancestry(place)?, None);
    }
    Ok(if depth_exceeded {
        Capacity::Full("This Sidekick has reached the maximum Sidekick depth.")
    } else if remaining
        .values()
        .any(|(slots, active)| *slots == 0 && target.is_none_or(|agent| !active.contains(&agent)))
    {
        Capacity::Full("This session has reached its limit on parallel Sidekicks.")
    } else {
        Capacity::Available
    })
}
