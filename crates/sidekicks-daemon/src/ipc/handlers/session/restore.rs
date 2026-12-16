//! Session undo preview and restore over the queue and the session's checkpoint store.

use std::sync::Arc;

use futures::FutureExt as _;
use sidekicks_contracts::method::Method as _;
use sidekicks_contracts::session::restore::{
    SessionRestore, SessionRestorePreview, SessionRestorePreviewRequest, SessionRestoreRequest,
};
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_ipc::registry::{
    HandlerContext, HandlerError, MethodRegistryBuilder, RegistrationError,
};
use sidekicks_queue::service::undo::order::{UndoError, UndoService};
use sidekicks_session::checkpoints::put_back::CheckpointFiles;
use sidekicks_session::run::engine::undo::RollbackCompanions;

/// Both calls use the same queue, captures and checkout locks.
pub(crate) struct RestoreMethods {
    /// Serializes restore attempts per session.
    pub(crate) undo: Arc<UndoService>,
    /// Reads and restores the files in the queue's reach.
    pub(crate) files: Arc<CheckpointFiles>,
}

/// Registers the dry run and the undo. A duplicate method fails the start.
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
    registry.register::<SessionRestore, _>(
        move |request: SessionRestoreRequest, context: HandlerContext| {
            let restore = Arc::clone(&restore);
            async move {
                let device = context.calling_device(SessionRestore::DESCRIPTOR.method)?;
                restore
                    .undo
                    .restore(
                        request,
                        device,
                        Arc::clone(&restore.files),
                        RollbackCompanions::default(),
                    )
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
