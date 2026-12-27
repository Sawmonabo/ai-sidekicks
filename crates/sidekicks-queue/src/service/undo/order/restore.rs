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
use sidekicks_contracts::release_manifest::Sha256Hex;
use sidekicks_contracts::session::controls::methods::SessionReviewTarget;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::restore::{
    SessionRestoreAlsoChanged, SessionRestoreFailure, SessionRestoreOutcome,
    SessionRestorePreviewRequest, SessionRestorePreviewResponse, SessionRestoreRequest,
    SessionRestoreResend, SessionRestoreScope,
};
use sidekicks_contracts::trust_statement::DeviceId;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_session::checkpoints::put_back::CheckpointFiles;
use sidekicks_session::checkpoints::restore_cuts::FilesPutBack;
use sidekicks_session::checkpoints::store::Checkpoint;
use sidekicks_session::queue_store::summary::read_attachment_summaries;
use sidekicks_session::run::engine::undo::RollbackCompanions;
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::events::session::read::{
    SessionEventReads, readable_event_sql, session_read_bound,
};
use tokio::time::timeout;

use super::outcome::{queue_refusal, reason_of};
use super::{UndoError, UndoFiles, UndoRequest, UndoScope, UndoService, UndoSteps, live_turn};
use crate::error::QueueError;
use crate::service::undo::reach::{QueuedOpeningKind, TurnOpening};
use crate::undo::UNDO_STOP_END_BOUND;

struct RestoreFiles<'request> {
    queue: &'request crate::service::RunQueue,
    files: &'request CheckpointFiles,
    include_also_changed: Vec<SessionRestoreAlsoChanged>,
    compared_files: Vec<Sha256Hex>,
}

impl UndoFiles for RestoreFiles<'_> {
    fn capture_after<'a>(
        &'a self,
        point: &'a Checkpoint,
    ) -> BoxFuture<'a, Result<(), SessionRestoreFailure>> {
        async move {
            let reason = match timeout(UNDO_STOP_END_BOUND, self.files.capture_after(point)).await {
                Ok(Ok(())) => return Ok(()),
                Ok(Err(error)) => reason_of(&error),
                Err(error) => reason_of(&error),
            };
            Err(SessionRestoreFailure {
                code: RefusalCode::SessionRestoreFailed,
                reason,
            })
        }
        .boxed()
    }

    fn put_back<'a>(&'a self, point: &'a Checkpoint) -> BoxFuture<'a, FilesPutBack> {
        async move {
            if let Err(error) = self.queue.admission.require_writer(point.session_id).await {
                return FilesPutBack::Failed(SessionRestoreFailure {
                    code: queue_refusal(&error),
                    reason: reason_of(&error),
                });
            }
            self.files
                .put_back(
                    point,
                    None,
                    &self.include_also_changed,
                    &self.compared_files,
                )
                .await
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
        let point = &read.reach.checkpoint;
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
    /// recorded outcome and resend therefore survive a caller disconnect.
    pub async fn restore(
        self: &Arc<Self>,
        request: SessionRestoreRequest,
        device_id: DeviceId,
        files: Arc<CheckpointFiles>,
        companions: RollbackCompanions,
    ) -> Result<SessionRestoreOutcome, UndoError> {
        let service = Arc::clone(self);
        self.queue
            .releases
            .spawn(async move {
                let files = RestoreFiles {
                    queue: &service.queue,
                    files: &files,
                    include_also_changed: request.include_also_changed,
                    compared_files: request.compared_files,
                };
                let scope = match request.scope {
                    SessionRestoreScope::ConversationAndFiles => {
                        UndoScope::ConversationAndFiles(&files)
                    }
                    SessionRestoreScope::Conversation => UndoScope::Conversation,
                    SessionRestoreScope::Files => UndoScope::Files(&files),
                };
                service
                    .undo(UndoRequest {
                        session_id: request.session_id,
                        target: request.target,
                        scope,
                        undo_key: request.client_idempotency_key,
                        device_id,
                        consented_stops: Some(request.stops),
                        restart_agreed: request.restart_agreed.unwrap_or_default(),
                        companions,
                        resend: request.resend,
                    })
                    .await
            })
            .await?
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
