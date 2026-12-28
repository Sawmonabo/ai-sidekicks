//! Independent agents take their own provider session, binding and setup gates.
//! Both a workflow step and the person's dispatch start through the same checked turn.

use std::path::PathBuf;
use std::sync::Arc;

use futures::FutureExt as _;
use rusqlite::Connection;
use sidekicks_contracts::agent::definition::AgentId;
use sidekicks_contracts::agent::methods::AgentSubscribeEntry;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::provider::driver::capabilities::ExecutionPosture;
use sidekicks_contracts::run::children::{
    AgentChildRunControlRefusedDetails, AgentChildRunControlRefusedReason,
};
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::queue::{
    MessageContent, QueueItemDeliveryFailureCause, QueueItemNotDeliveredReason,
};
use sidekicks_contracts::run::queued::ChildRunProvenance;
use sidekicks_contracts::run::state::RunState;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::workflow::run::id::WorkflowRunId;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_ipc::not_found::agent::agent_not_found;
use sidekicks_provider::driver::callback_tool::BridgeGrant;
use sidekicks_provider::driver::contract::ProviderDriver;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::contract::params_and_results::{
    ObservedBinding, RunOpening, StartRunParams,
};
use sidekicks_provider::driver::error_causes::RecoveryOrigin;
use sidekicks_provider::driver::run_control::InterruptRunRequest;
use sidekicks_provider::outbound_text::OutboundTextOrigin;
use sidekicks_provider::runtime_binding::store::RuntimeBinding;
use sidekicks_session::agent_tree::lookup::helper_owner;
use sidekicks_session::agent_tree::store::AgentTreeNode;
use sidekicks_session::agent_tree::{
    ChildRunScope, agent_queue_handle, latest_child_run, live_child_runs,
};
use sidekicks_session::agents::entry::compose_agent_entry;
use sidekicks_session::directory::provider_port::SessionProviderOpening;
use sidekicks_session::queue_store::{
    HelperFollowup, QueueItemReader, QueueItemRecord, QueueMessageBody,
};
use sidekicks_session::run::agent::{RunAgentReader, read_session_lead};
use sidekicks_session::run::read::{RunStateReader, read_run_provider};
use sidekicks_session::run::start_request::{
    DaemonStopRefusal, RunContinueRequest, RunStartRequest, RunTurnStart,
};
use sidekicks_std::keyed_lock::KeyHold;
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::events::log_service::admission::AppendCancellation;
use sidekicks_store::events::session::read::session_read_bound;
use sidekicks_workflow::engine::ports::PortError;
use sidekicks_workspace::run_setup_gates::{ChildPostureSource, ParentRun};

use super::opening::{DriverOpening, OpeningItem, read_step_bound};
use super::{Placed, QueueAdmission, opening_words};
use crate::agent_switch::prepare_delivery;
use crate::changes::QueueKey;
use crate::delivery::run_end::failed_delivery_reason;
use crate::error::QueueError;
use crate::provider_session::account_starts::StartAccountHold;
use crate::provider_session::errors::ProviderSessionError;
use crate::read;

mod approval;
mod dispatch;

use approval::ApprovalTurn;

/// An existing agent's next turn or a message reopening an interrupted turn.
#[derive(Clone, Copy)]
pub(crate) enum ChildContinuation {
    /// Keep this agent's conversation, including when another turn is still running.
    Agent(AgentId),
    /// Only this turn may take the new opening.
    Interrupted(RunId),
}

/// The provider conversation that created a native helper, even if its original turn ended.
pub(crate) enum HelperParent {
    /// The session lead and the account its next turn would use.
    Lead(ProviderAccountId),
    /// An independent agent, whose own queue and provider can differ from the lead's.
    Agent {
        /// The agent that can reach this helper.
        agent_id: AgentId,
        /// Its newest standalone turn.
        run_id: RunId,
        /// How to deliver to that turn.
        state: RunState,
        /// Whether an interrupted turn can continue on this queue.
        can_continue: bool,
    },
}

/// Instructions for a helper travel on its parent's turn. Its message stays on its row.
pub(crate) fn helper_followup(
    driver: &dyn ProviderDriver,
    node: &AgentTreeNode,
    content: &MessageContent,
    parent: &HelperParent,
) -> Box<HelperFollowup> {
    Box::new(HelperFollowup {
        child_handle: node.child_handle.clone(),
        child_run_id: node.own_run_id,
        through_lead: matches!(parent, HelperParent::Lead(_)),
        instruction: driver.helper_followup(&node.subagent_id, content).into(),
    })
}

/// The resolved provider and directory of a person's run, re-read on recovery.
pub(crate) struct Dispatch {
    /// The agent and the settings resolved for this dispatch.
    pub(crate) agent: AgentSubscribeEntry,
    /// The account that will run it.
    pub(crate) account: ProviderAccountId,
    workflow_run_id: Option<WorkflowRunId>,
    /// The directory used to prepare this exact opening.
    pub(crate) working_folder: PathBuf,
    /// The same tool registrations checked at admission and sent to the driver.
    pub(crate) prepared: Arc<SessionProviderOpening>,
}

/// A bridge keeps the conversation through its most recent recorded binding.
pub(super) struct BridgeBinding {
    run_id: RunId,
    driver: Arc<dyn ProviderDriver>,
}

/// A reviewer override can resume only the exact conversation that requested it.
pub(crate) enum AgentOpening<'a> {
    /// A new or resumed turn. An approval names the only allowed conversation.
    Turn {
        origin: RecoveryOrigin,
        expected_handle: Option<&'a str>,
        account: &'a StartAccountHold<'a>,
        parent: ParentRun,
    },
    /// Reattach this ended run's exact conversation under the queue's existing
    /// account and transition holds. Only its native helper will receive a turn.
    Helper(&'a RuntimeBinding),
}

/// A person's message has a delivery receipt. A reviewer override has only its own press.
pub(super) enum AgentInput {
    /// An opening with a queue delivery receipt.
    Message(Arc<QueueItemRecord>),
    /// The daemon's narration for an accepted retry.
    Approval(Arc<ApprovalTurn>),
}

impl AgentInput {
    fn message(&self) -> Option<&QueueItemRecord> {
        match self {
            Self::Message(message) => Some(message),
            Self::Approval(_) => None,
        }
    }
}

/// The opening the provider receives after its memory admission.
pub(super) struct AgentStart {
    pub(super) admission: Arc<QueueAdmission>,
    pub(super) driver: Arc<dyn ProviderDriver>,
    pub(super) agent: AgentSubscribeEntry,
    pub(super) session_id: SessionId,
    pub(super) run_id: RunId,
    pub(super) parent: RunId,
    pub(super) workflow_run_id: Option<WorkflowRunId>,
    pub(super) origin: OutboundTextOrigin,
    pub(super) input: AgentInput,
    /// An interrupted run may resume with a different first waiting message.
    pub(super) task_grant: Option<Box<BridgeGrant>>,
    pub(super) working_folder: PathBuf,
    pub(super) prepared: Arc<SessionProviderOpening>,
}

/// Fail on unreadable or historical conversations before preparing or queuing an opening.
/// Only the session lead can exist before its first queued turn.
pub(crate) fn require_child_target(
    reader: &Connection,
    session: SessionId,
    target: ChildContinuation,
    bound: i64,
) -> Result<(), QueueError> {
    let agent = match target {
        ChildContinuation::Agent(id) => id,
        ChildContinuation::Interrupted(run) => {
            let owner = RunStateReader::new(reader)
                .read_run_parentage(&run)?
                .filter(|owner| owner.session_id == session)
                .ok_or_else(|| crate::send::run_changed(session))?;
            if owner.reached_by == Some(ChildRunProvenance::ProviderSubagent) {
                return Ok(());
            }
            RunAgentReader::new(reader).read_agent(&session, &run)?
        }
    };
    let Some(current) = latest_child_run(reader, session, agent, bound)? else {
        if matches!(target, ChildContinuation::Agent(_))
            && read_session_lead(reader, &session, bound)?
                .is_some_and(|lead| lead.agent_id == agent)
        {
            return Ok(());
        }
        return Err(agent_not_found(&agent).into());
    };
    if !current.can_steer {
        return Err(DomainError::new(
            "This Sidekick’s conversation is unavailable here",
            RefusalCode::AgentChildRunControlRefused,
        )
        .with_detail(AgentChildRunControlRefusedDetails {
            reason: AgentChildRunControlRefusedReason::ChildEnded,
        })
        .into());
    }
    if let ChildContinuation::Interrupted(run) = target
        && current.run_id != run
    {
        return Err(crate::send::run_changed(session).into());
    }
    Ok(())
}

impl QueueAdmission {
    /// Refuse a lost conversation under the queue hold after dispatch preparation.
    /// A native callback continues on its current driver.
    pub(crate) async fn check_child_continuation(
        &self,
        hold: &KeyHold<'_, SessionId>,
        target: ChildContinuation,
    ) -> Result<(), QueueError> {
        let session = *hold.key();
        let bound = session_read_bound(&*self.deps.read_damaged_from_sequence, &session, None);
        self.deps
            .pool
            .read(ReadLength::Short, move |reader| {
                let snapshot = reader.unchecked_transaction()?;
                require_child_target(&snapshot, session, target, bound)
            })
            .await
    }

    /// Finds the conversation that owns a helper. A different provider cannot wake it.
    pub(crate) async fn helper_parent(
        &self,
        node: &AgentTreeNode,
    ) -> Result<Option<(HelperParent, Arc<dyn ProviderDriver>)>, QueueError> {
        let session_id = node.session_id;
        let run_id = node.own_run_id;
        let provider = node.provider_name.clone();
        let bound = session_read_bound(&*self.deps.read_damaged_from_sequence, &session_id, None);
        let owner = self
            .deps
            .pool
            .read(ReadLength::Short, move |reader| {
                let snapshot = reader.unchecked_transaction()?;
                let reader = &snapshot;
                let Some(agent_id) = helper_owner(reader, session_id, run_id, &provider, bound)?
                else {
                    return Ok::<_, QueueError>(None);
                };
                if read_session_lead(reader, &session_id, bound)?
                    .is_some_and(|lead| lead.agent_id == agent_id)
                {
                    return Ok(Some(None));
                }
                Ok(latest_child_run(reader, session_id, agent_id, bound)?
                    .filter(|run| run.can_steer)
                    .map(|run| {
                        Some(HelperParent::Agent {
                            agent_id,
                            run_id: run.run_id,
                            state: run.state,
                            can_continue: run.provenance == ChildRunProvenance::BridgeRun,
                        })
                    }))
            })
            .await?;
        match owner {
            Some(Some(parent)) => Ok(Some((
                parent,
                self.deps.providers.lookup(&node.provider_name)?,
            ))),
            Some(None) => {
                let (provider, account, driver) = self.admit_session_account(session_id).await?;
                Ok((provider == node.provider_name)
                    .then_some((HelperParent::Lead(account), driver)))
            }
            None => Ok(None),
        }
    }

    /// A native helper interrupted at a tool hook still belongs to this process.
    pub(crate) async fn has_held_helper(&self, run_id: RunId) -> Result<bool, QueueError> {
        Ok(self
            .bound_driver(run_id)
            .await?
            .is_some_and(|driver| driver.has_held_helper(run_id)))
    }

    /// Prevent a resting helper from reopening the conversation until the caller
    /// records the close. A busy transition refuses before release. A canceled
    /// caller gets no hold and the driver keeps its binding.
    pub async fn release_bridge(
        &self,
        session_id: SessionId,
        agent_id: AgentId,
        cancel: &AppendCancellation,
    ) -> Result<Option<KeyHold<'_, SessionId>>, QueueError> {
        let transition = self
            .deps
            .provider_sessions
            .try_hold_existing(session_id)
            .await?;
        Ok(self
            .release_binding(session_id, agent_id, Some(cancel))
            .await?
            .then_some(transition))
    }

    async fn release_binding(
        &self,
        session_id: SessionId,
        agent_id: AgentId,
        cancel: Option<&AppendCancellation>,
    ) -> Result<bool, QueueError> {
        let binding = {
            let mut state = self.lock();
            if cancel.is_some_and(AppendCancellation::is_canceled) {
                return Ok(false);
            }
            state.bridges.remove(&(session_id, agent_id)).flatten()
        };
        if let Some(binding) = binding {
            // Stopping the calling turn must not cancel the driver's close midway.
            self.tasks
                .spawn(async move { binding.driver.close_agent_run(binding.run_id).await })
                .await
                .map_err(|error| DriverError::Internal(Box::new(error)))??;
        }
        Ok(true)
    }

    /// Release each held conversation after the session closes, including idle ones.
    pub(crate) async fn release_session_bridges(&self, session_id: SessionId) {
        let agents: Vec<_> = self
            .lock()
            .bridges
            .keys()
            .filter_map(|&(session, agent)| (session == session_id).then_some(agent))
            .collect();
        for agent in agents {
            if let Err(error) = self.release_binding(session_id, agent, None).await {
                tracing::error!(
                    %session_id,
                    agent_id = %agent,
                    error = &error as &(dyn std::error::Error + 'static),
                    "closing the session's bridged conversation failed"
                );
            }
        }
    }

    // Bind before releasing the old owner so the provider never loses a held conversation.
    async fn retain_conversation(
        &self,
        session: SessionId,
        agent: AgentId,
        run_id: RunId,
        driver: &Arc<dyn ProviderDriver>,
    ) -> Result<(), DriverError> {
        let previous = self
            .lock()
            .bridges
            .get_mut(&(session, agent))
            .and_then(|held| {
                held.replace(BridgeBinding {
                    run_id,
                    driver: Arc::clone(driver),
                })
            });
        if let Some(previous) = previous.filter(|binding| binding.run_id != run_id) {
            previous.driver.close_agent_run(previous.run_id).await?;
        }
        Ok(())
    }

    /// Releases the reservation even when a bridge keeps the provider's conversation open.
    pub(crate) async fn close_child(&self, run_id: RunId) -> Result<(), QueueError> {
        let held = self
            .lock()
            .bridges
            .values()
            .flatten()
            .any(|binding| binding.run_id == run_id);
        self.release(run_id);
        if !held && let Some(driver) = self.bound_driver(run_id).await? {
            driver.close_agent_run(run_id).await?;
        }
        Ok(())
    }

    async fn bound_driver(
        &self,
        run_id: RunId,
    ) -> Result<Option<Arc<dyn ProviderDriver>>, QueueError> {
        let binding = self
            .deps
            .pool
            .read(ReadLength::Short, move |reader| {
                Ok::<_, QueueError>(read_run_provider(reader, &run_id)?)
            })
            .await?;
        Ok(binding
            .map(|binding| self.deps.providers.lookup(&binding.provider))
            .transpose()?)
    }

    /// Starts or recovers a queued child independently of the lead's queue and holds.
    pub(crate) fn start_child(
        self: &Arc<Self>,
        session_id: SessionId,
        run_id: RunId,
        parent: RunId,
        dispatch: Option<Dispatch>,
    ) {
        let Some(done) = self.begin(run_id) else {
            return;
        };
        let admission = Arc::clone(self);
        self.tasks.spawn(async move {
            let result = admission
                .start_dispatch(session_id, run_id, parent, dispatch, None)
                .await;
            if let Err(error) = result {
                let state = read::run_state(&admission.deps.pool, run_id).await;
                if matches!(state, Ok(Some(RunState::Interrupted))) {
                    let hold = admission.deps.session_lock.hold_session(session_id).await;
                    admission.release(run_id);
                    let reason = failed_delivery_reason(
                        QueueItemDeliveryFailureCause::ContinueFailed,
                        Some(&error),
                    );
                    if let Err(settle) = admission
                        .mark_waiting_undelivered(&hold, run_id, reason)
                        .await
                    {
                        super::log_failure(
                            session_id,
                            run_id,
                            &settle,
                            "settling a helper's failed continue",
                        );
                    }
                    super::log_failure(session_id, run_id, &error, "continuing a helper");
                    // Release the pending start before another send can take the hold.
                    admission.finish(run_id, &done);
                    admission.note_run_change(session_id);
                    return;
                }
                admission
                    .settle_failed_start(session_id, run_id, error)
                    .await;
            }
            admission.finish(run_id, &done);
            admission.note_run_change(session_id);
        });
    }

    async fn start_dispatch(
        self: &Arc<Self>,
        session_id: SessionId,
        run_id: RunId,
        parent: RunId,
        dispatch: Option<Dispatch>,
        approval: Option<Arc<ApprovalTurn>>,
    ) -> Result<(), QueueError> {
        let task_run = approval
            .as_ref()
            .map_or(run_id, |approval| approval.original_run);
        let (agent, task) = self
            .deps
            .pool
            .read(ReadLength::Short, move |reader| {
                Ok::<_, QueueError>((
                    RunAgentReader::new(reader).read_agent(&session_id, &run_id)?,
                    QueueItemReader::new(reader).bridge_task(&session_id, &task_run)?,
                ))
            })
            .await?;
        // Device sends and successors after a token stop share the conversation's
        // order even when no agent supplied a task.
        {
            let mut changes = self.run_changes.follow(session_id);
            let mut messages = self.deps.signals.change_count(&QueueKey {
                session_id,
                child_handle: Some(agent_queue_handle(agent)),
            });
            let mut stopping = self.stopping.subscribe();
            loop {
                // A canceled task can finish ahead of its predecessor. A failed restart
                // can leave the interrupted state unchanged and settle only its opening.
                let bound =
                    session_read_bound(&*self.deps.read_damaged_from_sequence, &session_id, None);
                let runs = self
                    .deps
                    .pool
                    .read(ReadLength::Short, move |reader| {
                        Ok::<_, QueueError>(live_child_runs(
                            reader,
                            session_id,
                            agent,
                            bound,
                            ChildRunScope::Conversation,
                        )?)
                    })
                    .await?;
                let Some(place) = runs.iter().position(|id| *id == run_id) else {
                    return Ok(());
                };
                if place + 1 == runs.len() {
                    break;
                }
                tokio::select! {
                    _ = stopping.wait_for(|stopping| *stopping) => return Ok(()),
                    changed = changes.changed() => if changed.is_err() { return Ok(()); },
                    changed = messages.changed() => if changed.is_err() { return Ok(()); },
                }
            }
        }
        let mut spend = self.watch_spend(session_id);
        if !self.wait_for_spend(session_id, run_id, &mut spend).await? {
            return Ok(());
        }
        let Dispatch {
            agent,
            account,
            workflow_run_id,
            working_folder,
            prepared,
        } = if let Some(dispatch) = dispatch {
            dispatch
        } else {
            let agent = self
                .deps
                .pool
                .read(ReadLength::Short, move |reader| {
                    let agents = RunAgentReader::new(reader);
                    let agent = agents.read_agent_binding(&session_id, &run_id)?;
                    Ok::<_, QueueError>(compose_agent_entry(agent, ObservedBinding::default()))
                })
                .await?;
            self.prepare_dispatch(session_id, agent, None, task.as_ref(), None, None)
                .await?
        };
        let is_continue =
            read::run_state(&self.deps.pool, run_id).await? == Some(RunState::Interrupted);
        let provider = &agent.binding.provider_name;
        let driver = self.deps.providers.lookup(provider)?;
        let starts_process = driver
            .starts_agent_process(
                agent.agent_id,
                account,
                Some(&prepared.create_params),
                prepared.workspace.as_deref(),
            )
            .await;
        match self
            .wait_for_place(provider, starts_process, session_id, run_id)
            .await?
        {
            Placed::Released => return Ok(()),
            Placed::TimedOut => {
                let hold = self.deps.session_lock.hold_session(session_id).await;
                if is_continue {
                    return self
                        .mark_waiting_undelivered(
                            &hold,
                            run_id,
                            QueueItemNotDeliveredReason::TimedOut {},
                        )
                        .await;
                }
                let waiting = self.read_waiting(run_id).await?;
                return self
                    .end_waiting_undelivered(&hold, run_id, waiting, None, None)
                    .await;
            }
            Placed::Admitted => {}
        }
        if !self.wait_for_spend(session_id, run_id, &mut spend).await? {
            self.release(run_id);
            return Ok(());
        }
        let input = {
            let hold = self.deps.session_lock.hold_session(session_id).await;
            // A queued start and a recovered start take ownership from the same durable
            // receipt. A later message from the person also keeps an open conversation.
            let agent_id = agent.agent_id;
            let (candidates, keep) = self
                .deps
                .pool
                .read(ReadLength::Short, move |reader| {
                    Ok::<_, QueueError>((
                        QueueItemReader::new(reader).list_waiting_for_run(&run_id)?,
                        sidekicks_session::queue_store::bridge::is_open(
                            reader, session_id, agent_id,
                        )?,
                    ))
                })
                .await?;
            if task.is_some() && !keep {
                return Err(QueueError::Canceled);
            }
            let input = if let Some(approval) = approval {
                AgentInput::Approval(approval)
            } else if let Some(message) =
                self.take_opening(self.pending_reservation(run_id), &candidates)
            {
                AgentInput::Message(Arc::new(message))
            } else {
                self.release(run_id);
                // A restart before an approval reached its driver leaves no person message
                // to replay. Retire that empty opening so a later press can retry the denial.
                if candidates.is_empty()
                    && read::run_state(&self.deps.pool, run_id).await? == Some(RunState::Queued)
                {
                    self.stop_emptied_run(&hold, run_id, Vec::new(), Vec::new())
                        .await?;
                }
                return Ok(());
            };
            if keep {
                self.lock()
                    .bridges
                    .entry((session_id, agent_id))
                    .or_default();
            }
            input
        };
        let turn = Arc::new(AgentStart {
            admission: Arc::clone(self),
            driver,
            agent,
            session_id,
            run_id,
            parent,
            workflow_run_id,
            origin: match &input {
                AgentInput::Message(message) => message.body.as_message().map_or(
                    OutboundTextOrigin::HumanText,
                    QueueMessageBody::provider_origin,
                ),
                AgentInput::Approval(_) => OutboundTextOrigin::SystemNarration,
            },
            task_grant: task.and_then(|task| task.grant).filter(|_| {
                input
                    .message()
                    .and_then(|message| message.body.as_message())
                    .is_none_or(|message| message.bridge_task.is_none())
            }),
            input,
            working_folder,
            prepared,
        });
        if starts_process {
            self.lock()
                .child_processes
                .insert(run_id, (turn.agent.agent_id, Arc::clone(&turn.driver)));
        }
        if let Err(error) = turn.start(is_continue).await {
            self.deps.openings.remove(run_id);
            if is_continue && DaemonStopRefusal::is_among_causes(error.as_ref()) {
                self.release(run_id);
                return Ok(());
            }
            if let Some(message) = turn.input.message()
                && read::run_state(&self.deps.pool, run_id).await? == Some(RunState::Failed)
            {
                self.record_failed_opening(
                    message,
                    error.as_ref(),
                    QueueItemDeliveryFailureCause::StartFailed,
                )
                .await?;
            }
            return Err(QueueError::AgentStart(error));
        }
        // If recording fails the run's end settles this same opening. Nothing hands it twice.
        if let Some(message) = turn.input.message() {
            self.record_admitted(message, run_id).await?;
        }
        self.deps.openings.remove(run_id);
        Ok(())
    }
}

impl AgentStart {
    /// Runs setup and starts the provider before marking the opening delivered.
    pub(super) async fn start(self: &Arc<Self>, is_continue: bool) -> Result<(), PortError> {
        let run_id = self.run_id;
        let deps = &self.admission.deps;
        let parent = self.parent;
        let workspace_id = deps
            .pool
            .read(ReadLength::Short, move |reader| {
                Ok::<_, QueueError>(RunStateReader::new(reader).read_run_bound_workspace(&parent)?)
            })
            .await?;
        // A setup gate can wait on the workspace. Do not hold the provider across it.
        let prepared = if self.workflow_run_id.is_some() {
            self.opening_on_account(false).await?.0
        } else {
            Arc::clone(&self.prepared)
        };
        let execution_posture = prepared
            .create_params
            .execution_posture
            .clone()
            .expect("the agent's execution posture was resolved");
        let turn = Arc::clone(self);
        let driver = Arc::clone(&self.driver);
        let parent_run = ParentRun {
            posture_source: ChildPostureSource::Agent,
            run_id: parent,
            workspace_id,
            workflow_run_id: self.workflow_run_id,
        };
        let turn = RunTurnStart {
            run_id,
            workspace_id,
            parent_run: Some(parent_run),
            execution_posture,
            start_driver: Box::new(move || {
                let turn = Arc::clone(&turn);
                let origin = if is_continue {
                    RecoveryOrigin::Continue
                } else {
                    RecoveryOrigin::RunStart
                };
                async move { turn.open(origin, parent_run).await }.boxed()
            }),
            interrupt_driver: Box::new(move || {
                let driver = Arc::clone(&driver);
                async move {
                    driver
                        .interrupt_run(InterruptRunRequest {
                            run_id,
                            reason: None,
                        })
                        .await
                        .map_err(Into::into)
                }
                .boxed()
            }),
        };
        let opening_words = self
            .input
            .message()
            .and_then(|message| opening_words(&message.body));
        if is_continue {
            deps.engine
                .continue_run(RunContinueRequest {
                    turn,
                    opening_words,
                })
                .await?;
        } else {
            deps.engine
                .start_run(RunStartRequest {
                    turn,
                    provider: self.agent.binding.provider_name.clone(),
                    output_speed: self.agent.binding.output_speed.clone(),
                    opening_words,
                    running_companions: None,
                })
                .await?;
        }
        Ok(())
    }

    fn grants(&self) -> impl Iterator<Item = &BridgeGrant> {
        self.task_grant.as_deref().into_iter().chain(
            self.input
                .message()
                .and_then(|message| message.body.as_message())
                .and_then(QueueMessageBody::bridge_grant),
        )
    }

    async fn open(
        &self,
        origin: RecoveryOrigin,
        parent: ParentRun,
    ) -> Result<ExecutionPosture, PortError> {
        let deps = &self.admission.deps;
        let (expected_handle, message) = match &self.input {
            AgentInput::Message(message) => {
                let OpeningItem::Ready(item) = DriverOpening::of(message)
                    .ok_or("the agent's opening is not a message")?
                    .item
                else {
                    return Err("a plan hand-off must open on the lead".into());
                };
                (None, Some((message.id, item)))
            }
            AgentInput::Approval(approval) => (Some(approval.resume_handle.as_str()), None),
        };
        // A workflow permission check belongs to the payer that accepts its input.
        // Keep that selection through submission, never through a turn's completion.
        let (binding_id, prepared, _selection) = loop {
            let (prepared, account) = self.opening_on_account(true).await?;
            for grant in self.grants() {
                grant.verify_opening(&self.agent, &prepared.create_params)?;
            }
            let opened = deps
                .provider_sessions
                .open_agent(
                    self.driver.as_ref(),
                    self.run_id,
                    &self.agent,
                    &prepared,
                    self.working_folder.clone(),
                    AgentOpening::Turn {
                        origin,
                        expected_handle,
                        account: &account,
                        parent,
                    },
                )
                .await?;
            if let Some(id) = opened {
                break (id, prepared, self.workflow_run_id.map(|_| account));
            }
        };
        self.admission
            .retain_conversation(
                self.session_id,
                self.agent.agent_id,
                self.run_id,
                &self.driver,
            )
            .await?;
        let session = &prepared.create_params;
        let step_bound = read_step_bound(&deps.pool, self.session_id).await?;
        for grant in self.grants() {
            grant.verify_live(
                &deps.providers,
                self.driver.as_ref(),
                self.session_id,
                &self.agent,
            )?;
        }
        if let AgentInput::Approval(approval) = &self.input {
            return approval
                .open(self, binding_id, step_bound, &session.provider_account_id)
                .await;
        }
        let (message_id, item) = message.ok_or("the agent has no opening item")?;
        let mut params = StartRunParams {
            run_id: self.run_id,
            opening: RunOpening {
                session_id: self.session_id,
                binding_id,
                agent_id: self.agent.agent_id,
                message_id,
                item,
            },
            origin: self.origin,
            model: Some(session.model.clone()),
            larger_window: session.larger_window,
            effort: session.effort.clone(),
            conversation_history: None,
            output_speed: session.output_speed.clone(),
            options: session.options.clone(),
            output_speed_for_turn: None,
            delivery: None,
            output_schema: session.output_schema.clone(),
            step_bound,
        };
        let delivery = prepare_delivery(self.grants(), &deps.provider_sessions, &mut params)?;
        self.driver.start_run(params).await?;
        Ok(delivery.sent().ok_or(ProviderSessionError::NoPosture {
            session_id: self.session_id,
        })?)
    }
}
