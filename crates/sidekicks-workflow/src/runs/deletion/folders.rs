//! A run owns both its captures and its working files. Pruning after the write keeps a refused
//! delete from removing refs and lets the sweep reclaim their objects if folder removal fails.

use std::io;
use std::path::PathBuf;

use sidekicks_workspace::git::turn_snapshot::repack::CapturePacking;
use sidekicks_workspace::git::turn_snapshot::retention::RunContextKey;
use sidekicks_workspace::git::turn_snapshot::service::prune::TurnSnapshotPruneOutcome;

use super::{RunToDelete, WorkflowRunDeletion};

impl WorkflowRunDeletion {
    /// Removes the refs before the folder, so a failed removal leaves no run behind to pin them.
    pub(super) async fn remove_files(&self, run: RunToDelete) -> Result<(), (PathBuf, io::Error)> {
        let folder = run.folder(&self.data_folder);
        let run_key = RunContextKey::from(run.workflow_run_id);
        let pruned = self
            .snapshots
            .prune_snapshots_for_run(run.place.as_ref(), run_key, &folder, run.context)
            .await;
        if let TurnSnapshotPruneOutcome::Skipped {
            reason,
            cause: Some(error),
        } = pruned
        {
            tracing::warn!(%run_key, ?reason, %error, "the run's snapshot refs could not be pruned before folder removal");
        }
        remove_captured_run_folder(
            self.snapshots.packing(),
            folder,
            run.place.as_ref(),
            run.definition_id,
            run.workflow_run_id,
        )
        .await
    }
}

/// Removes a run's folder and the workflow's runs folder when that leaves it empty.
/// Returns the folder left behind and the reason for the failure.
pub(crate) async fn remove_run_folder(folder: PathBuf) -> Result<(), (PathBuf, io::Error)> {
    match tokio::fs::remove_dir_all(&folder).await {
        Ok(()) => {}
        Err(removal) if removal.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(removal) => return Err((folder, removal)),
    }
    let runs_folder = folder
        .parent()
        .expect("a run's folder sits in its workflow's runs folder")
        .to_path_buf();
    match tokio::fs::remove_dir(&runs_folder).await {
        Ok(()) => Ok(()),
        // Another run of the workflow still has its folder there, or another removal took it.
        Err(removal)
            if matches!(
                removal.kind(),
                io::ErrorKind::DirectoryNotEmpty | io::ErrorKind::NotFound
            ) =>
        {
            Ok(())
        }
        Err(removal) => Err((runs_folder, removal)),
    }
}

/// Removes an ended run's folder and its snapshot refs and objects under the same holds that
/// pack and sweep them. Returns the folder left behind and the reason when removal fails.
pub async fn remove_captured_run_folder(
    packing: &CapturePacking,
    folder: PathBuf,
    place: Option<&sidekicks_contracts::place::Place>,
    definition: sidekicks_contracts::workflow::definition::document::WorkflowDefinitionId,
    run: sidekicks_contracts::workflow::run::id::WorkflowRunId,
) -> Result<(), (PathBuf, io::Error)> {
    if let Some(place) = sidekicks_workspace::wsl::distribution_place(place) {
        sidekicks_platforms::wsl::request::<()>(
            packing.spawner(),
            place,
            &crate::wsl::Request::RemoveFolder(definition, run),
        )
        .await
        .map_err(|error| (folder.clone(), error))?;
    }
    let _held = packing
        .hold_owner_folders(&folder)
        .await
        .map_err(|error| (folder.clone(), error))?;
    remove_run_folder(folder.clone()).await?;
    packing.forget_owner(&folder);
    Ok(())
}

#[cfg(test)]
use sidekicks_store::database::connection::read_pool::DatabaseReadPool;
#[cfg(test)]
use sidekicks_workspace::git::turn_snapshot::service::TurnSnapshotService;
#[cfg(test)]
use std::sync::Arc;

/// The test database's snapshot service, sharing the same packing holds as its pruner.
#[cfg(test)]
pub(crate) fn test_snapshot_service(pool: Arc<DatabaseReadPool>) -> Arc<TurnSnapshotService> {
    use sidekicks_std::keyed_lock::KeyedLock;
    use sidekicks_workspace::git::turn_snapshot::capture::GitFloorReports;

    let git = sidekicks_workspace::git::process::test_git_runner();
    let reports = Arc::new(GitFloorReports::default());
    let packing = Arc::new(CapturePacking::new(git.clone(), Arc::clone(&reports)));
    Arc::new(TurnSnapshotService::new(
        git,
        pool,
        Arc::new(KeyedLock::new()),
        packing,
        reports,
    ))
}
