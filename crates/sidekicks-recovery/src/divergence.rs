//! Comparison of a resumed conversation with its local history and settlement of any disagreement.

pub mod history;
mod outcome;
pub mod resolve;
mod terminal;

use std::borrow::Cow;
use std::collections::HashSet;
use std::sync::Arc;

use sidekicks_approval::service::ApprovalService;
use sidekicks_contracts::daemon::recovery::DaemonRecoveryHaltedRun;
use sidekicks_contracts::event::session::{SessionEvent, SessionEventReadError};
use sidekicks_contracts::event::version::EVENT_FIELD_MAX_LEN;
use sidekicks_contracts::provider::driver::recovery::RecoveryCondition;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::provider::tool_call::ToolCallId;
use sidekicks_contracts::run::control::{AgentRunRecoveryRequestedPayload, RunRecoveryQuestion};
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::state::RunState;
use sidekicks_contracts::session::event_cursor::START_OF_LOG_POSITION;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_provider::driver::contract::ProviderDriver;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::record_reading::{
    ReadRecordParams, RecordAnchor, RecordReading, ReorderItemId, StepEffect, WrittenItems,
};
use sidekicks_provider::driver::session_control::{
    ProviderTurnAnswer, ResumedBinding, ResumedRunHalt,
};
use sidekicks_provider::run::state_entry::RunStateEntry;
use sidekicks_provider::runtime_binding::store::{RuntimeBinding, read_binding};
use sidekicks_session::checkpoints::command_windows::CommandWindows;
use sidekicks_session::run::agent::{RunAgentReadError, RunAgentReader};
use sidekicks_session::run::conversation_anchors::{
    ConversationAnchorsReadError, ConversationRuns, RecoveryPrefix, read_conversation_anchors,
};
use sidekicks_session::run::engine::RunEngine;
use sidekicks_session::run::engine::errors::RunEngineError;
use sidekicks_session::run::read::{LiveRun, RunStateReader, read_run_provider};
use sidekicks_session::run::state_change::{RunStateChange, RunWriteCompanions};
use sidekicks_std::keyed_lock::KeyedLock;
use sidekicks_store::database::connection::read_pool::{
    DatabaseReadError, DatabaseReadPool, ReadLength,
};
use sidekicks_store::database::statement::{StatementBindings, WriteStatement};
use sidekicks_store::events::session::appender::{
    SessionEventAppendError, SessionEventAppender, SessionEventDraft, SessionEventDraftError,
    SessionEventLinkage,
};
use sidekicks_store::events::session::read::{SessionEventReads, SessionLogReadError};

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

enum ComparedRun<'a> {
    Live(&'a LiveRun),
    InterruptedLead(&'a OpenQuestion),
}

struct LocalRecord {
    provider: ProviderId,
    params: ReadRecordParams,
    prefix: RecoveryPrefix,
    guard: WriteStatement,
}

// An import can only extend the same head under the same recorded conversation.
fn record_guard(session: SessionId, leg: &RuntimeBinding, head: i64) -> WriteStatement {
    WriteStatement {
        sql: Cow::Borrowed(
            "SELECT 1 FROM runtime_bindings
              WHERE id = ? AND updated_at = ? AND resume_handle IS ?
                AND (SELECT MAX(sequence) FROM session_events WHERE session_id = ?) = ?",
        ),
        bindings: StatementBindings::Positional(vec![
            leg.id.as_str().to_owned().into(),
            leg.updated_at.clone().into(),
            leg.resume_handle.clone().into(),
            session.text().as_str().to_owned().into(),
            head.into(),
        ]),
        expected_row_count: Some(1),
    }
}

struct OpenQuestion {
    sequence: i64,
    id: String,
    comparison: Option<FreeFormText<EVENT_FIELD_MAX_LEN>>,
    payload: AgentRunRecoveryRequestedPayload,
}

// A recovery write can end in a steps-added notice, a question or a Keep answer.
// Link its imported rows even when it did not need to ask the person anything.
fn link_import<'a>(
    drafts: impl IntoIterator<Item = &'a mut SessionEventDraft>,
    open: Option<&OpenQuestion>,
) {
    let mut drafts = drafts.into_iter().peekable();
    if drafts.peek().is_none() {
        return;
    }
    let comparison = open
        .and_then(|open| open.comparison.clone())
        .unwrap_or_else(|| {
            FreeFormText::new(mint_uuid_v7().to_string()).expect("a minted UUID is an operation id")
        });
    for draft in drafts {
        draft.set_correlation_id(comparison.clone());
    }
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
                            comparison: event.correlation_id,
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
        run: ComparedRun<'_>,
        open: Option<&OpenQuestion>,
    ) -> Result<Option<LocalRecord>, RecoveryDecisionError> {
        let (session_id, run_id, is_lead, interrupted) = match run {
            ComparedRun::Live(live) => (live.run.session_id, live.run_id, live.is_lead(), false),
            ComparedRun::InterruptedLead(question) => (
                question.payload.session_id,
                question.payload.run_id,
                true,
                true,
            ),
        };
        let comparison = open.and_then(|open| open.comparison.clone());
        let expected = open.map(|open| open.payload.provider.clone());
        let status = Arc::clone(&self.status);
        self.reads
            .read(ReadLength::Long, move |reader| {
                let snapshot = reader.unchecked_transaction()?;
                let reader = &snapshot;
                let Some(bound) = read_run_provider(reader, &run_id)? else {
                    return Ok(None);
                };
                if expected.is_some_and(|provider| provider != bound.provider) {
                    return Err(RecoveryDecisionError::Stale);
                }
                let runs = RunStateReader::new(reader);
                let subagent_id = if interrupted {
                    if !runs.read_run_parentage(&run_id)?.is_some_and(|row| {
                        row.session_id == session_id
                            && row.state == RunState::Interrupted
                            && row.parent_run_id.is_none()
                    }) {
                        return Err(RecoveryDecisionError::Stale);
                    }
                    None
                } else {
                    let Some(resumed) = runs
                        .list_live_run_resumes(&session_id)?
                        .into_iter()
                        .find(|run| run.run_id == run_id && !run.is_stopping)
                    else {
                        return Ok(None);
                    };
                    resumed.subagent_id
                };
                let leg =
                    read_binding(reader, &bound.binding_id)?.ok_or(RecoveryDecisionError::Stale)?;
                let head =
                    SessionEventReads::new(reader, |id| status.read_damaged_from_sequence(id))
                        .read_head(&session_id)?
                        .ok_or(RecoveryDecisionError::Stale)?;
                let owners = if is_lead {
                    ConversationRuns::lead(reader, session_id, &leg.id, head)?
                } else {
                    ConversationRuns::only(run_id)
                };
                let (anchors, prefix) = read_conversation_anchors(
                    reader,
                    &session_id,
                    head,
                    &owners,
                    comparison.as_ref().map(FreeFormText::as_str),
                )?;
                let agent_id = match RunAgentReader::new(reader).read_agent(&session_id, &run_id) {
                    Ok(agent) => agent,
                    // A run without a queued agent or any conversation entries holds no record yet.
                    Err(RunAgentReadError::NoRunAgent { .. }) if anchors.is_empty() => {
                        return Ok(None);
                    }
                    Err(error) => return Err(error.into()),
                };
                Ok(Some(LocalRecord {
                    provider: bound.provider,
                    params: ReadRecordParams {
                        session_id,
                        run_id,
                        agent_id,
                        binding_id: bound.binding_id,
                        subagent_id,
                        anchors: anchors.into(),
                    },
                    prefix,
                    guard: record_guard(session_id, &leg, head),
                }))
            })
            .await
    }

    async fn compare(
        &self,
        driver: &dyn ProviderDriver,
        params: &ReadRecordParams,
        open: Option<&OpenQuestion>,
        prefix: RecoveryPrefix,
    ) -> Result<Outcome, RecoveryDecisionError> {
        let mut reading = driver.read_record_after(params.clone()).await?;
        // The read starts at the original agreement, even after a restart. A changed
        // prefix cannot be reconciled by deleting matching ids elsewhere in the record.
        if !prefix.take_imported(&mut reading.provider_steps) {
            return Err(RecoveryDecisionError::Stale);
        }
        // Once asked, keep the command in the person's choice. A later capture or a
        // reverted file cannot turn an unanswered question into an automatic import.
        let pending = open.is_some_and(|open| {
            matches!(
                open.payload.question,
                RunRecoveryQuestion::ProviderAhead { .. }
            )
        });
        if !pending
            && reading
                .provider_steps
                .iter()
                .any(|step| matches!(step.effect, StepEffect::ReadOnlyCommand(_)))
            && let Some(windows) = self.windows.upgrade()
        {
            let calls = command_prefix(params, &reading);
            let confirmed = windows
                .unchanged_since_capture(params.session_id, params.run_id, calls)
                .await;
            for step in reading
                .provider_steps
                .iter_mut()
                .filter(|step| matches!(step.effect, StepEffect::ReadOnlyCommand(_)))
                .take(confirmed)
            {
                step.effect = StepEffect::ReadOnly;
            }
        }
        Ok(Outcome::compare(&params.anchors, reading, &prefix))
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
        binding: &ResumedBinding,
        live: &LiveRun,
        turn: &ProviderTurnAnswer,
        written_items: &mut WrittenItems,
    ) -> Result<bool, RecoveryDecisionError> {
        let run_id = live.run_id;
        let session_id = live.run.session_id;
        let _hold = self.runs.acquire(run_id).await;
        let open = self.open_question(session_id, run_id).await?;
        let Some(LocalRecord {
            provider,
            params,
            prefix,
            guard,
        }) = self
            .record_params(ComparedRun::Live(live), open.as_ref())
            .await?
        else {
            return Ok(false);
        };
        let mut outcome = self.compare(driver, &params, open.as_ref(), prefix).await?;
        let same_question = open.as_ref().is_some_and(|open| {
            outcome
                .question
                .as_ref()
                .is_none_or(|question| *question == open.payload.question)
        });
        let halt = same_question || outcome.question.is_some();
        let mut canceled = Vec::new();
        let mut write = if halt {
            let interrupt = *turn == ProviderTurnAnswer::StillRunning;
            // The provider read can span a stop or a new delivery. The recorded leg is
            // still the predecessor until this comparison succeeds. The driver separately
            // checks the new binding and the run's exact turn at dispatch.
            let expected = live.run.clone();
            let leg = params.binding_id.clone();
            if binding.session_id != session_id
                || !self
                    .reads
                    .read(ReadLength::Short, move |reader| {
                        let snapshot = reader.unchecked_transaction()?;
                        Ok::<_, RecoveryDecisionError>(
                            RunStateReader::new(&snapshot).read_run(&run_id)?.as_ref()
                                == Some(&expected)
                                && read_run_provider(&snapshot, &run_id)?
                                    .is_some_and(|bound| bound.binding_id == leg)
                                && !sidekicks_session::run::restart::read_is_run_stopping(
                                    &snapshot, &run_id,
                                )?,
                        )
                    })
                    .await?
            {
                return Err(RecoveryDecisionError::Stale);
            }
            let retained = driver
                .halt_resumed_run(ResumedRunHalt {
                    binding: binding.clone(),
                    recorded_binding: params.binding_id.clone(),
                    run_id,
                    subagent_id: params.subagent_id.clone(),
                    interrupt,
                })
                .await?;
            let mut write = self.engine.recovery_wait_write(run_id, &retained).await?;
            let approvals = self
                .reads
                .read(ReadLength::Short, move |reader| {
                    sidekicks_approval::service::cancel::pending_run_cancellations(
                        reader, run_id, &retained,
                    )
                })
                .await
                .map_err(|error| RecoveryDecisionError::Approvals(Box::new(error)))?;
            for (id, statement, event) in approvals {
                canceled.push(id);
                write.statements.push(statement);
                write.preceding_events.push(event);
            }
            write
        } else {
            RunWriteCompanions::default()
        };
        write.statements.push(guard);
        let mut imported = WrittenItems::new();
        if !same_question {
            for step in &outcome.read_only {
                imported
                    .entry(ReorderItemId::new(run_id, step.provider_id.clone()))
                    .or_default()
                    .extend(step.rows.iter().map(SessionEventDraft::event_type));
            }
            let start = write.preceding_events.len();
            outcome.append_rows(&params, &provider, &mut write)?;
            let mut end = write.preceding_events.len();
            if let Some(question) = outcome.question {
                let provider_ahead = matches!(question, RunRecoveryQuestion::ProviderAhead { .. });
                write.preceding_events.push(SessionEventDraft::of_session(
                    session_id,
                    &SessionEvent::AgentRunRecoveryRequested(AgentRunRecoveryRequestedPayload {
                        session_id,
                        run_id,
                        provider,
                        question,
                    }),
                )?);
                if provider_ahead {
                    // Only a pending provider question reopens the original comparison.
                    end = write.preceding_events.len();
                }
            }
            link_import(&mut write.preceding_events[start..end], open.as_ref());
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
        for (id, rows) in imported {
            written_items.entry(id).or_default().extend(rows);
        }
        if halt {
            if let Some(approvals) = self.approvals.upgrade() {
                for id in canceled {
                    approvals.release_canceled_card_wait(run_id, id);
                }
            }
            self.mark_halted(&session_id, run_id);
        }
        Ok(halt)
    }
}

// Only a leading sequence of reads can be added automatically. The lead's conversation
// can span runs, and a repeated provider id cannot identify one interrupted action.
fn command_prefix(
    params: &ReadRecordParams,
    reading: &RecordReading,
) -> Vec<(ToolCallId, Arc<str>)> {
    let mut calls = Vec::new();
    if let Some(agreed) = &reading.agreed_anchor {
        if agreed.run_id != params.run_id || !params.anchors.contains(agreed) {
            return calls;
        }
    } else if params.subagent_id.is_none() {
        return calls;
    }
    let mut seen: HashSet<_> = params
        .anchors
        .iter()
        .filter_map(|anchor| match &anchor.anchor {
            RecordAnchor::Step { id, .. } if anchor.run_id == params.run_id => Some(id.as_str()),
            _ => None,
        })
        .collect();
    let repeated: HashSet<_> = reading
        .provider_steps
        .iter()
        .map(|step| step.provider_id.as_str())
        .filter(|id| !seen.insert(*id))
        .collect();
    for step in &reading.provider_steps {
        if step.rows.is_empty() {
            break;
        }
        if step.effect == StepEffect::ReadOnly {
            continue;
        }
        let StepEffect::ReadOnlyCommand(line) = &step.effect else {
            break;
        };
        if !step.is_opened_by_daemon_message || repeated.contains(step.provider_id.as_str()) {
            break;
        }
        let Ok(call) = ToolCallId::new(step.provider_id.clone()) else {
            break;
        };
        calls.push((call, Arc::clone(line)));
    }
    calls
}
