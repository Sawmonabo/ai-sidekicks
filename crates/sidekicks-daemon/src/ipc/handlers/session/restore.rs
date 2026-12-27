//! Session undo preview and restore over the queue and the session's checkpoint store.

use std::sync::Arc;

use futures::FutureExt as _;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::method::Method as _;
use sidekicks_contracts::session::restore::{
    SessionRestore, SessionRestorePreview, SessionRestorePreviewRequest, SessionRestoreReceipt,
    SessionRestoreReceiptRequest, SessionRestoreReceiptResponse, SessionRestoreRequest,
};
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_ipc::registry::{
    HandlerContext, HandlerError, MethodRegistryBuilder, RegistrationError,
};
use sidekicks_queue::service::undo::order::{UndoError, UndoService};
use sidekicks_recovery::divergence::{RecoveryDecisionError, RecoveryDecisions};
use sidekicks_session::checkpoints::put_back::CheckpointFiles;

use crate::ipc::handlers::run::recovery::RunRecovery;

/// The restore methods share the queue, captures and checkout locks.
pub(crate) struct RestoreMethods {
    undo: Arc<UndoService>,
    files: Arc<CheckpointFiles>,
    decisions: Arc<RecoveryDecisions>,
}

impl From<&RunRecovery> for RestoreMethods {
    fn from(recovery: &RunRecovery) -> Self {
        Self {
            undo: Arc::clone(&recovery.undo),
            files: Arc::clone(&recovery.files),
            decisions: Arc::clone(&recovery.decisions),
        }
    }
}

/// Registers the dry run, undo and receipt. A duplicate method fails the start.
pub(crate) fn register_restore(
    registry: &mut MethodRegistryBuilder,
    methods: RestoreMethods,
) -> Result<(), RegistrationError> {
    let restore = Arc::new(methods);
    let preview = Arc::clone(&restore);
    registry.register::<SessionRestorePreview, _>(
        move |request: SessionRestorePreviewRequest, _context: HandlerContext| {
            let preview = Arc::clone(&preview);
            async move {
                preview
                    .undo
                    .preview(request, &preview.files)
                    .await
                    .map_err(refusal)
            }
            .boxed()
        },
    )?;
    let receipt = Arc::clone(&restore);
    registry.register::<SessionRestoreReceipt, _>(
        move |request: SessionRestoreReceiptRequest, context: HandlerContext| {
            let receipt = Arc::clone(&receipt);
            async move {
                let device = context.calling_device(SessionRestoreReceipt::DESCRIPTOR.method)?;
                match request {
                    SessionRestoreReceiptRequest::Restore { request } => {
                        receipt.undo.receipt(&request, &device, None).await
                    }
                    SessionRestoreReceiptRequest::Recovery { question, undo } => {
                        // Resolution and restart both take the run before the session.
                        // Only the request recorded at the cut can identify this receipt.
                        let run = question.run_id;
                        let (_hold, saved) = match receipt
                            .decisions
                            .recorded_undo(run, question.question_id.receipt_key())
                            .await
                        {
                            Ok(recorded) => recorded,
                            Err(RecoveryDecisionError::Stale) => {
                                return Ok(SessionRestoreReceiptResponse::Absent {});
                            }
                            Err(error) => {
                                let code = match error {
                                    RecoveryDecisionError::NotFound => RefusalCode::SessionNotFound,
                                    _ => RefusalCode::SessionRestoreFailed,
                                };
                                return Err(HandlerError::Refused(
                                    DomainError::new("Couldn’t check undo", code)
                                        .with_source(error),
                                ));
                            }
                        };
                        receipt
                            .undo
                            .receipt(&saved, &device, Some((run, &undo)))
                            .await
                    }
                }
                .map_err(|error| {
                    let code = match error.refusal_code() {
                        RefusalCode::SessionNotFound => RefusalCode::SessionNotFound,
                        _ => RefusalCode::SessionRestoreFailed,
                    };
                    HandlerError::Refused(
                        DomainError::new(error.to_string(), code).with_source(error),
                    )
                })
            }
            .boxed()
        },
    )?;
    registry.register::<SessionRestore, _>(
        move |request: SessionRestoreRequest, context: HandlerContext| {
            let restore = Arc::clone(&restore);
            async move {
                let device = context.calling_device(SessionRestore::DESCRIPTOR.method)?;
                restore
                    .undo
                    .restore(request, device, Arc::clone(&restore.files), None)
                    .await
                    .map_err(refusal)
            }
            .boxed()
        },
    )
}

fn refusal(error: UndoError) -> HandlerError {
    HandlerError::Refused(
        DomainError::new(error.to_string(), error.refusal_code()).with_source(error),
    )
}
