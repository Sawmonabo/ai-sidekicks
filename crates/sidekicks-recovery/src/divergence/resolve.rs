//! One answer, serialized against another resume or answer and guarded in the write itself.

use std::sync::Arc;

use rusqlite::OptionalExtension as _;
use sidekicks_contracts::event::registry::SessionEventType;
use sidekicks_contracts::event::session::SessionEvent;
use sidekicks_contracts::run::control::{
    AgentRunControlResponse, AgentRunRecoveryRequestedPayload, RunRecoveryChoice,
    RunRecoveryQuestion,
};
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::state::RunState;
use sidekicks_contracts::session::restore::SessionRestoreRequest;
use sidekicks_contracts::wire::id::ClientUuid;
use sidekicks_provider::driver::registry::ProviderRegistry;
use sidekicks_provider::driver::session_control::ProviderTurnAnswer;
use sidekicks_session::checkpoints::store::restores::RestoreIdentity;
use sidekicks_session::queue_store::current_interrupted_lead_run_statement;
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
                RestoreIdentity::recovery_request(reader, run.session_id, &question_id)?
                    .ok_or(RecoveryDecisionError::Stale)
            })
            .await?;
        Ok((hold, request))
    }

    /// Reads the run before its question, refusing a stale or unrelated answer before a driver call.
    pub async fn answer(
        &self,
        run_id: RunId,
        question_id: &ClientUuid,
        choice: RunRecoveryChoice,
        revision: Option<&str>,
    ) -> Result<RunRecoveryAnswer<'_>, RecoveryDecisionError> {
        let hold = self.runs.acquire(run_id).await;
        let returning = revision.is_some();
        let (session_id, live, was_paused) = self
            .reads
            .read(ReadLength::Short, move |reader| {
                let runs = RunStateReader::new(reader);
                let run = runs
                    .read_run(&run_id)?
                    .ok_or(RecoveryDecisionError::NotFound)?;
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
                    _ => return Err(RecoveryDecisionError::Stale),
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
                ))
            })
            .await?;
        let question = self
            .open_question(session_id, run_id)
            .await?
            .filter(|question| question.id == question_id.as_str())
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
            sequence: self.question.sequence,
            id: ClientUuid::new(self.question.id.clone())
                .expect("the session appender mints UUIDs"),
        }
    }

    fn settlement(&self) -> Result<RunWriteCompanions, RecoveryDecisionError> {
        let request = self.request();
        let mut write = RunWriteCompanions::default();
        write.statements.push(request.guard());
        write.preceding_events.push(request.resolved(self.choice)?);
        Ok(write)
    }

    /// The settlement and its preflight check for the provider's own cut.
    pub fn rollback(&self) -> Result<RollbackCompanions, RecoveryDecisionError> {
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
    pub async fn settle(&self, providers: &ProviderRegistry) -> Result<(), RecoveryDecisionError> {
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
        let comparison = if hand_over || self.choice == RunRecoveryChoice::KeepProvider {
            let run = match &self.live {
                Some(live) => ComparedRun::Live(live),
                None if hand_over => ComparedRun::InterruptedLead(&self.question),
                None => return Err(RecoveryDecisionError::Stale),
            };
            let LocalRecord {
                provider,
                params,
                prefix,
                guard,
            } = self
                .service
                .record_params(run, Some(&self.question))
                .await?
                .ok_or(RecoveryDecisionError::Stale)?;
            let driver = providers
                .lookup(&provider)
                .map_err(|error| RecoveryDecisionError::Provider(Box::new(error)))?;
            let outcome = self
                .service
                .compare(driver.as_ref(), &params, Some(&self.question), prefix)
                .await?;
            if outcome.question.as_ref() != Some(&self.question.payload.question) {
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
            && !hand_over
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
