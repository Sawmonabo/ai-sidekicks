//! `machine.folder.list`: one folder's folders for another device's folder chooser, each marked
//! when it is a repository's own top level.

use std::sync::Arc;

use futures::FutureExt as _;
use sidekicks_contracts::repo::folders::{
    MachineFolderListRequest, MachineFolderNativePathRequest, RepoMountRootResolutionReason,
};
use sidekicks_contracts::repo::methods::{MachineFolderList, MachineFolderNativePath};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::workflow::run::id::WorkflowRunId;
use sidekicks_ipc::registry::{
    HandlerContext, HandlerError, MethodRegistryBuilder, RegistrationError,
};
use sidekicks_store::database::connection::read_pool::{
    DatabaseReadError, DatabaseReadPool, ReadLength,
};
use sidekicks_workspace::folder::list::{FolderListService, NativeFolder};
use sidekicks_workspace::repo::errors::RepoRefusal;
use sidekicks_workspace::working_folder::{WorkingFolderReadError, read_working_folder};

use crate::ipc::handlers::repo::diff::workflow_folder;

/// Register folder listing and native path resolution on the local service.
pub(crate) fn register_machine_folders(
    registry: &mut MethodRegistryBuilder,
    (folders, reads): (Arc<FolderListService>, Arc<DatabaseReadPool>),
) -> Result<(), RegistrationError> {
    let native = Arc::clone(&folders);
    registry.register::<MachineFolderNativePath, _>(
        move |request: MachineFolderNativePathRequest, _context: HandlerContext| {
            let native = Arc::clone(&native);
            let reads = Arc::clone(&reads);
            async move {
                let (folder, recheck) = match &request {
                    MachineFolderNativePathRequest::Project { .. } => (None, None),
                    MachineFolderNativePathRequest::Session {
                        session_id, review, ..
                    } => {
                        let run = review
                            .as_ref()
                            .and_then(|origin| origin.checkout.workflow_run_id);
                        (
                            native_folder(&reads, *session_id, run).await?,
                            review.as_ref().map(|_| (*session_id, run)),
                        )
                    }
                };
                let target = native
                    .native_path(request, folder.as_ref())
                    .await
                    .map_err(|error| HandlerError::Refused(error.into()))?;
                if let Some((session_id, run)) = recheck
                    && native_folder(&reads, session_id, run).await? != folder
                {
                    return Err(HandlerError::Refused(
                        RepoRefusal::RootResolutionFailed {
                            reason: RepoMountRootResolutionReason::NotReadable,
                            detail: None,
                        }
                        .into(),
                    ));
                }
                Ok(target)
            }
            .boxed()
        },
    )?;
    registry.register::<MachineFolderList, _>(
        move |request: MachineFolderListRequest, _context: HandlerContext| {
            let folders = Arc::clone(&folders);
            async move { Ok(folders.list(request).await?) }.boxed()
        },
    )
}

async fn native_folder(
    reads: &DatabaseReadPool,
    session_id: SessionId,
    run: Option<WorkflowRunId>,
) -> Result<Option<NativeFolder>, HandlerError> {
    let result = reads
        .read(ReadLength::Short, move |reader| {
            Ok::<_, DatabaseReadError>(match run {
                Some(run) => workflow_folder(reader, session_id, run)
                    .map(|folder| folder.map(NativeFolder::Workflow))
                    .map_err(WorkingFolderReadError::from),
                None => read_working_folder(reader, &session_id)
                    .map(|folder| Some(NativeFolder::Session(folder))),
            })
        })
        .await
        .map_err(|error| HandlerError::Internal(Box::new(error)))?;
    result.map_err(|error| match error {
        WorkingFolderReadError::Refused(refusal) => refusal.into(),
        error @ WorkingFolderReadError::Database(_) => HandlerError::Internal(Box::new(error)),
    })
}
