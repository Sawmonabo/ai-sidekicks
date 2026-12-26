//! Workflow snapshots use the run's recorded checkout and its own capture folder, including the
//! tree at the end of a cancellation wave, which has no ref.

use std::sync::Arc;

use futures::future::BoxFuture;
use jiff::Timestamp;
use sidekicks_contracts::place::Place;
use sidekicks_contracts::repo::git_reads::GitObjectId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::workflow::definition::document::WorkflowDefinitionId;
use sidekicks_contracts::workflow::run::id::WorkflowRunId;
use sidekicks_session::run::checkout::{
    read_command_checkout, read_run_checkout, read_workflow_run_session,
};
use sidekicks_store::data_folder::removal::RemovalRoot;
use sidekicks_store::data_folder::{session_storage_folder, workflow_run_folder};
use sidekicks_store::database::connection::read_pool::{
    DatabaseReadError, DatabaseReadPool, ReadLength,
};
use sidekicks_workflow::engine::files::WorkflowFileWrites;
use sidekicks_workflow::engine::ports::{
    FinishProcessCapture, PortError, ProcessCaptures, RunSnapshotPoints,
    WorkflowRunSnapshotPointRequest,
};
use sidekicks_workspace::git::turn_snapshot::capture::CheckoutCaptureInput;
use sidekicks_workspace::git::turn_snapshot::command_capture::CommandCaptureService;
use sidekicks_workspace::git::turn_snapshot::folder_work::CaptureHold;
use sidekicks_workspace::git::turn_snapshot::refs::RunSnapshotPoint;
use sidekicks_workspace::git::turn_snapshot::repack::CapturePacking;
use sidekicks_workspace::git::turn_snapshot::retention::RunContextKey;
use sidekicks_workspace::git::turn_snapshot::service::{
    CheckoutTreeOutcome, TurnSnapshotCaptureInput, TurnSnapshotCaptureOutcome, TurnSnapshotService,
};

#[derive(Debug, thiserror::Error)]
enum RunSnapshotPointError {
    #[error("the database could not be read")]
    ReadUnreached(#[from] DatabaseReadError),
    #[error("the workflow run's checkout could not be read")]
    CheckoutUnread(#[from] rusqlite::Error),
    #[error("the workflow run no longer owns this folder")]
    RunMissing,
    #[error("the workflow run's snapshot {snapshot_ref} was not written: {cause}")]
    CaptureFailed { snapshot_ref: String, cause: String },
    #[error("the canceled branches' checkout could not be captured: {0}")]
    WaveFailed(String),
}

/// Takes a workflow run's points through the same service that captures each agent turn.
#[derive(Clone)]
pub(super) struct WorkflowRunSnapshotPoints {
    /// The same scratch index and object storage used for an agent's commands.
    pub(super) captures: Arc<CommandCaptureService>,
    /// Keeps objects borrowed by command captures.
    pub(super) packing: Arc<CapturePacking>,
    /// The service that owns each capture folder's snapshot refs.
    pub(super) snapshots: Arc<TurnSnapshotService>,
    /// The pool from which the run's immutable checkout binding is read.
    pub(super) reads: Arc<DatabaseReadPool>,
    /// The daemon's data folder, where each workflow run owns a folder.
    pub(super) data_folder: RemovalRoot,
}

impl WorkflowRunSnapshotPoints {
    async fn checkout(
        &self,
        definition_id: WorkflowDefinitionId,
        run_id: WorkflowRunId,
    ) -> Result<Option<(Option<Place>, CheckoutCaptureInput, Arc<CaptureHold>)>, PortError> {
        let folder = workflow_run_folder(self.data_folder.path(), &definition_id, &run_id);
        let hold = CaptureHold::owner(self.data_folder.path(), &folder)?;
        let (session, checkout) = self
            .reads
            .read(
                ReadLength::Short,
                move |reader| -> Result<_, RunSnapshotPointError> {
                    let session = read_workflow_run_session(reader, run_id, definition_id)?
                        .ok_or(RunSnapshotPointError::RunMissing)?;
                    Ok((session, read_run_checkout(reader, run_id.into())?))
                },
            )
            .await?;
        // A failed purge can leave the checkout intact. Once admitted, the
        // run's own hold keeps the purge waiting through the last pack.
        let _session = CaptureHold::session(&self.reads, self.data_folder.path(), session).await?;
        if checkout.is_some() {
            let root = self.data_folder.clone();
            let path = folder.clone();
            let admission = Arc::clone(&hold);
            self.packing
                .folder_work()
                .finish_capture(Arc::clone(&hold), async move {
                    root.ensure_run(path, admission).await
                })
                .await??;
        }
        Ok(checkout.map(|checkout| {
            let input = checkout.capture(folder, Timestamp::now());
            (checkout.place, input, hold)
        }))
    }
}

impl RunSnapshotPoints for WorkflowRunSnapshotPoints {
    fn take(
        &self,
        request: WorkflowRunSnapshotPointRequest,
    ) -> BoxFuture<'static, Result<(), PortError>> {
        let service = self.clone();
        Box::pin(async move {
            let WorkflowRunSnapshotPointRequest {
                definition_id,
                workflow_run_id,
                point,
            } = request;
            let Some((place, checkout, hold)) =
                service.checkout(definition_id, workflow_run_id).await?
            else {
                return Ok(());
            };
            let input = TurnSnapshotCaptureInput {
                checkout,
                point: RunSnapshotPoint::WorkflowRun {
                    workflow_run_id,
                    point,
                },
            };
            let snapshots = Arc::clone(&service.snapshots);
            match service
                .packing
                .folder_work()
                .finish_capture(Arc::clone(&hold), async move {
                    snapshots
                        .capture_turn_snapshot(place.as_ref(), &input, hold)
                        .await
                })
                .await?
            {
                TurnSnapshotCaptureOutcome::Captured { .. }
                | TurnSnapshotCaptureOutcome::AlreadyCaptured { .. } => Ok(()),
                TurnSnapshotCaptureOutcome::Failed {
                    snapshot_ref,
                    cause,
                    ..
                } => Err(RunSnapshotPointError::CaptureFailed {
                    snapshot_ref,
                    cause,
                }
                .into()),
            }
        })
    }

    fn capture_wave(
        &self,
        definition_id: WorkflowDefinitionId,
        workflow_run_id: WorkflowRunId,
    ) -> BoxFuture<'_, Result<Option<GitObjectId>, PortError>> {
        Box::pin(async move {
            let Some((place, checkout, hold)) =
                self.checkout(definition_id, workflow_run_id).await?
            else {
                return Ok(None);
            };
            let snapshots = Arc::clone(&self.snapshots);
            match self
                .packing
                .folder_work()
                .finish_capture(hold, async move {
                    snapshots
                        .capture_checkout_tree(place.as_ref(), workflow_run_id, &checkout)
                        .await
                })
                .await?
            {
                CheckoutTreeOutcome::Captured { tree, .. } => Ok(Some(tree)),
                CheckoutTreeOutcome::Failed { cause, .. } => {
                    Err(RunSnapshotPointError::WaveFailed(cause).into())
                }
            }
        })
    }
}

impl ProcessCaptures for WorkflowRunSnapshotPoints {
    fn begin(
        &self,
        session_id: SessionId,
        step: sidekicks_contracts::workflow::run::step::record::WorkflowStepKey,
        writes: WorkflowFileWrites,
    ) -> BoxFuture<'_, Result<FinishProcessCapture, PortError>> {
        Box::pin(async move {
            let run_id = step.workflow_run_id;
            let hold =
                CaptureHold::session(&self.reads, self.data_folder.path(), session_id).await?;
            let checkout = self
                .reads
                .read(ReadLength::Short, move |reader| {
                    Ok::<_, PortError>(read_command_checkout(
                        reader,
                        session_id,
                        RunContextKey::from(run_id),
                    )?)
                })
                .await?;
            let Some(checkout) = checkout else {
                let window = writes.step_process(run_id, None);
                let finish: FinishProcessCapture = Box::new(move || {
                    Box::pin(async move {
                        drop(window);
                        Ok(())
                    })
                });
                return Ok(finish);
            };
            let input = checkout.capture(
                session_storage_folder(self.data_folder.path(), &session_id),
                Timestamp::now(),
            );
            let place = checkout.place;
            let captures = Arc::clone(&self.captures);
            let (before, place, mut input) = self
                .packing
                .folder_work()
                .finish_capture(hold, async move {
                    let before = captures.capture_before(place.as_ref(), &input).await;
                    (before, place, input)
                })
                .await?;
            let before = before
                .map_err(|step| format!("Could not capture files before the step ({step:?})."))?;
            input.source = before.source.clone();
            let window = writes.step_process(
                run_id,
                Some((place.clone(), input.source.checkout_root.clone())),
            );
            let captures = Arc::clone(&self.captures);
            let packing = Arc::clone(&self.packing);
            let reads = Arc::clone(&self.reads);
            let data = self.data_folder.clone();
            let finish: FinishProcessCapture = Box::new(move || {
                Box::pin(async move {
                    // The process between these two captures may need to stop
                    // before a purge can drain. Never hold admission across it.
                    let hold = CaptureHold::session(&reads, data.path(), session_id).await?;
                    let work = packing.folder_work().clone();
                    work.finish_capture(hold, async move {
                        input.captured_at = Timestamp::now();
                        let after = captures
                            .capture_after(
                                place.as_ref(),
                                &input,
                                &before.tree,
                                &before.evidence,
                                before.shadow_paths(),
                            )
                            .await;
                        let recorded = match &after {
                            Ok(after) => window.finish(&after.changes, Some(&step.node_id)).await,
                            Err(_) => Ok(()),
                        };
                        drop(window);
                        let location = place
                            .as_ref()
                            .map(|place| (place, input.owner_folder.as_path()));
                        packing.pack(location, &before.objects).await;
                        let after = after.map_err(|step| {
                            format!("Could not capture files after the step ({step:?}).")
                        })?;
                        packing.pack(location, &after.capture.objects).await;
                        recorded
                    })
                    .await?
                })
            });
            Ok(finish)
        })
    }
}
