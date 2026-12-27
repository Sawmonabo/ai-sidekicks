//! Resume only files for which the original cut or files-only acceptance committed.
//! No new provider cut or stop is authorized by a saved plan.

use std::error::Error;
use std::sync::Arc;

use futures::FutureExt as _;
use futures::future::BoxFuture;
use sidekicks_contracts::event::session::SessionEvent;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::session::restore::{
    SessionRestoreCompletedPayload, SessionRestoreFailure, SessionRestoreOutcome,
    SessionRestoreReceiptResponse, SessionRestoreRequest, SessionRestoreResendState,
    SessionRestoreScope,
};
use sidekicks_contracts::trust_statement::DeviceId;
use sidekicks_contracts::wire::id::ClientUuid;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::wire::text::NonEmptyText;
use sidekicks_session::checkpoints::put_back::{CheckpointFiles, FileProgress, PreparedFiles};
use sidekicks_session::checkpoints::resends::{
    StagedResend, interrupted_receipt_statement, read_staged_resend,
    return_staged_resend_statements,
};
use sidekicks_session::checkpoints::restore_cuts::{
    FilesPutBack, RecordedCut, retire_bring_back_statement, retire_cut_statements,
};
use sidekicks_session::checkpoints::store::Checkpoint;
use sidekicks_session::checkpoints::store::restores::{
    AcceptedRestore, RestoreIdentity, RestoreReceipt, recoverable_restores,
};
use sidekicks_std::retry::waits::{RETRY_WAITS, retry_wait};
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::database::statement::WriteStatement;
use sidekicks_store::database::writer::{WriteError, sqlite_error_code};
use sidekicks_store::events::session::appender::SessionEventDraft;
use tokio::time::sleep;
use tokio_util::sync::CancellationToken;

use super::outcome::{queue_refusal, reason_of, restore_outcome};
use super::{UndoError, UndoService, UndoSteps, live_turn};
use crate::error::QueueError;
use crate::recorder::QueueRecordError;
use crate::service::RunQueue;
use crate::undo::UndoStopSet;

/// Retry only transient database contention. A guard refusal, cancellation,
/// full disk or closed writer cannot be cured by repeating the write.
pub(super) fn database_busy(error: &(dyn Error + 'static)) -> bool {
    matches!(
        sqlite_error_code(error),
        Some(rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked)
    )
}

/// Only a completed checkout can receive the edited turn.
pub(super) fn ready_to_resend(files: &FilesPutBack) -> bool {
    matches!(files, FilesPutBack::Restored(outcome) if outcome.skipped.is_empty())
}

/// The verified outcome and the remaining authority of an interrupted request.
pub(super) struct ResumedFiles {
    /// The original event used for the receipt.
    pub(super) sequence: i64,
    /// Both earlier and newly verified paths.
    pub(super) result: FilesPutBack,
    /// Another action may now own these paths.
    pub(super) changed: bool,
    /// The service still owns an unsent edit for this restore.
    pub(super) may_resend: bool,
}

struct SaveProgress<'a> {
    service: &'a UndoService,
    identity: &'a RestoreIdentity,
}

impl FileProgress for SaveProgress<'_> {
    fn save<'a>(
        &'a self,
        files: &'a PreparedFiles,
        index: usize,
    ) -> BoxFuture<'a, Result<(), Box<dyn Error + Send + Sync>>> {
        async move {
            let queue = &self.service.queue;
            // The checkout is locked. The writer checks for newer work in the
            // same transaction, without calling a provider while holding it.
            queue
                .save_restore(self.identity.save_files(files, index)?)
                .await?;
            Ok::<_, Box<dyn Error + Send + Sync>>(())
        }
        .boxed()
    }
}

impl UndoService {
    /// Wake the grant reader after a temporary storage outage. Only the database
    /// can supply an accepted identity. A permission or integrity failure
    /// cannot be retried this way. Returns whether a retry was requested.
    pub fn defer_interrupted(&self, error: &(dyn Error + 'static)) -> bool {
        use rusqlite::ErrorCode;
        if database_busy(error)
            || matches!(
                sqlite_error_code(error),
                Some(ErrorCode::DiskFull | ErrorCode::SystemIoFailure | ErrorCode::CannotOpen)
            )
        {
            self.interrupted.notify_one();
            return true;
        }
        false
    }

    /// Follow storage only when an accepted restore could not settle. A later commit
    /// may signal recovery. On an otherwise idle daemon the timer also covers a person
    /// freeing disk space. The daemon reuses its startup grant and question checks.
    pub fn follow_interrupted<Work>(
        self: &Arc<Self>,
        stop: CancellationToken,
        mut recover: impl FnMut() -> Work + Send + 'static,
    ) where
        Work: Future<Output = ()> + Send + 'static,
    {
        let service = Arc::clone(self);
        let mut commits = self.queue.writer.follow_commits();
        self.queue.releases.spawn(async move {
            let mut failures = 0usize;
            loop {
                // If no failure was reported during the last pass, go dormant.
                if service.interrupted.notified().now_or_never().is_none() {
                    failures = 0;
                    tokio::select! {
                        () = stop.cancelled() => return,
                        () = service.interrupted.notified() => {}
                    }
                }
                // Ignore the previous pass's own writes. Even a busy database cannot
                // drive another recovery faster than the bounded backoff.
                commits.mark_unchanged();
                let delay = retry_wait(failures);
                tokio::select! {
                    () = stop.cancelled() => return,
                    () = sleep(delay) => {}
                }
                tokio::select! {
                    () = stop.cancelled() => return,
                    changed = commits.changed() => if changed.is_err() { return; },
                    () = sleep(delay) => {}
                }
                if stop.is_cancelled()
                    || service.queue.writer.is_ended()
                    || service.queue.releases.is_closed()
                {
                    return;
                }
                recover().await;
                failures = failures.saturating_add(1);
            }
        });
    }

    /// Resolve a lost reply after any current restore has released the session.
    /// A read cannot acquire a new grant, mutate a draft or resume file work.
    pub async fn receipt(
        &self,
        request: &SessionRestoreRequest,
        device: &DeviceId,
    ) -> Result<SessionRestoreReceiptResponse, UndoError> {
        let _one = self.undos.acquire(request.session_id).await;
        let identity = RestoreIdentity::new(request, device, None);
        let receipt = self
            .queue
            .pool
            .read(ReadLength::Short, move |reader| {
                Ok::<_, QueueError>(identity.read(reader)?)
            })
            .await?;
        match receipt {
            RestoreReceipt::Proceed => Ok(SessionRestoreReceiptResponse::Absent {}),
            RestoreReceipt::Finished(result) => {
                Ok(SessionRestoreReceiptResponse::Finished { result })
            }
            RestoreReceipt::Reserved | RestoreReceipt::Pending => {
                Ok(SessionRestoreReceiptResponse::Pending {})
            }
            RestoreReceipt::Conflict => Err(QueueError::from(
                sidekicks_ipc::domain_error::DomainError::new(
                    "This request doesn’t match the original undo",
                    RefusalCode::SessionRestoreFailed,
                ),
            )
            .into()),
        }
    }

    /// List the interrupted file attempts whose ownership the daemon must check.
    pub async fn pending_restores(&self) -> Result<Vec<AcceptedRestore>, QueueError> {
        self.queue
            .pool
            .read(ReadLength::Short, |reader| {
                Ok::<_, QueueError>(recoverable_restores(reader)?)
            })
            .await
    }

    pub(super) async fn apply_files(
        &self,
        files: &CheckpointFiles,
        identity: &RestoreIdentity,
        point: &Checkpoint,
        plan: &mut PreparedFiles,
    ) -> Result<FilesPutBack, QueueError> {
        if self.queue.releases.is_closed() {
            return Err(QueueError::Stopped);
        }
        let progress = SaveProgress {
            service: self,
            identity,
        };
        let result = match self.queue.refuse_unchangeable(point.session_id).await {
            Ok(()) => files
                .apply_files(point, plan, &progress)
                .await
                .map_err(|error| {
                    // An unconfirmed write still owns its accepted receipt and draft.
                    sidekicks_ipc::domain_error::DomainError::new(
                        error.to_string(),
                        RefusalCode::SessionRestoreFailed,
                    )
                    .with_source(error)
                })?,
            Err(error) => {
                let failure = SessionRestoreFailure {
                    code: queue_refusal(&error),
                    reason: reason_of(&error),
                };
                match plan.outcome() {
                    FilesPutBack::Partial { outcome, .. } | FilesPutBack::Restored(outcome) => {
                        FilesPutBack::Partial { outcome, failure }
                    }
                    FilesPutBack::Failed(_) => FilesPutBack::Failed(failure),
                }
            }
        };
        Ok(result)
    }

    pub(super) async fn resume_files(
        &self,
        identity: &RestoreIdentity,
        request: &SessionRestoreRequest,
        files: &CheckpointFiles,
        cut: Option<&RecordedCut>,
    ) -> Result<Option<ResumedFiles>, UndoError> {
        let session = identity.session_id;
        let proof = identity.clone();
        let Some(mut pending) = self
            .queue
            .pool
            .read(ReadLength::Short, move |reader| {
                Ok::<_, QueueError>(proof.pending_files(reader)?)
            })
            .await?
        else {
            return Ok(None);
        };
        let key = &identity.key;
        let files_only = request.scope == SessionRestoreScope::Files;
        let point = &pending.checkpoint;
        if point.session_id != session
            || !pending.plan.matches(
                point,
                &request.include_also_changed,
                &request.compared_files,
            )
            || files_only != cut.is_none()
            || cut.is_some_and(|saved| saved.checkpoint != *point)
        {
            return Err(UndoError::PendingCut);
        }
        let sequence = point.stop_sequence();
        let lead = self.read_lead(session).await?;
        let stops = self
            .read_stops(session, sequence)
            .await
            .map_err(|error| UndoError::Stops(Box::new(error)))?;
        let changed = pending.superseded
            || live_turn(lead.as_ref()).is_some()
            || stops != UndoStopSet::default()
            || cut.is_some_and(|saved| saved.is_lead_turn_started_since);
        // Already verified paths are never revisited. A user could have changed
        // one during the interruption, so do not start an edit against them.
        let had_completed = pending.plan.has_completed();
        let prior = pending.result;
        let mut confirmed = true;
        // A completed path list cannot prove the checkout passed final verification.
        // A saved aggregate is authoritative unless a retry can still improve it.
        let result = if let Some(result) =
            prior.filter(|_| changed || !pending.plan.requires_retry())
        {
            result
        } else if changed {
            match pending.plan.outcome() {
                FilesPutBack::Restored(outcome) => FilesPutBack::Partial {
                    outcome,
                    failure: SessionRestoreFailure {
                        code: RefusalCode::SessionRestoreFailed,
                        reason: NonEmptyText::new(
                            "The restored files could not be verified".to_owned(),
                        )
                        .expect("a fixed cause"),
                    },
                },
                incomplete => incomplete,
            }
        } else {
            let result = self
                .apply_files(files, identity, point, &mut pending.plan)
                .await?;
            if let Err(error) = self.record_files(identity.clone(), result.clone()).await {
                tracing::warn!(%session, %error, "saving the file result with the final receipt");
                confirmed = false;
            }
            result
        };
        let may_resend = if let Some(edit) = cut.and_then(|saved| saved.resend.as_ref()) {
            let id = key.clone();
            let staged = self
                .queue
                .pool
                .read(ReadLength::Short, move |reader| {
                    Ok::<_, QueueError>(read_staged_resend(reader, session, &id)?)
                })
                .await?;
            confirmed
                && !had_completed
                && cut.is_some_and(|saved| matches!(saved.cursor_result, Some(Ok(()))))
                && staged.is_some_and(|kept| {
                    !kept.is_sent && kept.refusal.is_none() && kept.resend == *edit
                })
        } else {
            false
        };
        Ok(Some(ResumedFiles {
            sequence,
            result,
            changed,
            may_resend,
        }))
    }
}

impl RunQueue {
    /// Retry only the same receipt write, never the file or provider operation.
    pub(in crate::service::undo) async fn save_restore(
        &self,
        statement: WriteStatement,
    ) -> Result<(), WriteError> {
        let mut waits = RETRY_WAITS.into_iter().take(3);
        loop {
            let Err(error) = self.writer.write(vec![statement.clone()]).await else {
                return Ok(());
            };
            let Some(wait) = waits
                .next()
                .filter(|_| !self.releases.is_closed() && database_busy(&error))
            else {
                return Err(error);
            };
            sleep(wait).await;
        }
    }

    /// A restart before rollback leaves only the reserved edit. Return it with a final
    /// receipt and notification so a repeated press can neither cut nor send it.
    pub(in crate::service) async fn return_interrupted_edit(
        &self,
        staged: &StagedResend,
    ) -> Result<(), QueueError> {
        let session_id = staged.session_id;
        let failure = SessionRestoreFailure {
            code: RefusalCode::SessionRestoreFailed,
            reason: NonEmptyText::new(
                "Undo was interrupted before the conversation changed".to_owned(),
            )
            .expect("a fixed cause"),
        };
        let mut result = restore_outcome(
            SessionRestoreScope::ConversationAndFiles,
            Some(Err(failure.clone())),
            Some(FilesPutBack::Failed(failure)),
        );
        if let SessionRestoreOutcome::RestoreFinished { resend, .. } = &mut result {
            *resend = Some(SessionRestoreResendState::Returned);
        }
        let receipt = SessionRestoreCompletedPayload {
            session_id,
            target: staged.target.clone(),
            snapshot_name: NonEmptyText::new("Before the edited message".to_owned())
                .expect("a fixed name"),
            result,
        };
        let mut waits = RETRY_WAITS.into_iter().take(3);
        loop {
            let attempt = self
                .complete_restore(
                    &staged.undo_key,
                    receipt.clone(),
                    interrupted_receipt_statement(staged, &receipt.result),
                    Some(staged),
                )
                .await;
            let Err(error) = attempt else { return Ok(()) };
            let Some(wait) = waits.next().filter(|_| database_busy(&error)) else {
                return Err(error);
            };
            sleep(wait).await;
        }
    }

    /// The final receipt, its event, the edit's disposition and retirement of
    /// obsolete versions must always survive or roll back together.
    pub(in crate::service) async fn complete_restore(
        &self,
        key: &ClientUuid,
        receipt: SessionRestoreCompletedPayload,
        record: WriteStatement,
        staged: Option<&StagedResend>,
    ) -> Result<(), QueueError> {
        let session_id = receipt.session_id;
        let mut statements = vec![record];
        if let Some(staged) = staged {
            statements.extend(return_staged_resend_statements(staged, &WireInstant::now()));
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
            statements.extend(retire_cut_statements(session_id, key));
        }
        let event = SessionEvent::SessionRestoreCompleted(receipt);
        let draft =
            SessionEventDraft::of_session(session_id, &event).map_err(QueueRecordError::from)?;
        self.recorder
            .append_all(vec![draft], statements)
            .await
            .map_err(QueueRecordError::from)?;
        Ok(())
    }
}
