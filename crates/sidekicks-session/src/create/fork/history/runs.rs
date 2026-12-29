//! Rebuild only the tree and run transitions supported by the selected history.

use std::collections::{BTreeMap, HashMap, HashSet};

use sidekicks_contracts::agent::definition::AgentId;
use sidekicks_contracts::agent::methods::AgentSubscribeEntry;
use sidekicks_contracts::agent::tree::{AgentTreeMember, ChildHandle};
use sidekicks_contracts::event::registry::SessionEventType;
use sidekicks_contracts::event::session::SessionEvent;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::run::events::{
    AgentRunStoppedNewState, AgentRunStoppedPayload, AgentTurnInterruptedPayload, TurnEndOrigin,
};
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::queued::{
    AgentRunQueuedPayload, ChildRunProvenance, ProviderChildStart,
};
use sidekicks_contracts::run::state::RunState;
use sidekicks_contracts::run::subagent::SubagentId;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_store::events::session::appender::{SessionEventDraft, SessionEventLinkage};

use super::{ForkError, Prefix, refused};
use crate::agent_tree::child_queue_agent;
use crate::run::projection::{retry_advance_of, state_change_swap_of, swap_run_state_statement};

/// The run states that the copied events can reconstruct without the skipped rows of
/// a damaged log. Check each projection guard before installing a native conversation.
#[derive(Default)]
pub(in crate::create) struct CopiedRuns {
    entries: BTreeMap<RunId, CopiedRun>,
    // Agent ancestry is fixed at birth. A later run may target an existing
    // agent from another branch without changing that ancestry.
    agent_parents: HashMap<AgentId, AgentParent>,
    // Workflow ids share the parent column with runs but never name an agent run.
    workflow_roots: HashSet<RunId>,
    children: HashMap<ChildHandle, (ProviderId, SubagentId)>,
    identities: HashSet<(ProviderId, SubagentId)>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum AgentParent {
    Lead,
    Workflow(RunId),
    Agent(AgentId),
}

struct CopiedRun {
    agent: AgentId,
    parent: Option<RunId>,
    // Includes a step called through the bridge and the helpers it started.
    workflow: bool,
    previous_parent: Option<RunId>,
    child: Option<ChildHandle>,
    version: SafeInt<0>,
    state: RunState,
    turn: Option<SafeInt<1>>,
}

pub(super) fn invalid_tree() -> ForkError {
    refused("The session’s Sidekick history is incomplete or inconsistent")
}

// Every helper reference must keep the same carrier, own run and provider identity.
fn helper_reference(event: &SessionEvent) -> Option<(RunId, RunId, &ProviderId, &SubagentId)> {
    if let SessionEvent::AgentSubagentStarted(helper)
    | SessionEvent::AgentSubagentCompleted(helper)
    | SessionEvent::AgentSubagentStopped(helper)
    | SessionEvent::AgentSubagentBackgrounded(helper)
    | SessionEvent::AgentSubagentForegrounded(helper) = event
    {
        Some((
            helper.run_id,
            helper.child_run_id?,
            &helper.provider,
            &helper.subagent_id,
        ))
    } else if let SessionEvent::AgentSubagentProgress(helper) = event {
        Some((
            helper.run_id,
            helper.child_run_id,
            &helper.provider,
            &helper.subagent_id,
        ))
    } else {
        None
    }
}

impl CopiedRuns {
    pub(in crate::create) fn record_lead(
        &mut self,
        agent: &AgentSubscribeEntry,
    ) -> Result<(), ForkError> {
        if !agent.ancestry.is_empty() || !self.agent_parents.is_empty() {
            return Err(invalid_tree());
        }
        self.agent_parents.insert(agent.agent_id, AgentParent::Lead);
        Ok(())
    }

    pub(in crate::create) fn has_agent(&self, agent: AgentId) -> bool {
        self.agent_parents.contains_key(&agent)
    }

    pub(in crate::create) fn has_child(&self, handle: &ChildHandle) -> bool {
        self.children.contains_key(handle)
    }

    // A newly resolved bridge agent inherits its parent's full agent chain. Walk it
    // backwards to check the supplied ancestry without keeping a copy per agent.
    fn record_bridge(
        &mut self,
        agent: &AgentSubscribeEntry,
        parent: AgentId,
    ) -> Result<(), ForkError> {
        let mut expected = Some(parent);
        for member in agent.ancestry.iter().rev() {
            let AgentTreeMember::Agent { agent_id } = member else {
                return Err(invalid_tree());
            };
            if expected != Some(*agent_id) {
                return Err(invalid_tree());
            }
            expected = match self.agent_parents.get(agent_id).ok_or_else(invalid_tree)? {
                AgentParent::Lead | AgentParent::Workflow(_) => None,
                AgentParent::Agent(id) => Some(*id),
            };
        }
        if expected.is_some() {
            return Err(invalid_tree());
        }
        let original = self
            .agent_parents
            .entry(agent.agent_id)
            .or_insert(AgentParent::Agent(parent));
        if *original != AgentParent::Agent(parent) {
            return Err(invalid_tree());
        }
        Ok(())
    }

    fn record_child(&mut self, child: &ProviderChildStart) -> Result<(), ForkError> {
        if child_queue_agent(&child.child_handle).is_some() {
            return Err(invalid_tree());
        }
        let identity = (child.provider.clone(), child.subagent_id.clone());
        if let Some(handle) = &child.parent_child_handle {
            let (provider, id) = self.children.get(handle).ok_or_else(invalid_tree)?;
            if provider != &child.provider || child.parent_subagent_id.as_ref() != Some(id) {
                return Err(invalid_tree());
            }
        }
        if let Some(prior) = self.children.get(&child.child_handle) {
            if prior != &identity {
                return Err(invalid_tree());
            }
        } else {
            if !self.identities.insert(identity.clone()) {
                return Err(invalid_tree());
            }
            self.children.insert(child.child_handle.clone(), identity);
        }
        Ok(())
    }

    fn queue(&mut self, queued: &AgentRunQueuedPayload) -> Result<(), ForkError> {
        let parent = queued.parent_run_id();
        if self.contains(queued.run_id()) || self.workflow_roots.contains(&queued.run_id()) {
            return Err(invalid_tree());
        }
        let parent_run = parent.and_then(|id| self.entries.get(&id));
        let parent_agent = parent_run.map(|run| run.agent);
        let mut workflow = parent_run.is_some_and(|run| run.workflow);
        let (agent, child) = match queued {
            AgentRunQueuedPayload::SessionAgent(start) => {
                let owner = *self
                    .agent_parents
                    .get(&start.agent_id)
                    .ok_or_else(invalid_tree)?;
                let child = match (
                    parent_agent,
                    start.reached_by,
                    start.provider_child.as_deref(),
                ) {
                    (None, None, None) if parent.is_none() && owner == AgentParent::Lead => None,
                    // A message to the step's agent retains its workflow parent.
                    (None, Some(ChildRunProvenance::BridgeRun), None)
                        if parent.map(AgentParent::Workflow) == Some(owner) =>
                    {
                        workflow = true;
                        None
                    }
                    (Some(_), Some(ChildRunProvenance::BridgeRun), None) => None,
                    (Some(agent), Some(ChildRunProvenance::ProviderSubagent), Some(child))
                        if agent == start.agent_id =>
                    {
                        self.record_child(child)?;
                        Some(child.child_handle.clone())
                    }
                    _ => return Err(invalid_tree()),
                };
                (start.agent_id, child)
            }
            AgentRunQueuedPayload::ResolvedAgent(start) => {
                let agent = &start.resolved_agent;
                match start.reached_by {
                    Some(ChildRunProvenance::WorkflowStep) => {
                        workflow = true;
                        let root = parent.ok_or_else(invalid_tree)?;
                        if parent_agent.is_some()
                            || root == start.run_id
                            || !agent.ancestry.is_empty()
                            || self.has_agent(agent.agent_id)
                        {
                            return Err(invalid_tree());
                        }
                        self.workflow_roots.insert(root);
                        self.agent_parents
                            .insert(agent.agent_id, AgentParent::Workflow(root));
                    }
                    Some(ChildRunProvenance::BridgeRun) => {
                        workflow |= start.workflow.is_some();
                        self.record_bridge(agent, parent_agent.ok_or_else(invalid_tree)?)?;
                    }
                    _ => return Err(invalid_tree()),
                }
                (agent.agent_id, None)
            }
        };
        self.entries.insert(
            queued.run_id(),
            CopiedRun {
                agent,
                parent,
                workflow,
                previous_parent: None,
                child,
                version: queued.run_version(),
                state: RunState::Queued,
                turn: None,
            },
        );
        Ok(())
    }

    // A late parent can be newer than its child. Follow the already checked chain,
    // just as the live correction does, before admitting the new edge.
    fn correct_parent(&mut self, child: RunId, parent: RunId) -> Result<(), ForkError> {
        let mut next = Some(parent);
        while let Some(id) = next {
            if id == child {
                return Err(invalid_tree());
            }
            next = self
                .entries
                .get(&id)
                .ok_or_else(invalid_tree)?
                .parent
                .filter(|id| !self.workflow_roots.contains(id));
        }
        let run = self.entries.get_mut(&child).ok_or_else(invalid_tree)?;
        if run
            .parent
            .is_none_or(|id| self.workflow_roots.contains(&id))
            || run.previous_parent.is_some()
        {
            return Err(invalid_tree());
        }
        run.previous_parent = run.parent.replace(parent);
        Ok(())
    }

    pub(in crate::create) fn contains(&self, run: RunId) -> bool {
        self.entries.contains_key(&run)
    }

    pub(super) fn in_workflow(&self, run: RunId) -> bool {
        self.entries.get(&run).is_some_and(|row| row.workflow)
    }

    pub(in crate::create) fn has_live(&self) -> bool {
        self.entries.values().any(|run| !run.state.is_terminal())
    }

    pub(in crate::create) fn observe(&mut self, event: &SessionEvent) -> Result<(), ForkError> {
        let gap = || refused("The session has a gap in its run history");
        if let SessionEvent::AgentRunQueued(queued) = event {
            self.queue(queued)?;
        } else if let Some((carrier, child, provider, id)) = helper_reference(event) {
            // A late event such as a stop can still name the parent that carried
            // this child before a correction. Neither run needs to be live.
            let (expected_provider, expected_id) = self
                .entries
                .get(&child)
                .filter(|run| run.parent == Some(carrier) || run.previous_parent == Some(carrier))
                .and_then(|run| run.child.as_ref())
                .and_then(|handle| self.children.get(handle))
                .ok_or_else(invalid_tree)?;
            if provider != expected_provider || id != expected_id {
                return Err(invalid_tree());
            }
        } else if let SessionEvent::AgentRunParentCorrected(change) = event {
            self.correct_parent(change.run_id, change.parent_run_id)?;
        } else if let Some((_, id)) = retry_advance_of(event) {
            let run = self.entries.get_mut(id).ok_or_else(gap)?;
            if !run.state.is_terminal() {
                run.version = SafeInt::new(run.version.get() + 1).ok_or_else(gap)?;
            }
        } else if let SessionEvent::AgentRunRolledBack(rollback) = event {
            let run = self.entries.get_mut(&rollback.run_id).ok_or_else(gap)?;
            if run.version.get() + 1 != rollback.run_version.get() {
                return Err(gap());
            }
            run.version = rollback.run_version;
        } else if let Some(swap) = state_change_swap_of(event) {
            let run = self.entries.get_mut(&swap.run_id).ok_or_else(gap)?;
            if run.state != swap.previous_state || i64::from(run.version) + 1 != swap.run_version {
                return Err(gap());
            }
            run.version = SafeInt::new(run.version.get() + 1).ok_or_else(gap)?;
            run.state = swap.new_state.into();
        }
        let Some(stamp) = event.run() else {
            return Ok(());
        };
        let Some(run) = self.entries.get_mut(&stamp.run_id) else {
            return Ok(());
        };
        if let SessionEvent::AgentTurnStarted(start) = event {
            run.turn = Some(start.turn_number);
        } else if matches!(
            event.event_type(),
            SessionEventType::AgentTurnCompleted
                | SessionEventType::AgentTurnFailed
                | SessionEventType::AgentTurnInterrupted
        ) {
            run.turn = None;
        }
        Ok(())
    }
}

impl Prefix {
    pub(super) fn settle(&mut self) -> Result<(), ForkError> {
        let session_id = self.session_id;
        for (&run_id, run) in &self.runs.entries {
            if let Some(turn_number) = run.turn {
                let event = SessionEvent::AgentTurnInterrupted(AgentTurnInterruptedPayload {
                    session_id,
                    run_id,
                    turn_number,
                    run_version: run.version,
                    origin: TurnEndOrigin::Daemon,
                    cause: None,
                });
                self.appends.push((
                    SessionEventDraft::copied(session_id, None, &event)?,
                    SessionEventLinkage::default(),
                ));
            }
            if run.state.is_terminal() {
                continue;
            }
            let run_version = SafeInt::new(run.version.get() + 1)
                .ok_or_else(|| refused("The run has no next version"))?;
            let event = SessionEvent::AgentRunStopped(AgentRunStoppedPayload {
                session_id,
                run_id,
                run_version,
                previous_state: run.state,
                new_state: AgentRunStoppedNewState::Value,
                failure_category: None,
                recovery_condition: None,
                intended_close: None,
                trigger: None,
            });
            self.statements.push(swap_run_state_statement(
                &state_change_swap_of(&event).expect("a stopped run has a transition"),
            ));
            self.appends.push((
                SessionEventDraft::copied(session_id, None, &event)?,
                SessionEventLinkage::default(),
            ));
        }
        Ok(())
    }
}
