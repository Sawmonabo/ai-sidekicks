//! Resume only files for which the original cut or files-only acceptance committed.
//! No new provider cut or stop is authorized by a saved plan.

use std::error::Error;

use futures::FutureExt as _;
use futures::future::BoxFuture;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::session::restore::{
    SessionRestoreFailure, SessionRestoreReceiptResponse, SessionRestoreRequest,
    SessionRestoreScope,
};
use sidekicks_contracts::trust_statement::DeviceId;
use sidekicks_session::checkpoints::put_back::{CheckpointFiles, FileProgress, PreparedFiles};
use sidekicks_session::checkpoints::resends::read_staged_resend;
use sidekicks_session::checkpoints::restore_cuts::{FilesPutBack, RecordedCut};
use sidekicks_session::checkpoints::store::Checkpoint;
use sidekicks_session::checkpoints::store::restores::{
    AcceptedRestore, RestoreIdentity, RestoreReceipt, recoverable_restores,
};
use sidekicks_store::database::connection::read_pool::ReadLength;

use super::outcome::{queue_refusal, reason_of};
use super::{UndoError, UndoService, UndoSteps, live_turn};
use crate::error::QueueError;
use crate::undo::UndoStopSet;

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
                .writer
                .write(vec![self.identity.save_files(files, index)?])
                .await?;
            Ok::<_, Box<dyn Error + Send + Sync>>(())
        }
        .boxed()
    }
}

impl UndoService {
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
            RestoreReceipt::Proceed => Ok(SessionRestoreReceiptResponse::Absent),
            RestoreReceipt::Finished(result) => {
                Ok(SessionRestoreReceiptResponse::Finished { result })
            }
            RestoreReceipt::Reserved | RestoreReceipt::Pending => {
                Ok(SessionRestoreReceiptResponse::Pending)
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
        files_only: bool,
    ) -> Result<FilesPutBack, QueueError> {
        let progress = SaveProgress {
            service: self,
            identity,
        };
        let result = match self.queue.refuse_unchangeable(point.session_id).await {
            Ok(()) => files.apply_files(point, plan, &progress).await,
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
        if files_only {
            self.queue
                .writer
                .write(vec![identity.record_files(&result)])
                .await?;
        }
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
        let prior = cut.and_then(|saved| saved.files.clone()).or(pending.result);
        let result = if changed || !pending.plan.requires_retry() {
            // Prefer newer verified progress over a report written before a crash.
            let current = pending.plan.outcome();
            match (prior, current) {
                (Some(previous @ FilesPutBack::Failed(_)), FilesPutBack::Failed(_)) => previous,
                (
                    Some(FilesPutBack::Partial { outcome, failure }),
                    FilesPutBack::Partial { outcome: now, .. },
                ) if outcome == now => FilesPutBack::Partial { outcome, failure },
                (_, current) => current,
            }
        } else {
            let result = self
                .apply_files(files, identity, point, &mut pending.plan, files_only)
                .await?;
            if !files_only {
                self.record_files(session, key.clone(), result.clone())
                    .await?;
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
            !had_completed && staged.is_some_and(|kept| !kept.is_sent && kept.resend == *edit)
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
