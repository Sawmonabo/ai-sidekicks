//! A run owns both its captures and its working files. Pruning after the write keeps a refused
//! delete from removing refs and lets the sweep reclaim their objects if folder removal fails.

use std::error::Error;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use sidekicks_contracts::daemon::lifecycle::DAEMON_STOP_DRAIN_BOUND_MS;
use sidekicks_contracts::place::Place;
use sidekicks_contracts::workflow::definition::document::WorkflowDefinitionId;
use sidekicks_contracts::workflow::run::id::WorkflowRunId;
use sidekicks_platforms::wsl::{self, WritePolicy};
use sidekicks_store::data_folder::workflow_run_folder;
#[cfg(test)]
use sidekicks_store::database::connection::read_pool::DatabaseReadPool;
use sidekicks_workspace::git::turn_snapshot::folder_work::{CaptureDrain, CaptureHold};
use sidekicks_workspace::git::turn_snapshot::repack::CapturePacking;
use sidekicks_workspace::git::turn_snapshot::retention::RunContextKey;
#[cfg(test)]
use sidekicks_workspace::git::turn_snapshot::service::TurnSnapshotService;
use sidekicks_workspace::git::turn_snapshot::service::prune::TurnSnapshotPruneOutcome;
use sidekicks_workspace::wsl::distribution_place;

use super::{RunToDelete, WorkflowRunDeletion};

impl WorkflowRunDeletion {
    // Take the session shared before its runs so a purge cannot acquire them
    // in a different order. Bulk callers supply one session in run ID order.
    pub(super) async fn drain_captures(
        &self,
        runs: &[RunToDelete],
    ) -> io::Result<(Arc<CaptureHold>, CaptureDrain)> {
        let (first, rest) = runs.split_first().expect("a delete has at least one run");
        tokio::time::timeout(Duration::from_millis(DAEMON_STOP_DRAIN_BOUND_MS), async {
            let data = &self.data_folder;
            let session = CaptureHold::session(&self.pool, data, first.session_id).await?;
            let mut drain = CaptureHold::drain_owner(data, first.folder(data)).await?;
            for run in rest {
                drain.drain_run(run.folder(data)).await;
            }
            for run in runs {
                let owner = run.folder(Path::new(""));
                wsl::confirm_writes(self.snapshots.packing().spawner(), Some(&owner)).await?;
            }
            Ok((session, drain))
        })
        .await?
    }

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
            tracing::warn!(
                %run_key, ?reason, error = &error as &(dyn Error + 'static),
                "the run's snapshot refs could not be pruned before folder removal"
            );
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

/// Removes an ended run's folder while the caller holds its capture drain.
/// Returns the folder left behind and the reason when removal fails.
pub async fn remove_captured_run_folder(
    packing: &CapturePacking,
    folder: PathBuf,
    place: Option<&Place>,
    definition: WorkflowDefinitionId,
    run: WorkflowRunId,
) -> Result<(), (PathBuf, io::Error)> {
    // Admission is drained and the run was deleted or its session marked for purge.
    // A failed listing or removal cannot leave a live owner for packing to wait on.
    let held = packing.hold_owner_folders(&folder).await;
    packing.forget_owner(&folder).await;
    let _held = held.map_err(|error| (folder.clone(), error))?;
    if let Some(place) = distribution_place(place) {
        // Pruning may have sent a reclaim mark whose reply was lost.
        let owner = workflow_run_folder(Path::new(""), &definition, &run);
        wsl::confirm_writes(packing.spawner(), Some(&owner))
            .await
            .map_err(|error| (folder.clone(), error))?;
        wsl::write_request::<()>(
            packing.spawner(),
            place,
            &owner,
            &crate::wsl::Request::RemoveFolder(definition, run),
            None::<&()>,
            WritePolicy::AllowBoot,
        )
        .await
        .map_err(|error| (folder.clone(), error))?;
    }
    remove_run_folder(folder).await
}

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
