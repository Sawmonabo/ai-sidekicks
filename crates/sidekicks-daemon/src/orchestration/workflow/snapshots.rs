//! Workflow snapshots use the run's recorded checkout and its own capture folder, including the
//! tree at the end of a cancellation wave, which has no ref.

use std::path::PathBuf;
use std::sync::Arc;

use futures::future::BoxFuture;
use jiff::Timestamp;
use sidekicks_contracts::place::Place;
use sidekicks_contracts::repo::git_reads::GitObjectId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::workflow::definition::document::WorkflowDefinitionId;
use sidekicks_contracts::workflow::run::id::WorkflowRunId;
use sidekicks_session::run::checkout::{read_command_checkout, read_run_checkout};
use sidekicks_store::data_folder::session_storage_folder;
use sidekicks_store::data_folder::workflow_run_folder;
use sidekicks_store::database::connection::read_pool::{
    DatabaseReadError, DatabaseReadPool, ReadLength,
};
use sidekicks_workflow::engine::files::WorkflowFileWrites;
use sidekicks_workflow::engine::ports::{FinishProcessCapture, ProcessCaptures};
use sidekicks_workflow::engine::ports::{
    PortError, RunSnapshotPoints, WorkflowRunSnapshotPointRequest,
};
use sidekicks_workspace::git::turn_snapshot::capture::CheckoutCaptureInput;
use sidekicks_workspace::git::turn_snapshot::command_capture::CommandCaptureService;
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
    pub(super) data_folder: PathBuf,
}

impl WorkflowRunSnapshotPoints {
    async fn checkout(
        &self,
        definition_id: WorkflowDefinitionId,
        run_id: WorkflowRunId,
    ) -> Result<Option<(Option<Place>, CheckoutCaptureInput)>, RunSnapshotPointError> {
        let checkout = self
            .reads
            .read(ReadLength::Short, move |reader| {
                read_run_checkout(reader, RunContextKey::from(run_id))
                    .map_err(RunSnapshotPointError::from)
            })
            .await?;
        Ok(checkout.map(|checkout| {
            let input = CheckoutCaptureInput {
                owner_folder: workflow_run_folder(&self.data_folder, &definition_id, &run_id),
                is_plain: checkout.is_plain,
                execution_root: checkout.execution_root,
                checkout_root: checkout.checkout_root,
                lineage_id: checkout.lineage_id,
                captured_at: Timestamp::now(),
            };
            (checkout.place, input)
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
            let Some((place, checkout)) = service.checkout(definition_id, workflow_run_id).await?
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
            match service
                .snapshots
                .capture_turn_snapshot(place.as_ref(), &input)
                .await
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
            let Some((place, checkout)) = self.checkout(definition_id, workflow_run_id).await?
            else {
                return Ok(None);
            };
            match self
                .snapshots
                .capture_checkout_tree(place.as_ref(), workflow_run_id, &checkout)
                .await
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
            let mut input = CheckoutCaptureInput {
                owner_folder: session_storage_folder(&self.data_folder, &session_id),
                is_plain: checkout.is_plain,
                execution_root: checkout.execution_root,
                checkout_root: checkout.checkout_root,
                lineage_id: checkout.lineage_id,
                captured_at: Timestamp::now(),
            };
            let place = checkout.place;
            let before = self
                .captures
                .capture_before(place.as_ref(), &input)
                .await
                .map_err(|step| format!("Could not capture files before the step ({step:?})."))?;
            let window = writes.step_process(run_id, Some(before.checkout_real_path.clone()));
            let captures = Arc::clone(&self.captures);
            let packing = Arc::clone(&self.packing);
            let finish: FinishProcessCapture = Box::new(move || {
                Box::pin(async move {
                    input.captured_at = Timestamp::now();
                    let after = captures
                        .capture_after(place.as_ref(), &input, &before.tree)
                        .await;
                    let recorded = match &after {
                        Ok(after) => {
                            window
                                .finish(
                                    &after.capture.checkout_real_path,
                                    &after.changes,
                                    Some(&step.node_id),
                                )
                                .await
                        }
                        Err(_) => Ok(()),
                    };
                    drop(window);
                    packing.pack(place.as_ref(), &before.objects).await;
                    let after = after.map_err(|step| {
                        format!("Could not capture files after the step ({step:?}).")
                    })?;
                    packing.pack(place.as_ref(), &after.capture.objects).await;
                    recorded
                })
            });
            Ok(finish)
        })
    }
}
