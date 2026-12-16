//! Comparison of a resumed conversation with its local history and settlement of any disagreement.

pub mod history;
mod outcome;
pub mod resolve;

use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;

use sidekicks_approval::service::ApprovalService;
use sidekicks_contracts::daemon::recovery::DaemonRecoveryHaltedRun;
use sidekicks_contracts::event::session::{SessionEvent, SessionEventReadError};
use sidekicks_contracts::provider::driver::recovery::RecoveryCondition;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::run::control::AgentRunRecoveryRequestedPayload;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::state::RunState;
use sidekicks_contracts::session::event_cursor::START_OF_LOG_POSITION;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_provider::driver::contract::ProviderDriver;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::record_reading::{ReadRecordParams, StepEffect};
use sidekicks_provider::driver::run_control::InterruptRunRequest;
use sidekicks_provider::driver::session_control::ProviderTurnAnswer;
use sidekicks_provider::run::state_entry::RunStateEntry;
use sidekicks_session::checkpoints::command_windows::CommandWindows;
use sidekicks_session::run::agent::{RunAgentReadError, RunAgentReader};
use sidekicks_session::run::conversation_anchors::{
    ConversationAnchorsReadError, read_conversation_anchors,
};
use sidekicks_session::run::engine::RunEngine;
use sidekicks_session::run::engine::errors::RunEngineError;
use sidekicks_session::run::read::{LiveRun, RunStateReader, read_run_provider};
use sidekicks_session::run::state_change::{RunStateChange, RunWriteCompanions};
use sidekicks_std::keyed_lock::KeyedLock;
use sidekicks_store::database::connection::read_pool::{
    DatabaseReadError, DatabaseReadPool, ReadLength,
};
use sidekicks_store::events::session::appender::{
    SessionEventAppendError, SessionEventAppender, SessionEventDraft, SessionEventDraftError,
    SessionEventLinkage,
};
use sidekicks_store::events::session::read::SessionLogReadError;

use crate::status::RecoveryStatusTracker;
use outcome::Outcome;

/// The shared reader and writer of a resumed run's recovery question.
pub struct RecoveryDecisions {
    pub(crate) reads: Arc<DatabaseReadPool>,
    pub(crate) engine: Arc<RunEngine>,
    appender: Arc<SessionEventAppender>,
    status: Arc<RecoveryStatusTracker>,
    runs: KeyedLock<RunId>,
    windows: std::sync::Weak<CommandWindows>,
    approvals: std::sync::Weak<ApprovalService>,
}

/// Why the conversation could not be compared or the answer could not be committed.
#[derive(Debug, thiserror::Error)]
pub enum RecoveryDecisionError {
    /// The read pool could not run the read.
    #[error(transparent)]
    Pool(#[from] DatabaseReadError),
    /// A stored run could not be read.
    #[error(transparent)]
    Database(#[from] rusqlite::Error),
    /// One of the run's recorded anchors could not be read.
    #[error(transparent)]
    Anchors(#[from] ConversationAnchorsReadError),
    /// The session log could not be read.
    #[error(transparent)]
    Log(#[from] SessionLogReadError),
    /// The run's agent could not be read.
    #[error(transparent)]
    Agent(#[from] RunAgentReadError),
    /// The stored question could not be read.
    #[error(transparent)]
    Event(#[from] SessionEventReadError),
    /// A provider record could not be read or its running turn could not be stopped.
    #[error(transparent)]
    Driver(#[from] DriverError),
    /// The provider is no longer registered.
    #[error(transparent)]
    Provider(Box<sidekicks_ipc::domain_error::DomainError>),
    /// A recovered row could not be drafted.
    #[error(transparent)]
    Draft(#[from] SessionEventDraftError),
    /// A recovered row could not be appended.
    #[error(transparent)]
    Append(#[from] SessionEventAppendError),
    /// A run move could not be recorded.
    #[error(transparent)]
    Run(#[from] RunEngineError),
    /// The pending approval cards could not be canceled in the halt.
    #[error(transparent)]
    Approvals(Box<sidekicks_approval::service::ApprovalServiceError>),
    /// The run is unknown.
    #[error("the run does not exist")]
    NotFound,
    /// The run is no longer waiting for this answer.
    #[error("the run is not waiting for this recovery choice")]
    Stale,
}

struct OpenQuestion {
    sequence: i64,
    id: String,
    payload: AgentRunRecoveryRequestedPayload,
}

impl RecoveryDecisions {
    /// Shares the session's engine, event writer and recovery status between resume and answer.
    pub fn new(
        reads: Arc<DatabaseReadPool>,
        engine: Arc<RunEngine>,
        appender: Arc<SessionEventAppender>,
        status: Arc<RecoveryStatusTracker>,
        windows: std::sync::Weak<CommandWindows>,
        approvals: std::sync::Weak<ApprovalService>,
    ) -> Self {
        Self {
            reads,
            engine,
            appender,
            status,
            runs: KeyedLock::new(),
            windows,
            approvals,
        }
    }

    async fn open_question(
        &self,
        session_id: SessionId,
        run_id: RunId,
    ) -> Result<Option<OpenQuestion>, RecoveryDecisionError> {
        let status = Arc::clone(&self.status);
        self.reads
            .read(ReadLength::Short, move |reader| {
                let questions = history::open_questions(
                    reader,
                    |id| status.read_damaged_from_sequence(id),
                    &session_id,
                    START_OF_LOG_POSITION,
                    None,
                    -1,
                )?;
                for event in questions {
                    if let SessionEvent::AgentRunRecoveryRequested(payload) =
                        SessionEvent::from_envelope(&event)?
                        && payload.run_id == run_id
                    {
                        return Ok(Some(OpenQuestion {
                            sequence: i64::from(event.sequence),
                            id: event.id.as_str().to_owned(),
                            payload,
                        }));
                    }
                }
                Ok(None)
            })
            .await
    }

    // A session can have several lead runs over one conversation. A child has its own record,
    // even when its parent's runtime binding carried it.
    async fn record_params(
        &self,
        live: &LiveRun,
    ) -> Result<Option<(ProviderId, ReadRecordParams)>, RecoveryDecisionError> {
        let session_id = live.run.session_id;
        let run_id = live.run_id;
        let is_lead = live.is_lead();
        let status = Arc::clone(&self.status);
        self.reads
            .read(ReadLength::Long, move |reader| {
                let Some(bound) = read_run_provider(reader, &run_id)? else {
                    return Ok(None);
                };
                let runs = RunStateReader::new(reader);
                let Some(resumed) = runs
                    .list_live_run_resumes(&session_id)?
                    .into_iter()
                    .find(|run| run.run_id == run_id && !run.is_stopping)
                else {
                    return Ok(None);
                };
                let mut anchors = read_conversation_anchors(
                    reader,
                    |id| status.read_damaged_from_sequence(id),
                    &session_id,
                )?;
                let mut belongs = HashMap::from([(run_id, true)]);
                for anchor in &anchors {
                    if let std::collections::hash_map::Entry::Vacant(entry) =
                        belongs.entry(anchor.run_id)
                    {
                        entry.insert(
                            is_lead
                                && runs
                                    .read_run_parentage(&anchor.run_id)?
                                    .is_some_and(|run| run.parent_run_id.is_none())
                                && read_run_provider(reader, &anchor.run_id)?
                                    .is_some_and(|other| other.provider == bound.provider),
                        );
                    }
                }
                anchors.retain(|anchor| belongs[&anchor.run_id]);
                let agent_id = match RunAgentReader::new(reader).read_agent(&session_id, &run_id) {
                    Ok(agent) => agent,
                    // A run without a queued agent or any conversation entries holds no record yet.
                    Err(RunAgentReadError::NoRunAgent { .. }) if anchors.is_empty() => {
                        return Ok(None);
                    }
                    Err(error) => return Err(error.into()),
                };
                Ok(Some((
                    bound.provider,
                    ReadRecordParams {
                        session_id,
                        run_id,
                        agent_id,
                        binding_id: bound.binding_id,
                        subagent_id: resumed.subagent_id,
                        anchors: anchors.into(),
                    },
                )))
            })
            .await
    }

    async fn compare(
        &self,
        driver: &dyn ProviderDriver,
        params: &ReadRecordParams,
    ) -> Result<Outcome, RecoveryDecisionError> {
        let mut reading = driver.read_record_after(params.clone()).await?;
        if reading
            .provider_steps
            .iter()
            .any(|step| step.effect == StepEffect::ReadOnlyCommand)
        {
            let unchanged = match self.windows.upgrade() {
                Some(windows) => windows.unchanged_since_capture(params.session_id).await,
                None => false,
            };
            for step in &mut reading.provider_steps {
                if step.effect == StepEffect::ReadOnlyCommand {
                    step.effect = if unchanged {
                        StepEffect::ReadOnly
                    } else {
                        StepEffect::Changes
                    };
                }
            }
        }
        Ok(Outcome::compare(&params.anchors, reading))
    }

    /// A deferred resume leaves an earlier question and its waiting run exactly where they were.
    pub(crate) async fn refresh_halt(&self, live: &LiveRun) -> Result<bool, RecoveryDecisionError> {
        if live.run.state != RunState::WaitingForInput {
            return Ok(false);
        }
        let _hold = self.runs.acquire(live.run_id).await;
        if self
            .open_question(live.run.session_id, live.run_id)
            .await?
            .is_none()
        {
            return Ok(false);
        }
        self.mark_halted(&live.run.session_id, live.run_id);
        Ok(true)
    }

    fn mark_halted(&self, session_id: &SessionId, run_id: RunId) {
        self.status.mark_run_halted(
            session_id,
            DaemonRecoveryHaltedRun {
                run_id,
                recovery_condition: RecoveryCondition::RecoveryNeeded,
                failure_category: None,
            },
        );
    }

    // A compare and an answer of the same run must see each other's writes. The lock is per
    // run, so one provider's record read cannot hold up an unrelated session.
    pub(crate) async fn reconcile(
        &self,
        driver: &dyn ProviderDriver,
        live: &LiveRun,
        turn: &ProviderTurnAnswer,
        written_item_ids: &mut BTreeSet<String>,
    ) -> Result<bool, RecoveryDecisionError> {
        let run_id = live.run_id;
        let session_id = live.run.session_id;
        let _hold = self.runs.acquire(run_id).await;
        let Some((provider, params)) = self.record_params(live).await? else {
            return Ok(false);
        };
        let open = self.open_question(session_id, run_id).await?;
        let mut outcome = self.compare(driver, &params).await?;
        let same_question = open.as_ref().is_some_and(|open| {
            outcome
                .question
                .as_ref()
                .is_none_or(|question| *question == open.payload.question)
        });
        let halt = same_question || outcome.question.is_some();
        if halt && *turn == ProviderTurnAnswer::StillRunning {
            driver
                .interrupt_run(InterruptRunRequest {
                    run_id,
                    reason: None,
                })
                .await?;
        }
        let mut write = if halt && !same_question {
            let mut write = self
                .engine
                .recovery_wait_write(run_id, *turn == ProviderTurnAnswer::StillRunning)
                .await?;
            let approvals = self
                .reads
                .read(ReadLength::Short, move |reader| {
                    sidekicks_approval::service::cancel::pending_run_cancellations(reader, run_id)
                })
                .await
                .map_err(|error| RecoveryDecisionError::Approvals(Box::new(error)))?;
            for (statement, event) in approvals {
                write.statements.push(statement);
                write.preceding_events.push(event);
            }
            write
        } else {
            RunWriteCompanions::default()
        };
        if !same_question {
            written_item_ids.extend(
                outcome
                    .read_only
                    .iter()
                    .map(|step| step.provider_id.clone()),
            );
            outcome.append_rows(&params, &provider, &mut write)?;
            if let Some(question) = outcome.question {
                write.preceding_events.push(SessionEventDraft::of_session(
                    session_id,
                    &SessionEvent::AgentRunRecoveryRequested(AgentRunRecoveryRequestedPayload {
                        session_id,
                        run_id,
                        provider,
                        question,
                    }),
                )?);
            }
        }
        if halt && live.run.state != RunState::WaitingForInput {
            self.engine
                .transition(
                    RunStateChange {
                        expected_state: Some(live.run.state),
                        recovery_condition: Some(RecoveryCondition::RecoveryNeeded),
                        ..RunStateChange::new(run_id, RunStateEntry::WaitingForInput)
                    },
                    write,
                )
                .await?;
        } else if let Some(last) = write.preceding_events.pop() {
            self.appender
                .append(
                    last,
                    SessionEventLinkage {
                        preceding_events: write.preceding_events,
                        transactional_prelude: write.statements,
                        ..SessionEventLinkage::default()
                    },
                )
                .await?;
        }
        if halt {
            if let Some(approvals) = self.approvals.upgrade() {
                approvals.release_canceled_waits(run_id);
            }
            self.mark_halted(&session_id, run_id);
        }
        Ok(halt)
    }
}
