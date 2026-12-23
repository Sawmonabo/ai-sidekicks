//! `machine.folder.list`: one folder's folders for another device's folder chooser, each marked
//! when it is a repository's own top level.

use std::sync::Arc;

use futures::FutureExt as _;
use sidekicks_contracts::place::Place;
use sidekicks_contracts::repo::folders::{
    MachineFolderListRequest, MachineFolderNativePathRequest,
};
use sidekicks_contracts::repo::methods::{MachineFolderList, MachineFolderNativePath};
use sidekicks_ipc::registry::HandlerError;
use sidekicks_ipc::registry::{HandlerContext, MethodRegistryBuilder, RegistrationError};
use sidekicks_store::database::connection::read_pool::{
    DatabaseReadError, DatabaseReadPool, ReadLength,
};
use sidekicks_workspace::folder::list::FolderListService;
use sidekicks_workspace::working_folder::{WorkingFolderReadError, read_working_folder};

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
                let (place, path) = match request {
                    MachineFolderNativePathRequest::Project { place, path } => {
                        (Some(Place::Wsl(place)), path)
                    }
                    MachineFolderNativePathRequest::Session {
                        session_id,
                        path,
                        review,
                    } => {
                        let result = reads
                            .read(ReadLength::Short, move |reader| {
                                Ok::<_, DatabaseReadError>(read_working_folder(reader, &session_id))
                            })
                            .await
                            .map_err(|error| HandlerError::Internal(Box::new(error)))?;
                        let place = match result {
                            Ok(folder) if review.is_some() => {
                                return native
                                    .review_path(&folder, path)
                                    .await
                                    .map_err(|error| HandlerError::Refused(error.into()));
                            }
                            Ok(folder) => folder.place,
                            Err(WorkingFolderReadError::Refused(refusal)) => {
                                return Err(refusal.into());
                            }
                            Err(error) => return Err(HandlerError::Internal(Box::new(error))),
                        };
                        (place, path)
                    }
                };
                native
                    .native_path(place.as_ref(), path)
                    .await
                    .map_err(|error| HandlerError::Refused(error.into()))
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
