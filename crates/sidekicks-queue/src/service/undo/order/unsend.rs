//! A plain Stop already ended the lead. Return its one prompt when a complete
//! conversation-and-files preview proves there is nothing else to undo.

use std::error::Error;
use std::sync::Arc;

use sidekicks_contracts::artifacts::attachment_reference::MessageAttachmentSummary;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::intervention::{
    AgentRunInterveneResponse, InterventionId, InterventionType, UnsentMessage,
};
use sidekicks_contracts::session::event_cursor::encode_event_cursor;
use sidekicks_contracts::session::restore::{
    SessionRestoreFileOutcome, SessionRestoreOutcome, SessionRestoreResend, SessionRestoreScope,
    SessionRestoreStops, SessionRestoreTarget,
};
use sidekicks_contracts::trust_statement::DeviceId;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_ipc::redaction::RedactedError;
use sidekicks_session::checkpoints::put_back::CheckpointFiles;
use sidekicks_session::checkpoints::restore_cuts::FilesPutBack;
use sidekicks_session::checkpoints::store::restores::RestoreIdentity;
use sidekicks_session::interventions::service::InterventionReceipt;
use sidekicks_session::run::read::{RunStateReader, safe_run_version};
use sidekicks_store::database::connection::read_pool::ReadLength;

use super::{
    ConversationCut, ProviderCut, UndoError, UndoService, UndoSteps, recorded_cut, restore_outcome,
};
use crate::error::QueueError;
use crate::service::undo::UndoHold;
use crate::undo::{SESSION_START, UndoStopSet};

mod evidence;

#[derive(Clone)]
struct Stop {
    run: RunId,
    version: SafeInt<0>,
    id: InterventionId,
    device: DeviceId,
    first: bool,
}

struct TakenBack {
    version: SafeInt<0>,
    target: SessionRestoreTarget,
    sequence: i64,
    draft: Vec<SessionRestoreResend>,
    files: Vec<MessageAttachmentSummary>,
}

impl UndoService {
    /// Complete a confirmed Stop through the queue's own undo order. Any missing
    /// evidence leaves the intervention's ordinary result intact. A lost response can
    /// retrieve the committed draft but never authorize another cut.
    pub async fn unsend(
        self: &Arc<Self>,
        run: RunId,
        device: DeviceId,
        receipt: &mut InterventionReceipt,
        files: Arc<CheckpointFiles>,
    ) {
        let AgentRunInterveneResponse::Applied {
            intervention_id,
            intervention_type: InterventionType::Interrupt,
            run_version,
            unsent,
            ..
        } = &mut receipt.answer
        else {
            return;
        };
        let stop = Stop {
            run,
            version: *run_version,
            id: *intervention_id,
            device,
            first: receipt.applied_interrupt == Some(*intervention_id),
        };
        let service = Arc::clone(self);
        let result = self
            .queue
            .releases
            .spawn(async move { service.return_prompt(stop, &files).await })
            .await
            .map_err(UndoError::Interrupted)
            .and_then(|answer| answer);
        match result {
            Ok(Some((version, message))) => {
                *run_version = version;
                *unsent = Some(Box::new(message));
            }
            Ok(None) => {}
            Err(error) => tracing::warn!(
                %run,
                error = &RedactedError::new(&error) as &(dyn Error + 'static),
                "could not take back the stopped turn"
            ),
        }
    }

    async fn return_prompt(
        &self,
        stop: Stop,
        files: &CheckpointFiles,
    ) -> Result<Option<(SafeInt<0>, UnsentMessage)>, UndoError> {
        let run = stop.run;
        let session = self
            .queue
            .pool
            .read(ReadLength::Short, move |reader| {
                Ok::<_, QueueError>(
                    RunStateReader::new(reader)
                        .read_run_parentage(&run)?
                        .filter(|target| target.parent_run_id.is_none())
                        .map(|target| target.session_id),
                )
            })
            .await?;
        let Some(session) = session else {
            return Ok(None);
        };
        let _one_undo = self.queue.undos.acquire(session).await;
        let identity = RestoreIdentity::for_interrupt(session, stop.run, stop.id, &stop.device);
        if let Some(saved) = self.read_outcome(identity.clone()).await? {
            return Ok(message_from(saved, stop.version));
        }
        let taken = if let Some(saved) = recorded_cut(self, session, &identity.key).await? {
            let sequence = saved.checkpoint.stop_sequence();
            let files = self.read_draft_files(session, &saved.draft).await?;
            TakenBack {
                version: stop.version,
                target: message_at(sequence),
                sequence,
                draft: saved.draft,
                files,
            }
        } else {
            if !stop.first
                || !self.is_live(session)
                || self.queue.delivery.has_pending_receipt(stop.run)
            {
                return Ok(None);
            }
            let Some(candidate) = self.candidate(session, &stop).await? else {
                return Ok(None);
            };
            let mut hold = self
                .queue
                .hold_for_undo(session, identity.key.clone())
                .await;
            let cut = self.take_back(&mut hold, &identity, candidate, files).await;
            if let Err(error) = self.release(hold, None, stop.device).await {
                tracing::error!(
                    %session,
                    error = &RedactedError::new(&error) as &(dyn Error + 'static),
                    "could not open the next turn after Stop"
                );
            }
            let Some(taken) = cut? else { return Ok(None) };
            taken
        };
        // Empty by construction. Never start a put-back, including after a crash,
        // when the checkout may already contain somebody else's changes.
        let mut outcome = restore_outcome(
            SessionRestoreScope::ConversationAndFiles,
            Some(Ok(taken.draft)),
            Some(FilesPutBack::Restored(SessionRestoreFileOutcome {
                restored_file_count: SafeInt::ZERO,
                restored_line_count: SafeInt::ZERO,
                skipped: Vec::new(),
            })),
        );
        if let SessionRestoreOutcome::RestoreFinished { draft_files, .. } = &mut outcome {
            *draft_files = taken.files;
        }
        if let Err(error) = self
            .finish(identity, taken.target, taken.sequence, &mut outcome, None)
            .await
        {
            // The cut already owns its receipt and draft. A retry can finish that receipt.
            tracing::error!(
                %session,
                error = &RedactedError::new(&error) as &(dyn Error + 'static),
                "could not finish recording the returned message"
            );
        }
        Ok(message_from(outcome, taken.version))
    }

    async fn take_back(
        &self,
        hold: &mut UndoHold,
        identity: &RestoreIdentity,
        candidate: evidence::Candidate,
        files: &CheckpointFiles,
    ) -> Result<Option<TakenBack>, UndoError> {
        let session = identity.session_id;
        let sequence = candidate.point.stop_sequence();
        let target = message_at(sequence);
        let scope = SessionRestoreScope::ConversationAndFiles;
        let read = self
            .queue
            .read_undo_reach(session, &target, scope)
            .await
            .map_err(|error| UndoError::Point(Box::new(error)))?;
        if read.reach.checkpoint != candidate.point
            || read.reach.pressed_message_id != Some(candidate.item)
            || !read.later_run_ids.is_empty()
            || !matches!(
                read.reach.cut_messages.as_slice(),
                [one] if one.queue_item_id == candidate.item && one.is_resent
            )
        {
            return Ok(None);
        }
        let preview = self.preview_at(&read, scope, files).await?;
        if preview.undone_message_count.get() != 1
            || !preview.undone_together.is_empty()
            || preview.pressed_message.is_none()
            || preview.opening_words.is_some()
            || preview.stops != SessionRestoreStops::default()
            || preview.commands_ran_after_point
            || !preview.ignored_folders.is_empty()
            || !preview.skipped.is_empty()
            || !preview.uncovered_work.is_empty()
            || !preview.also_changed_by.is_empty()
            || !preview.compared_files.is_empty()
            || preview.file_count != SafeInt::ZERO
            || preview.line_count != SafeInt::ZERO
            || !self.is_live(session)
        {
            return Ok(None);
        }
        let provider = self
            .read_provider_cut(session, &read)
            .await
            .map_err(|error| UndoError::ProviderRead(Box::new(error)))?;
        if self
            .queue
            .delivery
            .has_pending_receipt(candidate.point.run_id)
            || provider != ProviderCut::ToMake
            || self
                .read_stops(session, SESSION_START)
                .await
                .map_err(|error| UndoError::Stops(Box::new(error)))?
                != UndoStopSet::default()
        {
            return Ok(None);
        }
        // A provider can restart at the message only on the same empty stop set
        // as an ordinary undo. No stop, interruption or tool settlement runs here.
        if Self::may_restart(&read) {
            Self::agree_to_restart(hold);
        }
        let companions =
            candidate.guards(identity, Arc::clone(&self.queue.read_damaged_from_sequence));
        let cut = self
            .cut(hold, &read, companions, provider, None)
            .await
            .map_err(|error| UndoError::ProviderRead(Box::new(error)))?;
        let ConversationCut::Applied {
            reach, rollbacks, ..
        } = cut
        else {
            return Ok(None);
        };
        Ok(Some(TakenBack {
            version: safe_run_version(
                rollbacks
                    .first()
                    .expect("the selected run rolled back")
                    .run
                    .version,
            ),
            sequence,
            target,
            draft: reach.draft(),
            files: preview.pressed_files,
        }))
    }
}

fn message_at(sequence: i64) -> SessionRestoreTarget {
    SessionRestoreTarget::Message {
        anchor_cursor: encode_event_cursor(sequence)
            .expect("a checkpoint sequence fits an event cursor"),
    }
}

fn message_from(
    outcome: SessionRestoreOutcome,
    version: SafeInt<0>,
) -> Option<(SafeInt<0>, UnsentMessage)> {
    let SessionRestoreOutcome::RestoreFinished {
        draft,
        draft_files: files,
        ..
    } = outcome
    else {
        return None;
    };
    let [message]: [SessionRestoreResend; 1] = draft.try_into().ok()?;
    Some((version, UnsentMessage { message, files }))
}
