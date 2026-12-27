//! The undo's steps as the service takes them, over the run queue, the interventions and the
//! undo's stops.

use std::sync::Arc;

use futures::FutureExt as _;
use futures::future::BoxFuture;
use sidekicks_contracts::event::session::SessionEvent;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::restore::{
    SessionRestoreCompletedPayload, SessionRestoreOutcome, SessionRestoreResend,
    SessionRestoreScope, SessionRestoreStops, SessionRestoreTarget,
};
use sidekicks_contracts::trust_statement::DeviceId;
use sidekicks_contracts::wire::id::ClientUuid;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::wire::text::NonEmptyText;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_session::checkpoints::resends::{
    is_resend_returned, read_staged_resend, return_staged_resend_statements,
    stage_resend_statement, unstage_resend_statement,
};
use sidekicks_session::checkpoints::restore_cuts::{
    FilesPutBack, RecordedCut, read_recorded_cut, record_files_statement,
    retire_bring_back_statement, retire_cut_statements,
};
use sidekicks_session::checkpoints::snapshot_name;
use sidekicks_session::checkpoints::store::restores::{RestoreIdentity, RestoreReceipt};
use sidekicks_session::interventions::service::InterventionError;
use sidekicks_session::queue_store::{CurrentLeadRun, QueueItemReader};
use sidekicks_session::run::engine::undo::RollbackCompanions;
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::events::session::appender::SessionEventDraft;
use sidekicks_store::events::session::read::SessionEventReads;

use super::{UndoError, UndoPoint, UndoService, UndoSteps};
use crate::error::QueueError;
use crate::provider_session::errors::ProviderSessionError;
use crate::recorder::QueueRecordError;
use crate::service::undo::reach::ReachRead;
use crate::service::undo::{ConversationCut, ConversationCutError, ProviderCut, UndoHold};
use crate::undo::{UndoStopError, UndoStopSet};

/// A pending cut owns its key. Its conversation retry can resume it, while a files-only
/// request must leave it alone. Fail closed if the recorded point cannot be read.
pub(super) async fn recorded_cut(
    steps: &impl UndoSteps,
    session_id: SessionId,
    undo_key: &ClientUuid,
) -> Result<Option<RecordedCut>, UndoError> {
    steps
        .read_recorded_cut(session_id, undo_key.clone())
        .await
        .map_err(|error| UndoError::RecordedCut(Box::new(error)))
}

impl UndoSteps for UndoService {
    type Hold = UndoHold;
    type Reach = ReachRead;

    fn read_outcome(
        &self,
        identity: RestoreIdentity,
    ) -> BoxFuture<'_, Result<Option<SessionRestoreOutcome>, QueueError>> {
        async move {
            let session_id = identity.session_id;
            let saved = self
                .queue
                .pool
                .read(ReadLength::Short, move |reader| {
                    Ok::<_, QueueError>(identity.read(reader)?)
                })
                .await?;
            match saved {
                RestoreReceipt::Finished(outcome) => Ok(Some(*outcome)),
                RestoreReceipt::Conflict => Err(DomainError::new(
                    "This request doesn’t match the original undo",
                    RefusalCode::SessionRestoreFailed,
                )
                .into()),
                RestoreReceipt::Proceed => {
                    self.queue.admission.require_writer(session_id).await?;
                    Ok(None)
                }
            }
        }
        .boxed()
    }

    fn finish<'a>(
        &'a self,
        identity: RestoreIdentity,
        target: SessionRestoreTarget,
        sequence: i64,
        outcome: &'a mut SessionRestoreOutcome,
        resend_failure: Option<QueueError>,
    ) -> BoxFuture<'a, Result<(), QueueError>> {
        async move {
            let session_id = identity.session_id;
            if let SessionRestoreOutcome::RestoreFinished {
                draft, draft_files, ..
            } = outcome
                && draft_files.is_empty()
            {
                *draft_files = self.read_draft_files(session_id, draft).await?;
            }
            let damaged = Arc::clone(&self.queue.read_damaged_from_sequence);
            let key = identity.key.clone();
            let (target, snapshot_name, staged, failed) = self
                .queue
                .pool
                .read(ReadLength::Short, move |reader| {
                    let unreadable = || {
                        DomainError::new(
                            "The undo point is in damaged history",
                            RefusalCode::SessionCheckpointDamaged,
                        )
                    };
                    let envelope = SessionEventReads::new(reader, &*damaged)
                        .read_at_sequences(&session_id, &[sequence])?
                        .pop()
                        .ok_or_else(unreadable)?;
                    let event = SessionEvent::from_envelope(&envelope)?;
                    let name = if let SessionRestoreTarget::BringBack { snapshot_id } = &target {
                        let SessionEvent::CloudTaskCheckpointed(claim) = event else {
                            return Err(QueueError::from(unreadable()));
                        };
                        if claim.task.session_id != session_id || &claim.snapshot_id != snapshot_id
                        {
                            return Err(QueueError::from(unreadable()));
                        }
                        NonEmptyText::new("Before bring back".to_owned())
                            .expect("a named cloud task")
                    } else if matches!(target, SessionRestoreTarget::AfterTurn { .. })
                        && sequence == 0
                    {
                        NonEmptyText::new("Start of the session".to_owned())
                            .expect("a session start")
                    } else if let SessionEvent::UserMessageSent(prompt) = event {
                        snapshot_name(&prompt)
                    } else if matches!(target, SessionRestoreTarget::AfterTurn { .. }) {
                        NonEmptyText::new("After the last agreed turn".to_owned())
                            .expect("a turn end")
                    } else if let SessionEvent::AgentTurnStarted(turn) = event {
                        NonEmptyText::new(format!("Before turn {}", i64::from(turn.turn_number)))
                            .expect("the turn number names the point")
                    } else {
                        return Err(QueueError::from(unreadable()));
                    };
                    let staged = read_staged_resend(reader, session_id, &key)?;
                    // An admission can survive a failed post-send read or a
                    // restart. Only a still-unsent edit can be reported failed.
                    let failed = match resend_failure {
                        Some(error) => match &staged {
                            Some(edit) if !edit.is_sent => Some(error),
                            Some(_) => None,
                            None if is_resend_returned(reader, session_id, &key)? => None,
                            None => return Err(error),
                        },
                        None => None,
                    };
                    Ok::<_, QueueError>((target, name, staged, failed))
                })
                .await?;
            if let Some(error) = failed {
                *outcome = SessionRestoreOutcome::ResendUnapplied {
                    code: super::outcome::queue_refusal(&error),
                    reason: super::reason_of(&error),
                };
            }
            let receipt = SessionRestoreCompletedPayload {
                session_id,
                target,
                snapshot_name,
                result: outcome.clone(),
            };
            let mut statements = vec![identity.record(Some(outcome))];
            // Completion and the edit's disposition must survive or roll back
            // together. Even an unapplied resend still belongs to the person.
            if let Some(staged) = staged {
                statements.extend(return_staged_resend_statements(
                    &staged,
                    &WireInstant::now(),
                ));
            }
            if matches!(
                receipt.result,
                SessionRestoreOutcome::RestoreFinished {
                    requested: SessionRestoreScope::Files,
                    ..
                }
            ) {
                statements.extend(retire_bring_back_statement(&receipt));
            } else {
                statements.extend(retire_cut_statements(session_id, &identity.key));
            }
            let event = SessionEvent::SessionRestoreCompleted(receipt);
            let draft = SessionEventDraft::of_session(session_id, &event)
                .map_err(QueueRecordError::from)?;
            self.queue
                .recorder
                .append_all(vec![draft], statements)
                .await
                .map_err(QueueRecordError::from)?;
            Ok(())
        }
        .boxed()
    }

    fn may_restart(reach: &ReachRead) -> bool {
        reach.provider().0.rewind_target_ask()
            == sidekicks_provider::driver::rewind::RewindTargetAsk::AfterRefusal
    }

    fn agree_to_restart(hold: &mut UndoHold) {
        hold.agree_to_restart();
    }

    fn hold(&self, session_id: SessionId, undo_key: ClientUuid) -> BoxFuture<'_, UndoHold> {
        self.queue.hold_for_undo(session_id, undo_key).boxed()
    }

    fn read_recorded_cut(
        &self,
        session_id: SessionId,
        undo_key: ClientUuid,
    ) -> BoxFuture<'_, Result<Option<RecordedCut>, QueueError>> {
        self.queue
            .pool
            .read(ReadLength::Short, move |reader| {
                Ok::<_, QueueError>(read_recorded_cut(reader, session_id, &undo_key)?)
            })
            .boxed()
    }

    fn read_point(
        &self,
        session_id: SessionId,
        target: SessionRestoreTarget,
        scope: SessionRestoreScope,
        edited: Option<SessionRestoreResend>,
    ) -> BoxFuture<'_, Result<UndoPoint<ReachRead>, ConversationCutError>> {
        async move {
            let read = self
                .queue
                .read_undo_reach(session_id, &target, scope)
                .await?;
            Ok(UndoPoint {
                draft: Vec::new(),
                resend: edited.clone().map(|edited| read.reach.resend_with(edited)),
                edited,
                checkpoint: read.reach.checkpoint.clone(),
                reach: Some(read),
            })
        }
        .boxed()
    }

    fn read_lead(
        &self,
        session_id: SessionId,
    ) -> BoxFuture<'_, Result<Option<CurrentLeadRun>, QueueError>> {
        self.queue
            .pool
            .read(ReadLength::Short, move |reader| {
                Ok::<_, QueueError>(
                    QueueItemReader::new(reader).read_current_lead_run(&session_id)?,
                )
            })
            .boxed()
    }

    fn wait_out_pause(&self, run_id: RunId) -> BoxFuture<'_, ()> {
        self.queue.pauses.wait_out_calls(run_id).boxed()
    }

    fn is_live(&self, session_id: SessionId) -> bool {
        self.queue.provider_sessions.is_opened(session_id)
    }

    fn read_stops(
        &self,
        session_id: SessionId,
        after_sequence: i64,
    ) -> BoxFuture<'_, Result<UndoStopSet, UndoStopError>> {
        self.stops
            .read_started_after(session_id, after_sequence)
            .boxed()
    }

    fn close_unrecorded_fork(
        &self,
        session_id: SessionId,
    ) -> BoxFuture<'_, Result<(), ProviderSessionError>> {
        self.queue
            .provider_sessions
            .close_unclosed_fork(session_id)
            .boxed()
    }

    fn make_live(
        &self,
        session_id: SessionId,
        run_id: RunId,
    ) -> BoxFuture<'_, Result<(), ProviderSessionError>> {
        self.queue
            .provider_sessions
            .resume_for_cut(session_id, run_id)
            .boxed()
    }

    fn read_provider_cut<'a>(
        &'a self,
        session_id: SessionId,
        reach: &'a ReachRead,
    ) -> BoxFuture<'a, Result<ProviderCut, ConversationCutError>> {
        self.queue.read_provider_cut(session_id, reach).boxed()
    }

    fn stop(
        &self,
        session_id: SessionId,
        after_sequence: i64,
        consented: SessionRestoreStops,
    ) -> BoxFuture<'_, Result<(), UndoStopError>> {
        async move {
            // A pause or the cut preview may have waited for a different writer.
            if let Err(failure) = self.queue.admission.require_writer(session_id).await {
                let refusal = match failure {
                    QueueError::Refused(refusal) => refusal,
                    other => DomainError::new(
                        "The conversation couldn’t be checked before undo.",
                        RefusalCode::SessionChangeRefused,
                    )
                    .with_source(other),
                };
                return Err(UndoStopError::Refused(refusal));
            }
            self.stops
                .stop_started_after(session_id, after_sequence, Some(&consented))
                .await?;
            Ok(())
        }
        .boxed()
    }

    fn settle_held_calls(
        &self,
        session_id: SessionId,
        after_sequence: i64,
    ) -> BoxFuture<'_, Result<(), ProviderSessionError>> {
        self.queue
            .provider_sessions
            .settle_cut_held_tool_calls(session_id, after_sequence)
            .boxed()
    }

    fn interrupt(
        &self,
        run_id: RunId,
        undo_key: ClientUuid,
    ) -> BoxFuture<'_, Result<(), InterventionError>> {
        self.interventions
            .interrupt_for_undo(run_id, undo_key)
            .boxed()
    }

    fn stage_resend(
        &self,
        identity: RestoreIdentity,
        resend: SessionRestoreResend,
    ) -> BoxFuture<'_, Result<(), QueueError>> {
        async move {
            self.queue
                .writer
                .write(vec![stage_resend_statement(&identity, &resend)])
                .await?;
            Ok(())
        }
        .boxed()
    }

    fn cut<'a>(
        &'a self,
        hold: &'a UndoHold,
        reach: &'a ReachRead,
        companions: RollbackCompanions,
        provider_cut: ProviderCut,
        edited: Option<SessionRestoreResend>,
    ) -> BoxFuture<'a, Result<ConversationCut, ConversationCutError>> {
        async move {
            self.queue
                .cut_conversation(hold, reach, companions, provider_cut, edited.as_ref())
                .await
        }
        .boxed()
    }

    fn record_files(
        &self,
        session_id: SessionId,
        undo_key: ClientUuid,
        files: FilesPutBack,
    ) -> BoxFuture<'_, Result<(), QueueError>> {
        async move {
            self.queue
                .writer
                .write(vec![record_files_statement(session_id, &undo_key, &files)])
                .await?;
            Ok(())
        }
        .boxed()
    }

    fn release(
        &self,
        hold: UndoHold,
        resend: Option<SessionRestoreResend>,
        device_id: DeviceId,
    ) -> BoxFuture<'_, Result<(), QueueError>> {
        self.queue
            .release_undo_hold(hold, resend, device_id)
            .boxed()
    }

    fn unstage_resend(
        &self,
        session_id: SessionId,
        undo_key: ClientUuid,
    ) -> BoxFuture<'_, Result<(), QueueError>> {
        async move {
            self.queue
                .writer
                .write(vec![unstage_resend_statement(session_id, &undo_key)])
                .await?;
            Ok(())
        }
        .boxed()
    }
}
