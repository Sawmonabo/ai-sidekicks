//! Comparison of a resumed conversation with its local history and settlement of any disagreement.

pub mod history;
mod outcome;
mod reasoning;
pub mod resolve;
mod terminal;

use std::borrow::Cow;
use std::collections::HashSet;
use std::error::Error;
use std::sync::Arc;

use sidekicks_approval::service::ApprovalService;
use sidekicks_contracts::daemon::recovery::DaemonRecoveryHaltedRun;
use sidekicks_contracts::event::registry::SessionEventType;
use sidekicks_contracts::event::session::{SessionEvent, SessionEventReadError};
use sidekicks_contracts::event::version::EVENT_FIELD_MAX_LEN;
use sidekicks_contracts::provider::driver::recovery::RecoveryCondition;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::provider::tool_call::ToolCallId;
use sidekicks_contracts::run::control::{AgentRunRecoveryRequestedPayload, RunRecoveryQuestion};
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::state::RunState;
use sidekicks_contracts::run::subagent::SubagentId;
use sidekicks_contracts::session::event_cursor::START_OF_LOG_POSITION;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::id::{ClientUuid, IdError, mint_uuid_v7};
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::wire::text::{FreeFormText, NonEmptyText};
use sidekicks_ipc::redaction::RedactedError;
use sidekicks_provider::driver::contract::ProviderDriver;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::native_helpers::{HelperRewind, HelperRewindResult};
use sidekicks_provider::driver::record_reading::{
    ReadRecordParams, RecordAnchor, RecordReading, StepEffect, WrittenItems,
};
use sidekicks_provider::driver::session_control::{
    ProviderTurnAnswer, ResumedBinding, ResumedRunHalt,
};
use sidekicks_provider::driver::session_messages::conversation_reference;
use sidekicks_provider::run::state_entry::RunStateEntry;
use sidekicks_provider::runtime_binding::store::{RuntimeBinding, read_binding};
use sidekicks_session::agent_tree::reattach::read_helpers_to_reattach;
use sidekicks_session::checkpoints::command_windows::CommandWindows;
use sidekicks_session::checkpoints::store::restores::{AcceptedRestore, RestoreIdentity};
use sidekicks_session::run::agent::{RunAgentReadError, RunAgentReader};
use sidekicks_session::run::conversation_anchors::{
    ConversationAnchorsReadError, ConversationRuns, RecoveryPrefix, RecoveryRead,
    read_conversation_anchors,
};
use sidekicks_session::run::engine::RunEngine;
use sidekicks_session::run::engine::errors::RunEngineError;
use sidekicks_session::run::read::{LiveRun, RunStateReader, read_run_provider};
use sidekicks_session::run::state_change::{RunStateChange, RunWriteCompanions};
use sidekicks_session::run::stored_leg::read_lead_binding_on;
use sidekicks_std::keyed_lock::KeyedLock;
use sidekicks_store::database::connection::read_pool::{
    DatabaseReadError, DatabaseReadPool, ReadLength,
};
use sidekicks_store::database::session_place::read_session_place;
use sidekicks_store::database::statement::{StatementBindings, WriteStatement};
use sidekicks_store::events::session::appender::{
    SessionEventAppendError, SessionEventAppender, SessionEventDraft, SessionEventDraftError,
    SessionEventLinkage,
};
use sidekicks_store::events::session::read::{SessionEventReads, SessionLogReadError};
use sidekicks_workspace::wsl::distribution_place;

use crate::status::RecoveryStatusTracker;
use outcome::Outcome;

/// The shared reader and writer of a resumed run's recovery question.
pub struct RecoveryDecisions {
    /// Reads the session log and recorded provider binding for each comparison.
    pub(crate) reads: Arc<DatabaseReadPool>,
    /// Commits the run transition together with the recovery events.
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
    /// The provider cannot undo just this helper's work.
    #[error("{0}")]
    HelperUnavailable(&'static str),
    /// The current owner of a stored helper could not be established.
    #[error(transparent)]
    Tree(#[from] sidekicks_session::agent_tree::read::AgentTreeReadError),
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
    helper: Option<HelperRewind>,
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

// Only the newest run of one node may reach that helper's native history.
// The recorded lineage also makes a nested helper distinct from a sibling.
fn helper_owner(
    reader: &rusqlite::Connection,
    session_id: SessionId,
    run_id: RunId,
    id: &SubagentId,
    leg: &RuntimeBinding,
) -> Result<HelperRewind, RecoveryDecisionError> {
    let mut tree = read_helpers_to_reattach(reader, session_id, &[run_id])?;
    let own = tree
        .pop()
        .filter(|node| node.was_live && node.run_id == run_id && &node.subagent_id == id)
        .ok_or(RecoveryDecisionError::Stale)?;
    let mut parent = own.parent_subagent_id;
    let mut ancestors = Vec::with_capacity(tree.len());
    for node in tree.into_iter().rev() {
        if parent.as_ref() != Some(&node.subagent_id) {
            return Err(RecoveryDecisionError::Stale);
        }
        ancestors.push(node.subagent_id);
        parent = node.parent_subagent_id;
    }
    let root = leg
        .resume_handle
        .clone()
        .ok_or(RecoveryDecisionError::Stale)?;
    if parent.is_some()
        || id.as_str() == root
        || ancestors
            .iter()
            .any(|ancestor| ancestor == id || ancestor.as_str() == root)
    {
        return Err(RecoveryDecisionError::Stale);
    }
    Ok(HelperRewind {
        session_id,
        run_id,
        account: leg.spawn_config.provider_account_id.clone(),
        root,
        helper: id.clone(),
        ancestors,
        binding_id: leg.id.clone(),
        turns: Vec::new(),
        history: None,
    })
}

// A lead or sibling can advance independently. A new run on this node or
// new evidence on this run invalidates both the comparison and any cut.
fn helper_guard(leg: &RuntimeBinding, target: &HelperRewind, head: i64) -> WriteStatement {
    WriteStatement {
        sql: Cow::Borrowed(
            "SELECT 1 FROM runtime_bindings AS binding JOIN agent_tree_nodes AS node
                ON node.provider_name = binding.provider_name
             WHERE binding.id = ?1 AND binding.updated_at = ?2 AND binding.resume_handle = ?3
               AND node.session_id = ?4 AND node.own_run_id = ?5 AND node.subagent_id = ?6
               AND NOT EXISTS (SELECT 1 FROM session_events WHERE run_id = ?5 AND sequence > ?7)",
        ),
        bindings: StatementBindings::Positional(vec![
            leg.id.as_str().to_owned().into(),
            leg.updated_at.clone().into(),
            target.root.clone().into(),
            target.session_id.text().as_str().to_owned().into(),
            target.run_id.text().as_str().to_owned().into(),
            target.helper.as_str().to_owned().into(),
            head.into(),
        ]),
        expected_row_count: Some(1),
    }
}

fn bind_turns(target: &mut HelperRewind, outcome: &Outcome) {
    if outcome
        .surplus
        .first()
        .is_some_and(|step| step.cut_before_turn.is_some())
    {
        target.turns = outcome
            .surplus
            .iter()
            .filter_map(|step| step.cut_before_turn.clone())
            .collect();
    }
}

struct OpenQuestion {
    sequence: SafeInt<0>,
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
                            sequence: event.sequence,
                            id: event.id.into_string(),
                            comparison: event.correlation_id,
                            payload,
                        }));
                    }
                }
                Ok(None)
            })
            .await
    }

    async fn awaiting_helper(
        &self,
        question: &OpenQuestion,
    ) -> Result<Option<AcceptedRestore>, RecoveryDecisionError> {
        let session = question.payload.session_id;
        let key = ClientUuid::new(question.id.clone())
            .map_err(|IdError::NotUuid| RecoveryDecisionError::Stale)?;
        self.reads
            .read(ReadLength::Short, move |reader| {
                Ok(RestoreIdentity::awaiting_helper(reader, session, &key)?)
            })
            .await
    }

    // A session can have several lead runs over one conversation. A child has its own record,
    // even when its parent's runtime binding carried it.
    async fn record_params(
        &self,
        driver: &dyn ProviderDriver,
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
        let expected = open.map(|open| {
            (
                open.payload.provider.clone(),
                open.payload.subagent_id.clone(),
            )
        });
        let status = Arc::clone(&self.status);
        let Some((mut local, opening)) = self
            .reads
            .read(ReadLength::Long, move |reader| {
                let snapshot = reader.unchecked_transaction()?;
                let reader = &snapshot;
                let Some(bound) = read_run_provider(reader, &run_id)? else {
                    return Ok(None);
                };
                if bound.independent_owner.is_some() {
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
                    if resumed.independent_owner.is_some()
                        || resumed.parent_run_id.is_none() != is_lead
                        || resumed.subagent_id.is_none() != is_lead
                    {
                        return Err(RecoveryDecisionError::Stale);
                    }
                    resumed.subagent_id
                };
                let leg =
                    read_binding(reader, &bound.binding_id)?.ok_or(RecoveryDecisionError::Stale)?;
                if expected.is_some_and(|(provider, helper)| {
                    provider != bound.provider || helper != subagent_id
                }) {
                    return Err(RecoveryDecisionError::Stale);
                }
                let helper = subagent_id
                    .as_ref()
                    .map(|id| helper_owner(reader, session_id, run_id, id, &leg))
                    .transpose()?;
                let head =
                    SessionEventReads::new(reader, |id| status.read_damaged_from_sequence(id))
                        .read_head(&session_id)?
                        .ok_or(RecoveryDecisionError::Stale)?;
                let owners = if let Some(target) = &helper {
                    ConversationRuns::helper(reader, target, head)?
                        .ok_or(RecoveryDecisionError::Stale)?
                } else {
                    ConversationRuns::lead(reader, session_id, &leg.id, head)?
                };
                let (anchors, mut prefix) = read_conversation_anchors(
                    reader,
                    &session_id,
                    head,
                    &owners,
                    Some(RecoveryRead {
                        run_id,
                        comparison: comparison.as_ref().map(FreeFormText::as_str),
                    }),
                )?;
                if !is_lead && !owners.covers_prior_runs(run_id, &anchors) {
                    return Err(RecoveryDecisionError::Stale);
                }
                let agent_id = match RunAgentReader::new(reader).read_agent(&session_id, &run_id) {
                    Ok(agent) => agent,
                    // A run without a queued agent or any conversation entries holds no record yet.
                    Err(RunAgentReadError::NoRunAgent { .. }) if anchors.is_empty() => {
                        return Ok(None);
                    }
                    Err(error) => return Err(error.into()),
                };
                let mut local = LocalRecord {
                    provider: bound.provider,
                    params: ReadRecordParams {
                        session_id,
                        run_id,
                        agent_id,
                        binding_id: bound.binding_id,
                        subagent_id,
                        anchors: anchors.into(),
                        received: Arc::new(std::mem::take(&mut prefix.received)),
                        observed: Arc::new(std::mem::take(&mut prefix.observed)),
                    },
                    prefix,
                    guard: match &helper {
                        Some(target) => helper_guard(&leg, target, head),
                        None => record_guard(session_id, &leg, head),
                    },
                    helper,
                };
                // An input admitted before the first conversation was opened
                // can name only this run's current, independently selected lead leg.
                let opening = if is_lead
                    && leg.run_id == run_id
                    && let Some(messages) = local.prefix.first_openings.remove(&run_id)
                    && read_lead_binding_on(reader, &session_id, head + 1, None, true)?
                        .is_some_and(|source| source.binding.as_ref() == Some(&leg))
                {
                    Some((leg, read_session_place(reader, &session_id)?, messages))
                } else {
                    None
                };
                Ok(Some((local, opening)))
            })
            .await?
        else {
            return Ok(None);
        };
        if let Some((leg, place, messages)) = opening
            && let Some(native) = &leg.resume_handle
            && let Some(home) = driver.conversation_home(&leg)
        {
            let address = conversation_reference(
                &leg.provider_name,
                distribution_place(place.as_ref()),
                &home,
                native,
            );
            let receipts = Arc::get_mut(&mut local.params.received)
                .expect("only the local record holds receipts before comparison");
            for id in messages {
                receipts.addressed.insert((address, id));
            }
        }
        Ok(Some(local))
    }

    async fn compare(
        &self,
        driver: &dyn ProviderDriver,
        params: &ReadRecordParams,
        open: Option<&OpenQuestion>,
        prefix: RecoveryPrefix,
    ) -> Result<Outcome, RecoveryDecisionError> {
        let reading = driver.read_record_after(params.clone()).await?;
        self.compare_reading(reading, params, open, prefix).await
    }

    async fn compare_reading(
        &self,
        mut reading: RecordReading,
        params: &ReadRecordParams,
        open: Option<&OpenQuestion>,
        prefix: RecoveryPrefix,
    ) -> Result<Outcome, RecoveryDecisionError> {
        for step in &mut reading.provider_steps {
            if let Some(prompt) = step.prompt.take() {
                step.rows
                    .push(sidekicks_session::create::import::recorded_prompt(
                        params.session_id,
                        step.item.run_id,
                        prompt,
                    )?);
            }
            for row in &mut step.rows {
                row.mark_historical();
            }
        }
        // Earlier runs of the same native helper must already agree before any
        // provider rows can be attributed to its latest run, kept or removed.
        if params.subagent_id.is_some()
            && params.anchors.iter().any(|anchor| {
                anchor.run_id != params.run_id
                    && reading
                        .agreed_anchor
                        .as_ref()
                        .is_none_or(|agreed| agreed.sequence < anchor.sequence)
            })
        {
            return Err(RecoveryDecisionError::Stale);
        }
        let (mut reading, covered) = self.reconcile_reasoning(reading, params, &prefix).await?;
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
        Ok(Outcome::compare(&params.anchors, reading, &prefix, covered))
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

    /// Compare a resumed run under the same lock as its answer. Return whether the run must
    /// wait for a decision. Fail on stale state or if the comparison or its writes fail.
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
            mut helper,
            guard,
        }) = self
            .record_params(driver, ComparedRun::Live(live), open.as_ref())
            .await?
        else {
            return Ok(false);
        };
        let mut outcome = self.compare(driver, &params, open.as_ref(), prefix).await?;
        let undo_unavailable = if let Some(target) = &mut helper
            && !outcome.surplus.is_empty()
        {
            bind_turns(target, &outcome);
            match driver.rewind_helper(target.clone(), false).await {
                Ok(HelperRewindResult::Unavailable(reason)) => NonEmptyText::new(reason.to_owned()),
                Ok(HelperRewindResult::Available(_)) => None,
                Ok(HelperRewindResult::Applied) => return Err(RecoveryDecisionError::Stale),
                Err(error) => {
                    tracing::warn!(
                        %run_id,
                        error = &RedactedError::new(&error) as &(dyn Error + 'static),
                        "could not check helper revert support during recovery"
                    );
                    None
                }
            }
        } else {
            None
        };
        // Keep the original key through startup. The restore pass after provider
        // reattachment must compare the exact grant before replacing the question.
        let pending = if let Some(question) = open.as_ref().filter(|_| helper.is_some()) {
            self.awaiting_helper(question).await?.is_some()
        } else {
            false
        };
        let same_question = pending
            || open.as_ref().is_some_and(|open| {
                outcome.question.as_ref().is_none_or(|question| {
                    *question == open.payload.question
                        && undo_unavailable == open.payload.undo_unavailable
                })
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
        let mut imported = WrittenItems::default();
        for item in outcome.covered.drain() {
            imported
                .rows
                .entry(item)
                .or_default()
                .insert(SessionEventType::AgentThinkingUpdated);
        }
        // A held echo of the exact item under review would settle it
        // before the person answers. Keep reads it again from native history.
        // Release these keys only after the question or import is durable.
        for step in outcome.read_only.iter().chain(&outcome.surplus) {
            if step.rows.is_empty() {
                continue;
            }
            let written = imported.rows.entry(step.item.clone()).or_default();
            written.extend(step.rows.iter().map(SessionEventDraft::event_type));
            if written.contains(&SessionEventType::AgentToolCallCompleted)
                || written.contains(&SessionEventType::AgentToolCallFailed)
            {
                // A result-only import also proves the opening was on disk.
                written.insert(SessionEventType::AgentToolCallInvoked);
            }
        }
        if !same_question {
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
                        subagent_id: params.subagent_id.clone(),
                        undo_unavailable,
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
        for (key, &owner) in &params.observed.compactions {
            if owner == run_id {
                written_items.prior_compactions.insert((owner, key.clone()));
            }
        }
        for (id, rows) in imported.rows {
            written_items.rows.entry(id).or_default().extend(rows);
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
    let mut seen = HashSet::new();
    let mut repeated = HashSet::new();
    for anchor in params.anchors.iter() {
        if let RecordAnchor::Tool { id, .. } | RecordAnchor::Step { id, .. } = &anchor.anchor
            && anchor.run_id == params.run_id
            && !seen.insert(id.as_str())
        {
            repeated.insert(id.as_str());
        }
    }
    for step in &reading.provider_steps {
        // A result recovered for an agreed invocation still names that
        // single command. A second opening under the id is ambiguous.
        if step.rows.first().is_some_and(|row| {
            matches!(
                row.event_type(),
                SessionEventType::AgentToolCallCompleted | SessionEventType::AgentToolCallFailed
            )
        }) {
            continue;
        }
        if !seen.insert(step.item.provider_id.as_str()) {
            repeated.insert(step.item.provider_id.as_str());
        }
    }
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
        if step.boundary.opening.is_none()
            || step.item.run_id != params.run_id
            || repeated.contains(step.item.provider_id.as_str())
        {
            break;
        }
        let Ok(call) = ToolCallId::new(step.item.provider_id.clone()) else {
            break;
        };
        calls.push((call, Arc::clone(line)));
    }
    calls
}
