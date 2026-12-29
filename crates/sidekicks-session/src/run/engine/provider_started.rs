//! The runs a provider starts itself in a session's open process: a subagent the provider started
//! beneath a live run, queued beneath its parent with its agent tree node written in the same
//! append, and the turn it started on an interrupted run with messages it kept from that run's
//! interrupted turn. Native helpers inherit a live parent's authority. On continuation
//! they recheck their own stamped grant and checkout. A continued lead turn runs in the
//! session's current workspace.

use std::sync::Weak;

use sidekicks_contracts::agent::definition::AgentId;
use sidekicks_contracts::event::session::SessionEvent;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::queued::{
    AgentRunQueuedNewState, AgentRunQueuedPayload, ChildRunProvenance, ProviderChildStart,
    RunQueuedSessionAgentPayload,
};
use sidekicks_contracts::run::state::RunState;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_provider::driver::run_control::InterruptRunRequest;
use sidekicks_provider::run::delivery::{ChildRunSubagent, RunSetupRefusal};
use sidekicks_provider::run::posture::{ExecutionPostureRejection, PostureGateError};
use sidekicks_provider::run::state_entry::RunStateEntry;
use sidekicks_std::mutex_lock::lock;
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::events::log_service::admission::StartingWork;
use sidekicks_store::events::session::appender::SessionEventDraft;
use sidekicks_workspace::run_setup_gates::{RunSetupContext, RunSetupGateError};

use crate::agent_tree::projection::{ProviderChildNodeWrite, provider_child_node_statement};
use crate::agent_tree::store::{find_node, mint_child_handle};
use crate::driver_resolution::{LiveRunDriverError, read_run_driver};
use crate::run::agent::RunAgentReader;
use crate::run::engine::errors::RunEngineError;
use crate::run::engine::live::ContinuingGuard;
use crate::run::engine::start::{has_left_interrupted, setup_failure_message};
use crate::run::engine::{LiveAppend, RunEngine, SubagentRunStart, with_cleanup_failures};
use crate::run::projection::insert_queued_run_statement;
use crate::run::read::{RunRead, RunStateReader, read_run_provider};
use crate::run::refusals::RunRefusal;
use crate::run::state_change::{RunStateChange, RunWriteCompanions};

mod direct_helper;

/// The disposition of a turn the provider already started with kept messages.
#[derive(Debug)]
pub enum KeptRunContinuation {
    /// This call moved the run to running.
    Continued,
    /// The same run is already running under a live grant.
    Running,
    /// The run ended for good.
    Ended,
    /// Another continuation or resume holds the run, or it cannot take this turn.
    Held,
}

impl RunEngine {
    /// Starts the run of the subagent `subagent` the provider started beneath `parent_run_id`,
    /// sharing its process and so its provider and account: `agent.run.queued` naming the parent,
    /// the parent's agent, which asked its provider for the subagent, the parent's current
    /// payer and the subagent's node, which the same append writes or binds to this
    /// run, then `starting`, every setup gate at the parent's live posture, and `running`
    /// stamped with the posture the gates resolved. A gate's refusal ends the
    /// run `failed` with no posture stamped and answers [`SubagentRunStart::Refused`]. Returns
    /// `None` when the subagent's own run ended some other way while its gates ran.
    /// Fails with [`PostureGateError::ParentUnavailable`] when the parent ended before
    /// admission and no child was queued. Also fails with
    /// [`RunRefusal::NotFound`] for a parent the daemon has no run for, with a driver error for a
    /// parent with no binding on its chain, with the append's error when the node is refused,
    /// and when a refused run's end is not written.
    pub(crate) async fn start_provider_subagent_run(
        &self,
        parent_run_id: RunId,
        subagent: ChildRunSubagent,
    ) -> Result<Option<SubagentRunStart>, RunEngineError> {
        let admission = self.admit_start(parent_run_id)?;
        let run_id = RunId::try_from(mint_uuid_v7()).expect("a minted UUID is a run id");
        let subagent_id = subagent.subagent_id.clone();
        let parent_subagent_id = subagent.parent_subagent_id.clone();
        let (
            session_id,
            agent_id,
            admitted_provider_account_id,
            provider,
            node,
            parent_node,
            parent_workspace_id,
        ) = self
            .pool
            .read(ReadLength::Short, move |reader| {
                let runs = RunStateReader::new(reader);
                let parent = runs
                    .read_run(&parent_run_id)?
                    .ok_or(RunEngineError::Refused(RunRefusal::NotFound {
                        run_id: parent_run_id,
                    }))?;
                let agents = RunAgentReader::new(reader);
                let binding = read_run_provider(reader, &parent_run_id)?.ok_or(
                    LiveRunDriverError::Unbound {
                        run_id: parent_run_id,
                    },
                )?;
                let provider = binding.provider;
                let node = find_node(reader, parent.session_id, &provider, subagent_id.as_str())?;
                let parent_node = match &parent_subagent_id {
                    Some(parent_subagent_id) => find_node(
                        reader,
                        parent.session_id,
                        &provider,
                        parent_subagent_id.as_str(),
                    )?,
                    None => None,
                };
                Ok::<_, RunEngineError>((
                    parent.session_id,
                    agents.read_agent(&parent.session_id, &parent_run_id)?,
                    binding.account,
                    provider,
                    node,
                    parent_node,
                    runs.read_run_bound_workspace(&parent_run_id)?,
                ))
            })
            .await?;
        // Fixed before the append, whose build may run again: the event and the node's row share
        // one instant, and a later start keeps the handle its first one minted.
        let started_at = WireInstant::now();
        let parent_child_handle = parent_node.map(|parent| parent.child_handle);
        let node_write = match &node {
            Some(_) => ProviderChildNodeWrite::BindNewestRun,
            None => ProviderChildNodeWrite::Insert {
                parent_child_handle: parent_child_handle.clone(),
            },
        };
        let provider_child = ProviderChildStart {
            child_handle: node.map_or_else(mint_child_handle, |node| node.child_handle),
            provider,
            subagent_id: subagent.subagent_id,
            parent_subagent_id: subagent.parent_subagent_id,
            parent_child_handle,
            name: subagent.name,
            role: subagent.role,
            provider_path: subagent.provider_path,
            ask: subagent.ask,
            model_id: subagent.model_id,
            effort: subagent.effort,
            setting_sources: subagent.setting_sources,
            start_call_id: subagent.start_call_id,
        };
        let queued = HelperQueue {
            session_id,
            run_id,
            parent_run_id,
            agent_id,
            account: admitted_provider_account_id,
            provider_child,
        };
        let appended = self
            .append_while_live(parent_run_id, |_| {
                queued.append(node_write.clone(), &started_at)
            })
            .await?;
        if appended.is_none() {
            return Err(RunEngineError::Gate {
                run_id: parent_run_id,
                source: Box::new(RunSetupGateError::Failed(Box::new(
                    PostureGateError::ParentUnavailable,
                ))),
            });
        }
        self.admit_queued_helper(admission, run_id, || {
            self.execution_postures.helper_context(
                session_id,
                run_id,
                parent_run_id,
                parent_workspace_id,
            )
        })
        .await
    }

    // Both a provider start and a direct input must pass every setup gate before
    // their own run can carry a turn. Resolve live authority after entering starting.
    async fn admit_queued_helper(
        &self,
        admission: StartingWork,
        run_id: RunId,
        context: impl FnOnce() -> Result<RunSetupContext, RunSetupGateError>,
    ) -> Result<Option<SubagentRunStart>, RunEngineError> {
        self.change(
            RunStateChange {
                expected_state: Some(RunState::Queued),
                ..RunStateChange::new(run_id, RunStateEntry::Starting)
            },
            RunWriteCompanions::default(),
            None,
        )
        .await?;
        drop(admission);
        let gated = match context() {
            Ok(context) => self.gates.assert_run_ready(&context).await,
            Err(source) => Err(source),
        };
        if let Err(source) = gated {
            // A run that ended while its gates ran is no refusal: its helper is not stopped, and
            // what a gate took after that end is let go.
            if self.let_go_if_ended(run_id).await? {
                return Ok(None);
            }
            let is_posture_rejection = matches!(&source, RunSetupGateError::Failed(cause)
                if cause.downcast_ref::<ExecutionPostureRejection>().is_some());
            let gate_error = RunEngineError::Gate {
                run_id,
                source: Box::new(source),
            };
            return match self.end_setup_failed(run_id, &gate_error).await {
                Ok(true) => Ok(Some(SubagentRunStart::Refused(
                    run_id,
                    RunSetupRefusal {
                        cause: setup_failure_message(&gate_error).as_str().to_owned(),
                        is_posture_rejection,
                    },
                ))),
                // Ended some other way between the re-read and the failure's write: no refusal.
                Ok(false) => {
                    self.let_go_if_ended(run_id).await?;
                    Ok(None)
                }
                Err(fail_error) => Err(with_cleanup_failures(
                    gate_error,
                    [Err(fail_error)],
                    "a subagent's run was refused at its setup, and ending the run failed",
                )),
            };
        }
        let Some(resolved_posture) = self.execution_postures.resolved_posture_for(&run_id) else {
            // A run that ended once its gates passed had its posture let go by its end.
            if self.let_go_if_ended(run_id).await? {
                return Ok(None);
            }
            return Err(self
                .fail_setup(run_id, RunEngineError::NoResolvedPosture { run_id })
                .await);
        };
        let running = self
            .change(
                RunStateChange {
                    expected_state: Some(RunState::Starting),
                    ..RunStateChange::new(
                        run_id,
                        RunStateEntry::Running {
                            execution_posture: Some(resolved_posture),
                        },
                    )
                },
                RunWriteCompanions::default(),
                None,
            )
            .await;
        match running {
            Ok(_) => Ok(Some(SubagentRunStart::Running(run_id))),
            // A run that ended while its gates ran let go only what they held by then; what a gate
            // took after that end is let go here.
            Err(refusal @ RunEngineError::Refused(RunRefusal::InvalidTransition { .. })) => {
                if self.let_go_if_ended(run_id).await? {
                    Ok(None)
                } else {
                    Err(refusal)
                }
            }
            Err(running_error) => Err(running_error),
        }
    }

    /// Continues the interrupted run `run_id` on the turn its provider started itself with
    /// messages it kept from the run's interrupted turn. Recheck a native helper's own
    /// grant or a lead's current session posture before stamping `running`. Answers
    /// without writing when another continuation owns this turn. A run that
    /// ended meanwhile has what the gates took released first. Whatever the provider reports on the
    /// run after this call waits for its write. A gate's refusal, a missing posture
    /// ([`RunEngineError::NoSessionPosture`], [`RunEngineError::NoResolvedPosture`]) or a failed
    /// write interrupts the provider's turn, unless the run ended meanwhile, and leaves the run
    /// interrupted, every terminal hook releasing what the gates took, and is returned.
    pub async fn continue_run_with_kept_messages(
        &self,
        run_id: RunId,
    ) -> Result<KeptRunContinuation, RunEngineError> {
        let _admission = self.admit_start(run_id)?;
        // Taken before any await, so a marker the provider sends next waits for the run to run.
        let Some(entry) = lock(&self.live).insert_continuing(run_id, true) else {
            return Ok(KeptRunContinuation::Held);
        };
        let _settles_on_exit = ContinuingGuard {
            live: &self.live,
            run_id,
            entry,
        };
        // The provider reported the interrupted turn's end just before it started this one.
        self.wait_for_ending_writes(&run_id).await;
        let run = self
            .pool
            .read(ReadLength::Short, move |reader| {
                RunStateReader::new(reader)
                    .read_run_parentage(&run_id)?
                    .ok_or(RunEngineError::Refused(RunRefusal::NotFound { run_id }))
            })
            .await?;
        if run.state != RunState::Interrupted {
            return Ok(self.existing_continuation(run_id, run.state));
        }
        let continued = async {
            let _ownership = self.admit_session(run.session_id).await?;
            let context = if run.reached_by == Some(ChildRunProvenance::ProviderSubagent) {
                self.read_retained_context(run.session_id, run_id, run.state)
                    .await?
            } else {
                let execution_posture = self
                    .session_postures
                    .get()
                    .and_then(Weak::upgrade)
                    .and_then(|source| source.opened_execution_posture(&run.session_id))
                    .ok_or(RunEngineError::NoSessionPosture { run_id })?;
                RunSetupContext {
                    run_id,
                    session_id: run.session_id,
                    opening_words: None,
                    workspace_id: None,
                    parent_run: None,
                    execution_posture,
                }
            };
            self.gates
                .assert_run_ready(&context)
                .await
                .map_err(|source| RunEngineError::Gate {
                    run_id,
                    source: Box::new(source),
                })?;
            let resolved_posture = self
                .execution_postures
                .resolved_posture_for(&run_id)
                .ok_or(RunEngineError::NoResolvedPosture { run_id })?;
            self.change(
                RunStateChange {
                    expected_state: Some(RunState::Interrupted),
                    ..RunStateChange::new(
                        run_id,
                        RunStateEntry::Running {
                            execution_posture: Some(resolved_posture),
                        },
                    )
                },
                RunWriteCompanions::default(),
                None,
            )
            .await
        }
        .await;
        match continued {
            Ok(_) => Ok(KeptRunContinuation::Continued),
            Err(RunEngineError::Refused(RunRefusal::InvalidTransition { from_state, .. })) => {
                // A run that ended while its gates ran let go only what they held by then; what a
                // gate took after that end is let go here, so no resolved posture outlives the run.
                self.let_go_if_ended(run_id).await?;
                Ok(self.existing_continuation(run_id, from_state))
            }
            Err(continue_error) => {
                // The provider already runs the turn, so it is interrupted, the run keeping its
                // interrupted end; a run that ended meanwhile has no turn left to interrupt.
                let read = self.read_run(run_id).await;
                let interrupted = if matches!(&read, Ok(Some(run)) if has_left_interrupted(run)) {
                    Ok(())
                } else {
                    self.interrupt_ended_or_running_turn(run_id).await
                };
                let released = self.release_failed_continue(run_id, read).await;
                Err(with_cleanup_failures(
                    continue_error,
                    [interrupted, released],
                    "continuing a run on its provider's turn failed, and ending the turn or a \
                     terminal hook failed",
                ))
            }
        }
    }

    fn existing_continuation(&self, run_id: RunId, state: RunState) -> KeptRunContinuation {
        if state.is_final() {
            KeptRunContinuation::Ended
        } else if state == RunState::Running
            && self
                .execution_postures
                .resolved_posture_for(&run_id)
                .is_some()
        {
            KeptRunContinuation::Running
        } else {
            KeptRunContinuation::Held
        }
    }

    // The run `run_id` as read now when it has ended, `None` while it has not.
    async fn read_ended(&self, run_id: RunId) -> Result<Option<RunRead>, RunEngineError> {
        Ok(self
            .read_run(run_id)
            .await?
            .filter(|run| run.state.is_terminal()))
    }

    // Lets go of what a gate took for `run_id` when it has ended, answering whether it has.
    async fn let_go_if_ended(&self, run_id: RunId) -> Result<bool, RunEngineError> {
        let Some(ended) = self.read_ended(run_id).await? else {
            return Ok(false);
        };
        self.release_gates_after_end(run_id, &ended).await?;
        Ok(true)
    }

    // Interrupts the turn the provider of `run_id` runs; a run that ended while the interrupt went
    // out has no turn left, so the driver's failure for it is no failure.
    async fn interrupt_ended_or_running_turn(&self, run_id: RunId) -> Result<(), RunEngineError> {
        let Err(interrupt_error) = self.interrupt_provider_turn(run_id).await else {
            return Ok(());
        };
        match self.read_run(run_id).await {
            Ok(Some(run)) if has_left_interrupted(&run) => Ok(()),
            Ok(_) => Err(interrupt_error),
            Err(read_error) => Err(with_cleanup_failures(
                interrupt_error,
                [Err(read_error)],
                "interrupting a continued run's turn failed, and reading the run after failed",
            )),
        }
    }

    // Interrupts the turn the provider of `run_id` runs, through the run's own driver.
    async fn interrupt_provider_turn(&self, run_id: RunId) -> Result<(), RunEngineError> {
        let driver = read_run_driver::<RunEngineError>(&self.pool, &self.providers, run_id).await?;
        driver
            .interrupt_run(InterruptRunRequest {
                run_id,
                reason: None,
            })
            .await
            .map_err(|source| RunEngineError::Driver {
                run_id,
                source: Box::new(source),
            })
    }
}

// The helper's own run and tree pointer always change in the same write.
struct HelperQueue {
    session_id: SessionId,
    run_id: RunId,
    parent_run_id: RunId,
    agent_id: AgentId,
    account: ProviderAccountId,
    provider_child: ProviderChildStart,
}

impl HelperQueue {
    fn append(
        &self,
        node_write: ProviderChildNodeWrite,
        started_at: &WireInstant,
    ) -> Result<LiveAppend, RunEngineError> {
        let queued = AgentRunQueuedPayload::SessionAgent(RunQueuedSessionAgentPayload {
            session_id: self.session_id,
            run_id: self.run_id,
            run_version: SafeInt::ZERO,
            new_state: AgentRunQueuedNewState::Value,
            agent_id: self.agent_id,
            resolved_agent: None,
            provider_child: Some(Box::new(self.provider_child.clone())),
            parent_run_id: Some(self.parent_run_id),
            reached_by: Some(ChildRunProvenance::ProviderSubagent),
            effective_run_config: None,
            admitted_model_family: None,
            admitted_provider_account_id: self.account.clone(),
        });
        Ok(LiveAppend {
            statements: vec![
                insert_queued_run_statement(&queued),
                provider_child_node_statement(
                    self.session_id,
                    self.run_id,
                    &self.provider_child,
                    started_at,
                    node_write,
                ),
            ],
            draft: SessionEventDraft::of_session(
                self.session_id,
                &SessionEvent::AgentRunQueued(queued),
            )?,
            preceding_events: Vec::new(),
            occurred_at: Some(started_at.clone()),
        })
    }
}

#[cfg(test)]
mod tests;
