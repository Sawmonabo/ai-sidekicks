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
    lead: Option<AgentId>,
    agents: HashSet<AgentId>,
    children: HashMap<ChildHandle, (ProviderId, String)>,
    identities: HashSet<(ProviderId, String)>,
    carried: HashSet<(RunId, ChildHandle)>,
}

struct CopiedRun {
    parent: Option<RunId>,
    corrected: bool,
    child: Option<ChildHandle>,
    version: SafeInt<0>,
    state: RunState,
    turn: Option<SafeInt<1>>,
}

fn invalid_tree() -> ForkError {
    refused("The session’s Sidekick history is incomplete or inconsistent")
}

impl CopiedRuns {
    pub(in crate::create) fn record_lead(
        &mut self,
        agent: &AgentSubscribeEntry,
    ) -> Result<(), ForkError> {
        if !agent.ancestry.is_empty() || self.lead.replace(agent.agent_id).is_some() {
            return Err(invalid_tree());
        }
        self.agents.insert(agent.agent_id);
        Ok(())
    }

    pub(in crate::create) fn has_agent(&self, agent: AgentId) -> bool {
        self.agents.contains(&agent)
    }

    pub(in crate::create) fn has_child(&self, handle: &ChildHandle) -> bool {
        self.children.contains_key(handle)
    }

    fn record_child(&mut self, child: &ProviderChildStart, parent: RunId) -> Result<(), ForkError> {
        if child_queue_agent(&child.child_handle).is_some() {
            return Err(invalid_tree());
        }
        let identity = (
            child.provider.clone(),
            child.subagent_id.as_str().to_owned(),
        );
        if let Some(handle) = &child.parent_child_handle {
            let (provider, id) = self.children.get(handle).ok_or_else(invalid_tree)?;
            if provider != &child.provider
                || child.parent_subagent_id.as_ref().map(|id| id.as_str()) != Some(id.as_str())
            {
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
        self.carried.insert((parent, child.child_handle.clone()));
        Ok(())
    }

    fn queue(&mut self, queued: &AgentRunQueuedPayload) -> Result<(), ForkError> {
        let parent = queued.parent_run_id();
        if parent.is_some_and(|id| !self.contains(id)) || self.contains(queued.run_id()) {
            return Err(invalid_tree());
        }
        let child = match queued {
            AgentRunQueuedPayload::SessionAgent(start) => {
                if !self.has_agent(start.agent_id) {
                    return Err(invalid_tree());
                }
                match (parent, start.reached_by, start.provider_child.as_deref()) {
                    (None, None, None) if self.lead == Some(start.agent_id) => None,
                    (Some(_), Some(ChildRunProvenance::BridgeRun), None) => None,
                    (Some(parent), Some(ChildRunProvenance::ProviderSubagent), Some(child)) => {
                        self.record_child(child, parent)?;
                        Some(child.child_handle.clone())
                    }
                    _ => return Err(invalid_tree()),
                }
            }
            AgentRunQueuedPayload::ResolvedAgent(start) => {
                let agent = &start.resolved_agent;
                if parent.is_none()
                    || start.reached_by != Some(ChildRunProvenance::BridgeRun)
                    || self.lead == Some(agent.agent_id)
                    || agent.ancestry.iter().any(|member| match member {
                        AgentTreeMember::Agent { agent_id } => {
                            *agent_id == agent.agent_id || !self.has_agent(*agent_id)
                        }
                        AgentTreeMember::ProviderChild {
                            run_id,
                            child_handle,
                        } => !self.carried.contains(&(*run_id, child_handle.clone())),
                    })
                {
                    return Err(invalid_tree());
                }
                self.agents.insert(agent.agent_id);
                None
            }
        };
        self.entries.insert(
            queued.run_id(),
            CopiedRun {
                parent,
                corrected: false,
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
            next = self.entries.get(&id).ok_or_else(invalid_tree)?.parent;
        }
        let run = self.entries.get_mut(&child).ok_or_else(invalid_tree)?;
        if run.parent.is_none() || run.corrected {
            return Err(invalid_tree());
        }
        run.parent = Some(parent);
        run.corrected = true;
        if let Some(handle) = &run.child {
            self.carried.insert((parent, handle.clone()));
        }
        Ok(())
    }

    pub(in crate::create) fn contains(&self, run: RunId) -> bool {
        self.entries.contains_key(&run)
    }

    pub(in crate::create) fn has_live(&self) -> bool {
        self.entries.values().any(|run| !run.state.is_terminal())
    }

    pub(in crate::create) fn observe(&mut self, event: &SessionEvent) -> Result<(), ForkError> {
        let gap = || refused("The session has a gap in its run history");
        if let SessionEvent::AgentRunQueued(queued) = event {
            self.queue(queued)?;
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
