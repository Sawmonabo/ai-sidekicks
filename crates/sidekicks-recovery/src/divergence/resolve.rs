//! One answer, serialized against another resume or answer and guarded in the write itself.

use std::sync::Arc;

use rusqlite::OptionalExtension as _;
use sidekicks_contracts::event::registry::SessionEventType;
use sidekicks_contracts::event::session::SessionEvent;
use sidekicks_contracts::provider::tool_call::ToolCallId;
use sidekicks_contracts::run::control::{
    AgentRunControlResponse, AgentRunRecoveryRequestedPayload, RunRecoveryChoice,
    RunRecoveryQuestion,
};
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::state::RunState;
use sidekicks_contracts::session::restore::{SessionRestoreRequest, SnapshotId};
use sidekicks_contracts::transcript::turn_attribution::RUN_START_POSITION;
use sidekicks_contracts::wire::id::ClientUuid;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_provider::driver::contract::ProviderDriver;
use sidekicks_provider::driver::native_helpers::{HelperRewind, HelperRewindResult};
use sidekicks_provider::driver::record_reading::RecordAnchor;
use sidekicks_provider::driver::registry::ProviderRegistry;
use sidekicks_provider::driver::session_control::ProviderTurnAnswer;
use sidekicks_queue::service::undo::order::helper::{HelperRestore, agreement_proof, record_proof};
use sidekicks_session::checkpoints::store::restores::{
    AcceptedRestore, HelperCut, RestoreIdentity,
};
use sidekicks_session::checkpoints::store::{Checkpoint, CheckpointBoundary};
use sidekicks_session::queue_store::current_interrupted_lead_run_statement;
use sidekicks_session::run::conversation_anchors::ConversationRuns;
use sidekicks_session::run::engine::undo::{RollbackCheckError, RollbackCompanions};
use sidekicks_session::run::read::{LiveRun, RunStateReader, read_run_through, safe_run_version};
use sidekicks_session::run::recovery::RecoveryRequest;
use sidekicks_session::run::state_change::RunWriteCompanions;
use sidekicks_std::keyed_lock::KeyHold;
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::database::statement::run_statement;
use sidekicks_store::database::stored_column::{closed_word, text_column};
use sidekicks_store::events::session::appender::{SessionEventDraft, SessionEventLinkage};

use super::{ComparedRun, LocalRecord, OpenQuestion, RecoveryDecisionError, RecoveryDecisions};

/// The open question and its run, held until the provider act and the durable answer finish.
pub struct RunRecoveryAnswer<'a> {
    service: &'a RecoveryDecisions,
    _hold: KeyHold<'a, RunId>,
    live: Option<LiveRun>,
    question: OpenQuestion,
    choice: RunRecoveryChoice,
    was_paused: bool,
}

impl RecoveryDecisions {
    /// Hold a resolved undo against another answer while the undo order authenticates
    /// its original receipt and resumes the remaining files or returns the saved outcome.
    pub async fn recorded_undo(
        &self,
        run_id: RunId,
        question_id: ClientUuid,
    ) -> Result<(KeyHold<'_, RunId>, SessionRestoreRequest), RecoveryDecisionError> {
        let hold = self.runs.acquire(run_id).await;
        let request = self
            .reads
            .read(ReadLength::Short, move |reader| {
                let run = RunStateReader::new(reader)
                    .read_run(&run_id)?
                    .ok_or(RecoveryDecisionError::NotFound)?;
                let belongs = reader
                    .prepare_cached(
                        "SELECT 1 FROM session_events
                          WHERE session_id = ? AND run_id = ? AND id = ? AND type = ?",
                    )?
                    .exists([
                        run.session_id.text().as_str(),
                        run_id.text().as_str(),
                        question_id.as_str(),
                        SessionEventType::AgentRunRecoveryRequested.as_str(),
                    ])?;
                if !belongs {
                    return Err(RecoveryDecisionError::Stale);
                }
                RestoreIdentity::recovery_request(reader, run.session_id, &question_id)?
                    .ok_or(RecoveryDecisionError::Stale)
            })
            .await?;
        Ok((hold, request))
    }

    /// Refuse a stale or unrelated answer before a driver call.
    pub async fn answer(
        &self,
        run_id: RunId,
        question_id: &ClientUuid,
        choice: RunRecoveryChoice,
        revision: Option<&str>,
    ) -> Result<RunRecoveryAnswer<'_>, RecoveryDecisionError> {
        let hold = self.runs.acquire(run_id).await;
        let returning = revision.is_some();
        let (session_id, live, was_paused, child) = self
            .reads
            .read(ReadLength::Short, move |reader| {
                let runs = RunStateReader::new(reader);
                let run = runs
                    .read_run_parentage(&run_id)?
                    .ok_or(RecoveryDecisionError::NotFound)?;
                let child = run.parent_run_id.is_some();
                if child
                    && (returning
                        || choice == RunRecoveryChoice::HandOver
                        || run.state != RunState::WaitingForInput)
                {
                    return Err(RecoveryDecisionError::Stale);
                }
                // Undo and hand-over stop the old run first. A refusal before the durable cut
                // or first send leaves the same question available to retry after that stop.
                let live = match run.state {
                    state if returning && state.is_terminal() => None,
                    RunState::WaitingForInput => Some(
                        runs.list_live_runs(Some(&run.session_id))?
                            .into_iter()
                            .find(|live| live.run_id == run_id && live.run.state == run.state)
                            .ok_or(RecoveryDecisionError::Stale)?,
                    ),
                    RunState::Interrupted
                        if matches!(
                            choice,
                            RunRecoveryChoice::UndoToAgreed | RunRecoveryChoice::HandOver
                        ) =>
                    {
                        if choice == RunRecoveryChoice::UndoToAgreed
                            && run_statement(
                                reader,
                                &current_interrupted_lead_run_statement(&run_id),
                            )?
                            .row_count
                                != 1
                        {
                            return Err(RecoveryDecisionError::Stale);
                        }
                        None
                    }
                    RunState::Queued
                    | RunState::Starting
                    | RunState::Running
                    | RunState::WaitingForApproval
                    | RunState::Pausing
                    | RunState::Paused
                    | RunState::Completed
                    | RunState::Interrupted
                    | RunState::Stopped
                    | RunState::Failed => return Err(RecoveryDecisionError::Stale),
                };
                let previous = reader
                    .prepare_cached(
                        "SELECT json_extract(payload, '$.previousState') FROM session_events
                 WHERE run_id = ? AND type = ? ORDER BY sequence DESC LIMIT 1",
                    )?
                    .query_row(
                        [
                            run_id.text().as_str(),
                            SessionEventType::AgentRunWaitingForInput.as_str(),
                        ],
                        |row| text_column(row, 0, closed_word::<RunState>),
                    )
                    .optional()?;
                Ok::<_, RecoveryDecisionError>((
                    run.session_id,
                    live,
                    matches!(previous, Some(RunState::Paused | RunState::Pausing)),
                    child,
                ))
            })
            .await?;
        let question = self
            .open_question(session_id, run_id)
            .await?
            .filter(|question| {
                question.id == question_id.as_str()
                    && question.payload.subagent_id.is_some() == child
            })
            .ok_or(RecoveryDecisionError::Stale)?;
        if let RunRecoveryQuestion::TerminalChanged {
            revision: expected, ..
        } = &question.payload.question
        {
            if revision != Some(expected.as_str())
                || live.is_some()
                || !matches!(
                    choice,
                    RunRecoveryChoice::ContinueProvider | RunRecoveryChoice::HandOver
                )
            {
                return Err(RecoveryDecisionError::Stale);
            }
        } else if returning
            || !matches!(
                (&question.payload.question, choice),
                (
                    RunRecoveryQuestion::ProviderAhead { .. },
                    RunRecoveryChoice::KeepProvider | RunRecoveryChoice::UndoToAgreed
                ) | (
                    RunRecoveryQuestion::DaemonAhead { .. },
                    RunRecoveryChoice::ContinueProvider | RunRecoveryChoice::HandOver
                )
            )
        {
            return Err(RecoveryDecisionError::Stale);
        }
        Ok(RunRecoveryAnswer {
            service: self,
            _hold: hold,
            live,
            question,
            choice,
            was_paused,
        })
    }
}

impl RunRecoveryAnswer<'_> {
    /// The question against which the choice was checked.
    pub fn question(&self) -> &AgentRunRecoveryRequestedPayload {
        &self.question.payload
    }

    /// Original event identity for an interrupted undo or hand-over.
    pub fn request(&self) -> RecoveryRequest {
        RecoveryRequest {
            session_id: self.question.payload.session_id,
            run_id: self.question.payload.run_id,
            sequence: i64::from(self.question.sequence),
            id: ClientUuid::new(self.question.id.clone())
                .expect("the session appender mints UUIDs"),
        }
    }

    async fn comparison_record(
        &self,
        providers: &ProviderRegistry,
        run: ComparedRun<'_>,
    ) -> Result<(Arc<dyn ProviderDriver>, LocalRecord), RecoveryDecisionError> {
        let driver = providers
            .lookup(&self.question.payload.provider)
            .map_err(|error| RecoveryDecisionError::Provider(Box::new(error)))?;
        let record = self
            .service
            .record_params(driver.as_ref(), run, Some(&self.question))
            .await?
            .ok_or(RecoveryDecisionError::Stale)?;
        Ok((driver, record))
    }

    fn settlement(&self) -> Result<RunWriteCompanions, RecoveryDecisionError> {
        let request = self.request();
        let mut write = RunWriteCompanions::default();
        write.statements.push(request.guard());
        write.preceding_events.push(request.resolved(self.choice)?);
        Ok(write)
    }

    /// A native child never owns a lead prompt. Repeat the comparison and bind the
    /// reviewed tool calls to the exact native turn, even with no queued opener.
    pub async fn helper_restore(
        &self,
        providers: &ProviderRegistry,
    ) -> Result<Option<Box<HelperRestore>>, RecoveryDecisionError> {
        if self.question.payload.subagent_id.is_none() {
            return Ok(None);
        }
        let live = self
            .live
            .as_ref()
            .filter(|live| !live.is_lead())
            .ok_or(RecoveryDecisionError::Stale)?;
        if self.choice != RunRecoveryChoice::UndoToAgreed
            || self.question.payload.undo_unavailable.is_some()
        {
            return Err(RecoveryDecisionError::Stale);
        }
        let (driver, record) = self
            .comparison_record(providers, ComparedRun::Live(live))
            .await?;
        let LocalRecord {
            provider,
            params,
            helper,
            prefix,
            guard,
        } = record;
        let mut target = helper.ok_or(RecoveryDecisionError::Stale)?;
        let reading = driver.read_record_after(params.clone()).await?;
        let agreement =
            agreement_proof(&params, &target, &reading).ok_or(RecoveryDecisionError::Stale)?;
        let proof = record_proof(&params, &target, &reading).ok_or(RecoveryDecisionError::Stale)?;
        let outcome = self
            .service
            .compare_reading(reading, &params, Some(&self.question), prefix)
            .await?;
        if outcome.question.as_ref() != Some(&self.question.payload.question)
            || !outcome.read_only.is_empty()
        {
            return Err(RecoveryDecisionError::Stale);
        }
        super::bind_turns(&mut target, &outcome);
        match driver.rewind_helper(target.clone(), false).await? {
            HelperRewindResult::Available(history) => target.history = Some(history),
            HelperRewindResult::Unavailable(reason) => {
                return Err(RecoveryDecisionError::HelperUnavailable(reason));
            }
            HelperRewindResult::Applied => return Err(RecoveryDecisionError::Stale),
        }
        let mut seen = std::collections::HashSet::new();
        for anchor in params.anchors.iter() {
            if let RecordAnchor::Step { id, .. } | RecordAnchor::Tool { id, .. } = &anchor.anchor {
                seen.insert(id.as_str());
            }
        }
        let mut repeated = std::collections::HashSet::new();
        let mut calls = Vec::new();
        for step in &outcome.surplus {
            if !seen.insert(step.item.provider_id.as_str()) {
                repeated.insert(step.item.provider_id.as_str());
            }
            if step
                .rows
                .iter()
                .any(|row| row.event_type() == SessionEventType::AgentToolCallInvoked)
                && let Ok(id) = ToolCallId::new(step.item.provider_id.clone())
            {
                calls.push(id);
            }
        }
        calls.retain(|id| !repeated.contains(id.as_str()));
        let request = self.request();
        let point = Checkpoint {
            boundary: CheckpointBoundary::Helper { calls },
            checkpoint_id: SnapshotId::new(request.id.as_str().to_owned())
                .expect("the question id names the snapshot"),
            session_id: request.session_id,
            run_id: request.run_id,
            message_sequence: self.question.sequence,
            turn_number: SafeInt::new(1).expect("the first position"),
            turn: RUN_START_POSITION,
        };
        let mut write = self.settlement()?;
        write.statements.push(guard);
        super::outcome::append_unseen(params.session_id, &provider, &outcome.unseen, &mut write)?;
        Ok(Some(Box::new(HelperRestore {
            live: live.clone(),
            provider,
            params,
            cut: HelperCut {
                point,
                proof,
                target,
                agreement,
            },
            write,
        })))
    }

    async fn verified_owner(
        &self,
        helper: Option<HelperRewind>,
        cut: &HelperCut,
    ) -> Result<HelperRewind, RecoveryDecisionError> {
        let mut owner = helper.ok_or(RecoveryDecisionError::Stale)?;
        owner.history.clone_from(&cut.target.history);
        owner.turns.clone_from(&cut.target.turns);
        // A restart mints a new binding after the resume comparison.
        // Reconcile only on its proven successor, never a new conversation.
        let mut expected = cut.target.clone();
        if owner.binding_id != expected.binding_id {
            let current = owner.binding_id.clone();
            let prior = expected.binding_id.clone();
            let same = self
                .service
                .reads
                .read(ReadLength::Short, move |reader| {
                    Ok::<_, RecoveryDecisionError>(ConversationRuns::same_origin(
                        reader, &current, &prior,
                    )?)
                })
                .await?;
            if !same {
                return Err(RecoveryDecisionError::Stale);
            }
            expected.binding_id.clone_from(&owner.binding_id);
        }
        if owner != expected {
            return Err(RecoveryDecisionError::Stale);
        }
        Ok(owner)
    }

    /// Reconcile an accepted dispatch without sending a second cut. The
    /// native history and the comparison against this run must both agree.
    pub async fn confirm_helper(
        &self,
        providers: &ProviderRegistry,
        grant: &AcceptedRestore,
    ) -> Result<(), RecoveryDecisionError> {
        let cut = grant.helper.as_ref().ok_or(RecoveryDecisionError::Stale)?;
        let request = self.request();
        let live = self
            .live
            .as_ref()
            .filter(|live| !live.is_lead())
            .ok_or(RecoveryDecisionError::Stale)?;
        if self.choice != RunRecoveryChoice::UndoToAgreed
            || !cut.point.is_helper()
            || cut.point.session_id != request.session_id
            || cut.point.run_id != request.run_id
            || i64::from(cut.point.message_sequence) != request.sequence
            || cut.point.checkpoint_id.as_str() != request.id.as_str()
            || grant.request.client_idempotency_key != request.id
            || grant.request.session_id != request.session_id
            || grant.recovery.as_ref().map(|(run, _)| *run) != Some(request.run_id)
            || cut.target.history.is_none()
            || cut.target.turns.is_empty()
        {
            return Err(RecoveryDecisionError::Stale);
        }
        let (driver, record) = self
            .comparison_record(providers, ComparedRun::Live(live))
            .await?;
        let LocalRecord {
            provider,
            params,
            prefix,
            guard,
            helper,
        } = record;
        let owner = self.verified_owner(helper, cut).await?;
        let reading = driver.read_record_after(params.clone()).await?;
        if agreement_proof(&params, &owner, &reading).as_ref() != Some(&cut.agreement) {
            return Err(RecoveryDecisionError::Stale);
        }
        let unchanged = record_proof(&params, &owner, &reading).as_ref() == Some(&cut.proof);
        let outcome = self
            .service
            .compare_reading(reading, &params, Some(&self.question), prefix)
            .await?;
        let identity = grant.identity();
        let mut write = self.settlement()?;
        write.statements.push(guard);
        match driver.rewind_helper(owner, false).await? {
            HelperRewindResult::Applied
                if outcome.surplus.is_empty() && outcome.read_only.is_empty() => {}
            HelperRewindResult::Available(history)
                if unchanged && cut.target.history.as_ref() == Some(&history) =>
            {
                // Even a crash before dispatch has a durable grant. Require a
                // fresh review with a new key once both records prove no change.
                write.statements.push(identity.withdraw_helper(cut));
                let mut replacement = SessionEventDraft::of_session(
                    request.session_id,
                    &SessionEvent::AgentRunRecoveryRequested(self.question.payload.clone()),
                )?;
                super::link_import([&mut replacement], Some(&self.question));
                self.service
                    .appender
                    .append(
                        replacement,
                        SessionEventLinkage {
                            transactional_prelude: write.statements,
                            ..SessionEventLinkage::default()
                        },
                    )
                    .await?;
                return Err(RecoveryDecisionError::HelperUnavailable(
                    "The conversation hasn’t changed. Review Undo again or keep its work.",
                ));
            }
            HelperRewindResult::Available(_)
            | HelperRewindResult::Applied
            | HelperRewindResult::Unavailable(_) => {
                return Err(RecoveryDecisionError::HelperUnavailable(
                    "The Sidekick’s history changed. Keep its work to leave files in place.",
                ));
            }
        }
        write.statements.extend(identity.confirm_helper(cut));
        super::outcome::append_unseen(params.session_id, &provider, &outcome.unseen, &mut write)?;
        let settled = self
            .service
            .engine
            .finalize_resumed_run(
                live,
                RunState::WaitingForInput,
                ProviderTurnAnswer::Gone,
                write,
                None,
            )
            .await?;
        if !settled.is_written {
            return Err(RecoveryDecisionError::Stale);
        }
        self.committed();
        Ok(())
    }

    /// The settlement and its preflight check for the provider's own cut.
    pub fn rollback(&self) -> Result<RollbackCompanions, RecoveryDecisionError> {
        if self.question.payload.subagent_id.is_some() {
            return Err(RecoveryDecisionError::Stale);
        }
        let mut write = self.settlement()?;
        if self.live.is_none() {
            write
                .statements
                .push(current_interrupted_lead_run_statement(
                    &self.question.payload.run_id,
                ));
        }
        let guards = write.statements.clone();
        Ok(RollbackCompanions {
            write,
            check: Arc::new(move |reader| {
                for (companion_index, guard) in guards.iter().enumerate() {
                    if run_statement(reader, guard)?.row_count != 1 {
                        return Err(RollbackCheckError::CompanionRefused { companion_index });
                    }
                }
                Ok(())
            }),
        })
    }

    /// Keeps the provider's rows or continues outside the unseen range. A hand-over first ends
    /// this run, even when it was paused, so the new conversation can take the session's turn.
    pub async fn settle(
        &self,
        providers: &ProviderRegistry,
        pending: Option<&AcceptedRestore>,
    ) -> Result<(), RecoveryDecisionError> {
        if matches!(
            self.question.payload.question,
            RunRecoveryQuestion::TerminalChanged { .. }
        ) {
            return self
                .service
                .resolve_terminal(providers, &self.question, self.choice, self.settlement()?)
                .await;
        }
        let hand_over = self.choice == RunRecoveryChoice::HandOver;
        let mut write = self.settlement()?;
        if hand_over {
            // Only the guard rides the interrupt. A refused send must not close the question.
            write.preceding_events.clear();
        }
        let session_id = self.question.payload.session_id;
        let comparison = if hand_over
            || self.choice == RunRecoveryChoice::KeepProvider
            || self.question.payload.subagent_id.is_some()
        {
            let run = match &self.live {
                Some(live) => ComparedRun::Live(live),
                None if hand_over => ComparedRun::InterruptedLead(&self.question),
                None => return Err(RecoveryDecisionError::Stale),
            };
            let (driver, record) = self.comparison_record(providers, run).await?;
            let LocalRecord {
                provider,
                params,
                prefix,
                guard,
                helper,
            } = record;
            let outcome = self
                .service
                .compare(driver.as_ref(), &params, Some(&self.question), prefix)
                .await?;
            // Keeping the current provider history explicitly abandons any
            // unconfirmed file work, even when its suffix changed meanwhile.
            if let Some(grant) = pending {
                if self.choice != RunRecoveryChoice::KeepProvider
                    || grant.request.client_idempotency_key != self.request().id
                {
                    return Err(RecoveryDecisionError::Stale);
                }
                let cut = grant.helper.as_ref().ok_or(RecoveryDecisionError::Stale)?;
                self.verified_owner(helper, cut).await?;
                write.statements.push(grant.identity().withdraw_helper(cut));
            } else if outcome.question.as_ref() != Some(&self.question.payload.question) {
                return Err(RecoveryDecisionError::Stale);
            }
            write.statements.push(guard);
            Some((provider, params, outcome))
        } else {
            None
        };
        let Some(live) = &self.live else {
            return Ok(());
        };
        if let Some((provider, params, outcome)) = comparison
            && self.choice == RunRecoveryChoice::KeepProvider
        {
            let resolved = write
                .preceding_events
                .pop()
                .expect("the settlement carries its answer");
            super::outcome::append_unseen(
                params.session_id,
                &provider,
                &outcome.unseen,
                &mut write,
            )?;
            // A repeated comparison can reveal a new read-only prefix. Keep the complete
            // answer in provider order, including steps the first comparison did not see.
            write.preceding_events.extend(
                outcome
                    .read_only
                    .into_iter()
                    .chain(outcome.surplus)
                    .flat_map(|step| step.rows),
            );
            write.preceding_events.push(resolved);
            super::link_import(&mut write.preceding_events, Some(&self.question));
            if let Some(missing_turns) = outcome.missing_turns {
                let mut payload = self.question.payload.clone();
                payload.undo_unavailable = None;
                payload.question = RunRecoveryQuestion::DaemonAhead { missing_turns };
                self.service
                    .appender
                    .append(
                        SessionEventDraft::of_session(
                            session_id,
                            &SessionEvent::AgentRunRecoveryRequested(payload),
                        )?,
                        SessionEventLinkage {
                            preceding_events: write.preceding_events,
                            transactional_prelude: write.statements,
                            ..SessionEventLinkage::default()
                        },
                    )
                    .await?;
                return Ok(());
            }
        }
        let before = if self.was_paused && self.choice != RunRecoveryChoice::HandOver {
            RunState::Pausing
        } else {
            RunState::WaitingForInput
        };
        let finalized = self
            .service
            .engine
            .finalize_resumed_run(live, before, ProviderTurnAnswer::Gone, write, None)
            .await?;
        if !finalized.is_written {
            return Err(RecoveryDecisionError::Stale);
        }
        if !hand_over {
            self.service
                .status
                .mark_run_settled(&session_id, &live.run_id);
        }
        Ok(())
    }

    /// Release recovery after the cut or hand-over committed this answer.
    pub fn committed(&self) {
        self.service.status.mark_run_settled(
            &self.question.payload.session_id,
            &self.question.payload.run_id,
        );
    }

    /// Returns the committed version for an answer outside the restore path.
    pub async fn response(self) -> Result<AgentRunControlResponse, RecoveryDecisionError> {
        let run_id = self.question.payload.run_id;
        let run = read_run_through::<RecoveryDecisionError>(&self.service.reads, run_id)
            .await?
            .ok_or(RecoveryDecisionError::NotFound)?;
        Ok(AgentRunControlResponse {
            run_id,
            new_state: run.state,
            run_version: safe_run_version(run.version),
            hold_lost: None,
        })
    }
}
