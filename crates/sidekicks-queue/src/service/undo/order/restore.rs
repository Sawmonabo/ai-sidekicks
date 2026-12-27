//! The queue's two restore calls. A disconnected caller can retry with the same key while the
//! queue finishes the first restore under the session hold.

use std::sync::{Arc, LazyLock};

use futures::FutureExt as _;
use futures::future::BoxFuture;
use rusqlite::named_params;
use sidekicks_contracts::artifacts::attachment_reference::MessageAttachmentSummary;
use sidekicks_contracts::event::registry::SessionEventType;
use sidekicks_contracts::event::session::SessionEvent;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::session::controls::methods::SessionReviewTarget;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::restore::{
    SessionRestoreFailure, SessionRestoreOutcome, SessionRestorePreviewRequest,
    SessionRestorePreviewResponse, SessionRestoreRequest, SessionRestoreResend,
    SessionRestoreScope,
};
use sidekicks_contracts::trust_statement::DeviceId;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_provider::driver::session_messages::{WriterRead, require_desktop_writer};
use sidekicks_session::checkpoints::put_back::CheckpointFiles;
use sidekicks_session::checkpoints::restore_cuts::{FilesPutBack, RecordedCut};
use sidekicks_session::checkpoints::store::Checkpoint;
use sidekicks_session::checkpoints::store::restores::RestoreIdentity;
use sidekicks_session::queue_store::summary::read_attachment_summaries;
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::database::statement::WriteStatement;
use sidekicks_store::events::session::read::{
    SessionEventReads, readable_event_sql, session_read_bound,
};
use tokio::time::timeout;

use super::UndoSource;
use super::outcome::{queue_refusal, reason_of};
use super::recovery::ResumedFiles;
use super::{RecoveryUndo, UndoError, UndoService, UndoSteps, live_turn};
use crate::error::QueueError;
use crate::service::undo::reach::{QueuedOpeningKind, ReachRead, TurnOpening};
use crate::undo::UNDO_STOP_END_BOUND;

/// A plan is pinned in the rollback write before its application can begin.
pub(super) type PreparedUndo<'a> = (
    Option<WriteStatement>,
    BoxFuture<'a, Result<FilesPutBack, QueueError>>,
);

/// A file restore can resume only its own accepted selection. A new restore prepares
/// its sources after the stops and before any rollback or checkout write.
pub(super) trait UndoFiles: Send + Sync {
    /// Complete a previously accepted plan without touching the provider.
    fn resume<'a>(
        &'a self,
        identity: &'a RestoreIdentity,
        cut: Option<&'a RecordedCut>,
    ) -> BoxFuture<'a, Result<Option<ResumedFiles>, UndoError>>;
    /// Return the rollback companion and the work it authorizes.
    fn prepare<'a>(
        &'a self,
        point: &'a Checkpoint,
        identity: &'a RestoreIdentity,
    ) -> BoxFuture<'a, Result<PreparedUndo<'a>, SessionRestoreFailure>>;
}

struct RestoreFiles<'request> {
    service: &'request UndoService,
    files: &'request CheckpointFiles,
    request: &'request SessionRestoreRequest,
    deferred: bool,
}

impl UndoFiles for RestoreFiles<'_> {
    fn resume<'a>(
        &'a self,
        identity: &'a RestoreIdentity,
        cut: Option<&'a RecordedCut>,
    ) -> BoxFuture<'a, Result<Option<ResumedFiles>, UndoError>> {
        self.service
            .resume_files(identity, self.request, self.files, cut, self.deferred)
            .boxed()
    }

    fn prepare<'a>(
        &'a self,
        point: &'a Checkpoint,
        identity: &'a RestoreIdentity,
    ) -> BoxFuture<'a, Result<PreparedUndo<'a>, SessionRestoreFailure>> {
        async move {
            let failed = |error: &dyn std::error::Error| SessionRestoreFailure {
                code: RefusalCode::SessionRestoreFailed,
                reason: reason_of(error),
            };
            let complete = timeout(UNDO_STOP_END_BOUND, self.files.capture_after(point))
                .await
                .map_err(|error| failed(&error))?
                .map_err(|error| failed(&error))?;
            let queue = &self.service.queue;
            // Preparing an idle writer can import the lead's terminal history.
            // A helper must only observe ownership, even if the lead just closed.
            let admission = if point.is_helper() {
                queue
                    .provider_sessions
                    .conversation_writer(point.session_id, WriterRead::Current)
                    .await
                    .map_err(QueueError::from)
                    .and_then(|writer| {
                        require_desktop_writer(point.session_id, writer).map_err(QueueError::from)
                    })
            } else {
                queue.admission.require_writer(point.session_id).await
            };
            admission.map_err(|error| SessionRestoreFailure {
                code: queue_refusal(&error),
                reason: reason_of(&error),
            })?;
            let mut plan = self
                .files
                .prepare_files(
                    point,
                    &self.request.include_also_changed,
                    &self.request.compared_files,
                )
                .await
                .map_err(|error| failed(&error))?;
            if !complete {
                plan.mark_incomplete();
            }
            let freeze = identity
                .freeze_files(point, &plan)
                .map_err(|error| failed(&error))?;
            let files_only = self.request.scope == SessionRestoreScope::Files;
            let statement = if files_only {
                queue
                    .writer
                    .write(vec![identity.record(None), freeze])
                    .await
                    .map_err(|error| failed(&error))?;
                None
            } else {
                Some(freeze)
            };
            let apply = async move {
                self.service
                    .apply_files(self.files, identity, point, &mut plan, false)
                    .await
            }
            .boxed();
            Ok((statement, apply))
        }
        .boxed()
    }
}

impl UndoService {
    /// Reads the same point and running work as restore, without opening a provider or writing.
    pub async fn preview(
        &self,
        request: SessionRestorePreviewRequest,
        files: &CheckpointFiles,
    ) -> Result<SessionRestorePreviewResponse, UndoError> {
        let SessionRestorePreviewRequest {
            session_id,
            target,
            scope,
        } = request;
        let read = self
            .queue
            .read_undo_reach(session_id, &target, scope)
            .await
            .map_err(|error| UndoError::Point(Box::new(error)))?;
        self.preview_at(&read, scope, files).await
    }

    /// Describe the exact reach selected for a preview or held interruption.
    pub(super) async fn preview_at(
        &self,
        read: &ReachRead,
        scope: SessionRestoreScope,
        files: &CheckpointFiles,
    ) -> Result<SessionRestorePreviewResponse, UndoError> {
        let point = &read.reach.checkpoint;
        let session_id = point.session_id;
        let mut stops = self
            .read_stops(session_id, point.stop_sequence())
            .await
            .map_err(|error| UndoError::Stops(Box::new(error)))?
            .named_stops();
        if scope == SessionRestoreScope::Files {
            stops.lead_run_id = live_turn(self.read_lead(session_id).await?.as_ref());
        }
        let opening_words = match &read.reach.opening {
            None => None,
            Some(TurnOpening::Queued { kind, .. }) => Some(match kind {
                QueuedOpeningKind::Message(words) => words.as_str().to_owned(),
                QueuedOpeningKind::PlanMessage(kind) => kind.label().to_owned(),
                QueuedOpeningKind::Review(target) => match target {
                    SessionReviewTarget::WorkingTree => "Review working tree",
                    SessionReviewTarget::Staged => "Review staged changes",
                    SessionReviewTarget::Branch => "Review branch",
                }
                .to_owned(),
            }),
            Some(TurnOpening::Unqueued) => self.read_opening(point.clone()).await?,
        };
        let pressed_message = read
            .reach
            .cut_messages
            .iter()
            .find(|message| Some(message.queue_item_id) == read.reach.pressed_message_id)
            .map(super::super::reach::CutMessage::original);
        let pressed_files = self
            .read_draft_files(session_id, pressed_message.as_slice())
            .await?;
        let mut response = SessionRestorePreviewResponse {
            cannot_resume: scope != SessionRestoreScope::Files
                && !read.provider().0.can_resume_agents_after_cut(),
            pressed_message,
            pressed_files,
            undone_message_count: if scope == SessionRestoreScope::Files {
                SafeInt::ZERO
            } else {
                SafeInt::from_usize(read.reach.cut_messages.len())
            },
            stops,
            undone_together: read.reach.undone_together(),
            opening_words,
            ..SessionRestorePreviewResponse::default()
        };
        if scope != SessionRestoreScope::Conversation {
            files
                .preview(
                    point,
                    &mut response,
                    session_read_bound(&*self.queue.read_damaged_from_sequence, &session_id, None),
                )
                .await
                .map_err(|error| UndoError::Files(Box::new(error)))?;
        }
        Ok(response)
    }

    /// Runs the complete undo on a task that the queue waits for at shutdown. The hold, file work,
    /// recorded outcome and resend therefore survive a caller disconnect. Recovery supplies
    /// the reviewed inputs and, only for the first cut, its question settlement.
    pub async fn restore(
        self: &Arc<Self>,
        request: SessionRestoreRequest,
        device_id: DeviceId,
        files: Arc<CheckpointFiles>,
        mut recovery: Option<RecoveryUndo>,
    ) -> Result<SessionRestoreOutcome, UndoError> {
        let service = Arc::clone(self);
        self.queue
            .releases
            .spawn(async move {
                let files = RestoreFiles {
                    service: &service,
                    files: &files,
                    request: &request,
                    deferred: false,
                };
                service
                    .run_restore(
                        &request,
                        device_id,
                        &files,
                        UndoSource::Control(recovery.as_mut()),
                    )
                    .await
                    .inspect_err(|error| {
                        service.defer_interrupted(error);
                    })
            })
            .await?
    }

    /// Finish only a previously accepted selection. The caller retains the
    /// recovery question lock until the result and any draft are durable.
    pub async fn recover_files(
        &self,
        grant: &sidekicks_session::checkpoints::store::restores::AcceptedRestore,
        files: &CheckpointFiles,
        deferred: bool,
    ) -> Result<SessionRestoreOutcome, UndoError> {
        let work = RestoreFiles {
            service: self,
            request: &grant.request,
            deferred,
            files,
        };
        self.run_restore(
            &grant.request,
            grant.device.clone(),
            &work,
            UndoSource::Interrupted(grant),
        )
        .await
    }

    /// Resolves the files of a preview or completed draft in one call.
    pub(super) async fn read_draft_files(
        &self,
        session_id: SessionId,
        messages: &[SessionRestoreResend],
    ) -> Result<Vec<MessageAttachmentSummary>, QueueError> {
        let ids: Vec<_> = messages
            .iter()
            .filter_map(|message| message.attachments.as_ref())
            .flat_map(|files| files.0.iter().copied())
            .collect();
        Ok(
            read_attachment_summaries(self.queue.attachments.as_ref(), &session_id, &ids)
                .await?
                .into_iter()
                .map(|(_, file)| file)
                .collect(),
        )
    }

    // An answer continuation has the answer's own row. An automatic continuation has the
    // preceding turn's opening, never a provider's internal continuation words.
    async fn read_opening(&self, point: Checkpoint) -> Result<Option<String>, QueueError> {
        static OPENING: LazyLock<String> = LazyLock::new(|| {
            format!(
                "SELECT max(event.sequence) FROM session_events AS event
             WHERE event.session_id = @session AND event.run_id = @run
               AND event.sequence < @point AND {}
               AND (event.type IN ('{}', '{}') OR
                    (event.type = '{}' AND (json_extract(event.payload,'$.answersQuestionId') IS NOT NULL
                    OR event.sequence IN (SELECT min(message_sequence) FROM session_checkpoints
                                          WHERE run_id = @run GROUP BY turn_number))))",
                readable_event_sql("event"),
                SessionEventType::ApprovalApproved.as_str(),
                SessionEventType::ApprovalRejected.as_str(),
                SessionEventType::UserMessageSent.as_str(),
            )
        });
        let damaged = Arc::clone(&self.queue.read_damaged_from_sequence);
        self.queue
            .pool
            .read(ReadLength::Short, move |reader| {
                let session = point.session_id.text();
                let run = point.run_id.text();
                let sequence: Option<i64> = reader.prepare_cached(&OPENING)?.query_row(
                    named_params! {
                        "@session": session.as_str(),
                        "@run": run.as_str(),
                        "@point": i64::from(point.message_sequence),
                        "@read_bound": session_read_bound(&*damaged, &point.session_id, None),
                    },
                    |row| row.get(0),
                )?;
                let Some(sequence) = sequence else {
                    return Ok(None);
                };
                let Some(envelope) = SessionEventReads::new(reader, &*damaged)
                    .read_at_sequences(&point.session_id, &[sequence])?
                    .pop()
                else {
                    return Ok(None);
                };
                let opening = SessionEvent::from_envelope(&envelope)?;
                Ok(if let SessionEvent::UserMessageSent(message) = opening {
                    Some(message.message.as_str().to_owned())
                } else if matches!(opening, SessionEvent::ApprovalApproved(_)) {
                    Some("Approved".to_owned())
                } else if matches!(opening, SessionEvent::ApprovalRejected(_)) {
                    Some("Declined".to_owned())
                } else {
                    None
                })
            })
            .await
    }
}
