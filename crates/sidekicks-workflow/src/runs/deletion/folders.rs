//! Select the original host and guest folders before deleting a run. Only a committed
//! deletion can prune refs or remove files. Retries share the same holds and removal.

use std::error::Error;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use sidekicks_contracts::daemon::lifecycle::DAEMON_STOP_DRAIN_BOUND_MS;
use sidekicks_contracts::place::Place;
use sidekicks_contracts::workflow::run::id::WorkflowRunId;
use sidekicks_platforms::wsl::{self, WritePolicy};
use sidekicks_std::file::run_on_blocking_thread;
use sidekicks_store::data_folder::removal::RemovalRoot;
use sidekicks_store::data_folder::workflow_run_folder;
use sidekicks_store::database::writer::DatabaseWriter;
use sidekicks_store::events::session::append_lock::SESSION_APPEND_LOCK;
use sidekicks_workspace::git::turn_snapshot::folder_work::{CaptureDrain, CaptureHold};
use sidekicks_workspace::git::turn_snapshot::repack::{CapturePacking, OwnerFoldersHold};
use sidekicks_workspace::git::turn_snapshot::retention::{RunContextKey, RunContextRow};
use sidekicks_workspace::git::turn_snapshot::service::prune::{
    RunContextReadError, TurnSnapshotPruneOutcome,
};

use super::owed::RunFolderRemoval;
use super::{
    RunDeletionFailures, RunGuard, RunToDelete, WorkflowRunDeletion, WorkflowRunDeletionError,
    refused_statement_index,
};

const DRAIN_BOUND: Duration = Duration::from_millis(DAEMON_STOP_DRAIN_BOUND_MS);

type Drain = Arc<(Arc<CaptureHold>, CaptureDrain)>;
type Context = Result<Option<RunContextRow>, RunContextReadError>;

/// The run whose event will be appended and the selection that survives it.
pub(super) struct SelectedRun {
    pub(super) run: RunToDelete,
    pub(super) owed: RunFolderRemoval,
}

impl WorkflowRunDeletion {
    // The session shared hold always precedes run drains. A busy or unreadable run
    // stays available for a later delete without excluding its bulk peers.
    async fn select_runs(
        &self,
        runs: Vec<RunToDelete>,
        failures: &mut RunDeletionFailures,
    ) -> io::Result<(Vec<SelectedRun>, Option<Drain>)> {
        let first = runs.first().expect("a delete has at least one run");
        let data = self.data_folder.path();
        let session = tokio::time::timeout(
            DRAIN_BOUND,
            CaptureHold::session(&self.pool, data, first.session_id),
        )
        .await??;
        let mut selected = Vec::with_capacity(runs.len());
        let mut drain: Option<CaptureDrain> = None;
        for run in runs {
            let folder = run.folder(data);
            let admission = async {
                if let Some(drain) = &mut drain {
                    drain.drain_run(folder).await;
                } else {
                    drain = Some(CaptureHold::drain_owner(data, folder).await?);
                }
                Ok::<_, io::Error>(())
            };
            let ready = tokio::time::timeout(DRAIN_BOUND, admission)
                .await
                .map_err(io::Error::from)
                .and_then(|result| result);
            if let Err(error) = ready {
                failures.push(WorkflowRunDeletionError::Drain(error));
                continue;
            }
            match RunFolderRemoval::select(
                &self.data_folder,
                &self.packing,
                run.session_id,
                run.definition_id,
                run.workflow_run_id,
                run.place.as_ref(),
            )
            .await
            {
                Ok(owed) => selected.push(SelectedRun { run, owed }),
                Err(error) => failures.push(WorkflowRunDeletionError::Drain(error)),
            }
        }
        Ok((selected, drain.map(|drain| Arc::new((session, drain)))))
    }

    /// Commit only eligible runs, leaving refused runs and their folders untouched.
    pub(super) async fn delete_still_removable_runs(
        &self,
        runs: Vec<RunToDelete>,
        guard: RunGuard<'_>,
        failures: &mut RunDeletionFailures,
    ) -> Result<Vec<WorkflowRunId>, WorkflowRunDeletionError> {
        let (mut runs, drain) = self.select_runs(runs, failures).await?;
        let Some(drain) = drain else {
            return Ok(Vec::new());
        };
        while let Some((last, earlier)) = runs.split_last() {
            let error = match self.delete_runs(earlier, last, guard, failures).await {
                Ok(()) => break,
                Err(error) => error,
            };
            // The guards come first, one per run. A changed selection after
            // the session guard also disqualifies only its own run.
            match refused_statement_index(&error) {
                Some(index) if index < runs.len() => {
                    if matches!(guard, RunGuard::Deletable) {
                        return Err(self.refusal(last.run.workflow_run_id).await);
                    }
                    runs.remove(index);
                }
                Some(index) if index > runs.len() && index <= 2 * runs.len() => {
                    runs.remove(index - runs.len() - 1);
                    failures.push(error);
                }
                Some(_) | None => return Err(error),
            }
        }
        let mut deleted = Vec::with_capacity(runs.len());
        for SelectedRun { run, owed } in runs {
            deleted.push(run.workflow_run_id);
            if let Err((folder, removal)) = owed
                .remove(
                    &self.data_folder,
                    &self.packing,
                    &self.writer,
                    Arc::clone(&drain),
                    Some(run.context),
                )
                .await
            {
                failures.push(WorkflowRunDeletionError::FolderLeft { folder, removal });
            }
        }
        Ok(deleted)
    }
}

impl RunFolderRemoval {
    /// A session may itself have been purged since this standalone delete.
    /// Its owner hold still orders cleanup against an overlapping purge.
    pub(super) async fn retry(
        self,
        data: &RemovalRoot,
        packing: &Arc<CapturePacking>,
        writer: &Arc<DatabaseWriter>,
    ) -> io::Result<()> {
        if self.storage.host.is_none()
            && let Some((place, _)) = &self.storage.guest
            && !wsl::is_live(packing.spawner(), place)
        {
            return Ok(());
        }
        let folder = workflow_run_folder(data.path(), &self.definition, &self.run);
        let session = CaptureHold::session_owner(data.path(), self.session)?;
        let drain =
            tokio::time::timeout(DRAIN_BOUND, CaptureHold::drain_owner(data.path(), folder))
                .await??;
        let owner = workflow_run_folder(Path::new(""), &self.definition, &self.run);
        wsl::confirm_writes(packing.spawner(), Some(&owner)).await?;
        self.remove(data, packing, writer, Arc::new((session, drain)), None)
            .await
            .map_err(|(_, error)| error)
    }

    async fn hold_original<'a>(
        &self,
        packing: &'a CapturePacking,
        data: &RemovalRoot,
        folder: &Path,
    ) -> io::Result<Option<OwnerFoldersHold<'a>>> {
        let Some(original) = self.storage.host.clone() else {
            return Ok(None);
        };
        let held = packing.hold_owner_folders(data, folder).await?;
        let selected = held.owner.clone();
        run_on_blocking_thread(move || selected.require_run(&original)).await?;
        Ok(Some(held))
    }

    async fn remove(
        self,
        root: &RemovalRoot,
        packing: &Arc<CapturePacking>,
        writer: &Arc<DatabaseWriter>,
        drain: Drain,
        context: Option<Context>,
    ) -> Result<(), (PathBuf, io::Error)> {
        let data = root.clone();
        let writer = Arc::clone(writer);
        let failed = workflow_run_folder(data.path(), &self.definition, &self.run);
        let work = packing.folder_work().clone();
        let packing = Arc::clone(packing);
        work.finish_removal(async move {
            let _drain = drain;
            let folder = workflow_run_folder(data.path(), &self.definition, &self.run);
            let failure = |error| (folder.clone(), error);
            let held = self.hold_original(&packing, &data, &folder).await;
            let policy = if context.is_some() {
                WritePolicy::AllowBoot
            } else {
                WritePolicy::RunningOnly
            };
            // A move can wait for this session's append lock before publishing
            // its new names. Pruning can wait for that move, so hold only the
            // capture drain and packing locks through the foreground prune.
            if let (Ok(Some(held)), Some(context)) = (&held, context) {
                {
                    let _append = SESSION_APPEND_LOCK.acquire(self.session).await;
                    self.check(&writer).await.map_err(failure)?;
                }
                let run_key = RunContextKey::from(self.run);
                let place = self
                    .storage
                    .guest
                    .as_ref()
                    .map(|(place, _)| Place::Wsl(place.clone()));
                if let TurnSnapshotPruneOutcome::Skipped {
                    reason,
                    cause: Some(error),
                } = packing
                    .prune_snapshots_for_run(place.as_ref(), run_key, held, context)
                    .await
                {
                    tracing::warn!(
                        %run_key, ?reason, error = &error as &(dyn Error + 'static),
                        "the run's snapshot refs could not be pruned before folder removal"
                    );
                }
            }
            let _append = SESSION_APPEND_LOCK.acquire(self.session).await;
            self.check(&writer).await.map_err(failure)?;
            self.remove_selected(&packing, &folder, held, policy, Some(&writer))
                .await
        })
        .await
        .map_err(|error| (failed, error))?
    }

    /// Remove this purge's own selection under its continuing capture drain.
    /// The session stays marked for purge until both disks confirm removal.
    pub async fn purge(
        self,
        data: &RemovalRoot,
        packing: &CapturePacking,
        writer: &DatabaseWriter,
    ) -> io::Result<WorkflowRunId> {
        let folder = workflow_run_folder(data.path(), &self.definition, &self.run);
        let held = self.hold_original(packing, data, &folder).await;
        let _append = SESSION_APPEND_LOCK.acquire(self.session).await;
        self.check_purge(writer).await?;
        self.remove_selected(packing, &folder, held, WritePolicy::AllowBoot, None)
            .await
            .map_err(|(_, error)| error)?;
        Ok(self.run)
    }

    // Never reopen a completed disk for a partial retry. A stopped guest
    // keeps its proof but need not delay removal of host captures.
    async fn remove_selected(
        &self,
        packing: &CapturePacking,
        folder: &Path,
        held: io::Result<Option<OwnerFoldersHold<'_>>>,
        policy: WritePolicy,
        progress: Option<&DatabaseWriter>,
    ) -> Result<(), (PathBuf, io::Error)> {
        let failure = |error| (folder.to_owned(), error);
        if self.storage.host.is_some() {
            packing.forget_owner(folder).await;
        }
        let owner = workflow_run_folder(Path::new(""), &self.definition, &self.run);
        wsl::confirm_writes(packing.spawner(), Some(&owner))
            .await
            .map_err(failure)?;
        let host = match held {
            Ok(Some(held)) => {
                let original = self
                    .storage
                    .host
                    .clone()
                    .expect("a host selection has a proof");
                held.owner.remove_recorded_run(original).await
            }
            Ok(None) => Ok(()),
            Err(error) => Err(failure(error)),
        };
        let guest = match &self.storage.guest {
            None => Ok(true),
            Some((place, _))
                if policy == WritePolicy::RunningOnly
                    && !wsl::is_live(packing.spawner(), place) =>
            {
                Ok(false)
            }
            Some((place, original)) => wsl::write_request::<()>(
                packing.spawner(),
                place,
                &owner,
                &crate::wsl::Request::RemoveFolder(self.definition, self.run),
                Some(original),
                policy,
            )
            .await
            .map(|()| true)
            .map_err(failure),
        };
        if let Some(writer) = progress {
            self.finish(writer, host.is_ok(), matches!(guest, Ok(true)))
                .await
                .map_err(failure)?;
        }
        host?;
        guest?;
        Ok(())
    }
}

/// The test Git runner and its actual capture packing and folder holds.
#[cfg(test)]
pub(crate) fn test_packing() -> Arc<CapturePacking> {
    use sidekicks_workspace::git::turn_snapshot::capture::GitFloorReports;

    let git = sidekicks_workspace::git::process::test_git_runner();
    Arc::new(CapturePacking::new(
        git,
        Arc::new(GitFloorReports::default()),
    ))
}
