//! One answer, serialized against another resume or answer and guarded in the write itself.

use std::borrow::Cow;
use std::sync::Arc;

use rusqlite::OptionalExtension as _;
use sidekicks_contracts::event::registry::SessionEventType;
use sidekicks_contracts::event::session::SessionEvent;
use sidekicks_contracts::run::control::{
    AgentRunControlResponse, AgentRunRecoveryRequestedPayload, AgentRunRecoveryResolvedPayload,
    RunRecoveryChoice, RunRecoveryQuestion,
};
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::state::RunState;
use sidekicks_contracts::wire::id::ClientUuid;
use sidekicks_provider::driver::registry::ProviderRegistry;
use sidekicks_provider::driver::session_control::ProviderTurnAnswer;
use sidekicks_session::run::engine::undo::{RollbackCheckError, RollbackCompanions};
use sidekicks_session::run::read::{LiveRun, RunStateReader, read_run_through, safe_run_version};
use sidekicks_session::run::state_change::RunWriteCompanions;
use sidekicks_std::keyed_lock::KeyHold;
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::database::statement::{StatementBindings, WriteStatement, run_statement};
use sidekicks_store::database::stored_column::{closed_word, text_column};
use sidekicks_store::events::session::appender::{SessionEventDraft, SessionEventLinkage};

use super::history::RECOVERY_EVENT_TYPES;
use super::{OpenQuestion, RecoveryDecisionError, RecoveryDecisions};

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

    /// The same undo key on every retry of this question, including across daemon restarts.
    pub fn undo_key(&self) -> ClientUuid {
        ClientUuid::new(self.question.id.clone()).expect("the session appender mints UUIDs")
    }

    // The run may have been interrupted by the undo before the cut. It is the unanswered event,
    // not the run version, that must still be current in the rollback's transaction.
    fn settlement(&self) -> Result<RunWriteCompanions, RecoveryDecisionError> {
        let session_id = self.question.payload.session_id;
        let run_id = self.question.payload.run_id;
        let mut write = RunWriteCompanions::default();
        write.statements.push(WriteStatement {
            sql: Cow::Borrowed(
                "SELECT 1 FROM session_events AS question
                 WHERE question.session_id = ? AND question.run_id = ? AND question.sequence = ?
                   AND question.id = ? AND question.type = ? AND NOT EXISTS (
                     SELECT 1 FROM session_events AS later
                      WHERE later.run_id = question.run_id AND later.sequence > question.sequence
                        AND later.type IN (question.type, ?))",
            ),
            bindings: StatementBindings::Positional(vec![
                session_id.text().as_str().to_owned().into(),
                run_id.text().as_str().to_owned().into(),
                self.question.sequence.into(),
                self.question.id.clone().into(),
                RECOVERY_EVENT_TYPES[0].to_owned().into(),
                RECOVERY_EVENT_TYPES[1].to_owned().into(),
            ]),
            expected_row_count: Some(1),
        });
        write.preceding_events.push(SessionEventDraft::of_session(
            session_id,
            &SessionEvent::AgentRunRecoveryResolved(AgentRunRecoveryResolvedPayload {
                session_id,
                run_id,
                choice: self.choice,
            }),
        )?);
        Ok(write)
    }

    /// The settlement and its preflight check for the provider's own cut.
    pub fn rollback(&self) -> Result<RollbackCompanions, RecoveryDecisionError> {
        let write = self.settlement()?;
        let guard = write.statements[0].clone();
        Ok(RollbackCompanions {
            write,
            check: Arc::new(move |reader| {
                if run_statement(reader, &guard)?.row_count == 1 {
                    Ok(())
                } else {
                    Err(RollbackCheckError::CompanionRefused { companion_index: 0 })
                }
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
        let Some(live) = &self.live else {
            return Ok(());
        };
        let hand_over = self.choice == RunRecoveryChoice::HandOver;
        let mut write = self.settlement()?;
        if hand_over {
            // Only the guard rides the interrupt. A refused send must not close the question.
            write.preceding_events.clear();
        }
        let session_id = self.question.payload.session_id;
        if self.choice == RunRecoveryChoice::KeepProvider {
            let (provider, params, prefix) = self
                .service
                .record_params(live, Some(&self.question))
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

    /// Records the hand-over once the new conversation has accepted its brief.
    pub async fn hand_over_sent(&self) -> Result<(), RecoveryDecisionError> {
        let mut write = self.settlement()?;
        let event = write
            .preceding_events
            .pop()
            .expect("the settlement carries its answer");
        self.service
            .appender
            .append(
                event,
                SessionEventLinkage {
                    transactional_prelude: write.statements,
                    ..SessionEventLinkage::default()
                },
            )
            .await?;
        self.service.status.mark_run_settled(
            &self.question.payload.session_id,
            &self.question.payload.run_id,
        );
        Ok(())
    }

    /// Release recovery only when the cut's transaction settled this question.
    pub fn undo_committed(self) {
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
