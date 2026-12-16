//! A workflow run's snapshot points taken over the turn-snapshot service: the run's checkout, as
//! its execution context records it, captured into the run's own folder under the point's ref.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use futures::FutureExt as _;
use futures::future::BoxFuture;
use jiff::Timestamp;
use rusqlite::{Connection, named_params};
use sidekicks_contracts::git::local::WorkflowRunSnapshotPoint;
use sidekicks_contracts::workflow::definition::document::WorkflowDefinitionId;
use sidekicks_contracts::workflow::run::id::WorkflowRunId;
use sidekicks_session::run::checkout::{RunCheckout, read_run_checkout};
use sidekicks_store::data_folder::workflow_run_folder;
use sidekicks_store::database::connection::read_pool::{
    DatabaseReadError, DatabaseReadPool, ReadLength,
};
use sidekicks_store::database::stored_column::text_column;
use sidekicks_workflow::engine::ports::{
    PortError, RunSnapshotPoints, WorkflowRunSnapshotPointRequest,
};
use sidekicks_workspace::git::turn_snapshot::capture::CheckoutCaptureInput;
use sidekicks_workspace::git::turn_snapshot::refs::RunSnapshotPoint;
use sidekicks_workspace::git::turn_snapshot::retention::RunContextKey;
use sidekicks_workspace::git::turn_snapshot::service::{
    TurnSnapshotCaptureInput, TurnSnapshotCaptureOutcome, TurnSnapshotService,
};

// The workflow a run belongs to, whose folder holds the run's own folder.
const SELECT_RUN_DEFINITION_SQL: &str = "SELECT version.definition_id
  FROM workflow_runs AS run
  JOIN workflow_versions AS version ON version.id = run.workflow_version_id
 WHERE run.id = @workflow_run_id";

/// Why a workflow run's point was not taken.
#[derive(Debug, thiserror::Error)]
pub(crate) enum RunSnapshotPointError {
    /// The read never reached a connection.
    #[error("the database could not be read")]
    ReadUnreached(#[from] DatabaseReadError),
    /// The run's checkout or its workflow could not be read.
    #[error("the workflow run's checkout could not be read")]
    CheckoutUnread(#[from] rusqlite::Error),
    /// The capture did not complete.
    #[error("the workflow run's snapshot {snapshot_ref} was not written: {cause}")]
    CaptureFailed {
        /// The ref the point would have been written to.
        snapshot_ref: String,
        /// The failure in one line, with its causes.
        cause: String,
    },
}

/// Takes a workflow run's start, pause and end points over the turn-snapshot service, each into the
/// run's own folder; a run with no execution context captures nothing.
#[expect(
    dead_code,
    reason = "the workflow engine's composition, which builds the points and hands them to the tick"
)]
pub(crate) struct WorkflowRunSnapshotPoints {
    /// The service each point is captured through.
    snapshots: Arc<TurnSnapshotService>,
    /// The pool a run's checkout and definition are read through.
    reads: Arc<DatabaseReadPool>,
    /// The daemon's data folder, under which each run keeps its own folder.
    data_folder: PathBuf,
}

#[expect(
    dead_code,
    reason = "the workflow engine's composition, which builds the points and hands them to the tick"
)]
impl WorkflowRunSnapshotPoints {
    /// Points captured through `snapshots`, reading each run's checkout through `reads`, into the
    /// run folders under `data_folder`.
    pub(crate) fn new(
        snapshots: Arc<TurnSnapshotService>,
        reads: Arc<DatabaseReadPool>,
        data_folder: PathBuf,
    ) -> Self {
        Self {
            snapshots,
            reads,
            data_folder,
        }
    }
}

impl RunSnapshotPoints for WorkflowRunSnapshotPoints {
    fn take(
        &self,
        request: WorkflowRunSnapshotPointRequest,
    ) -> BoxFuture<'static, Result<(), PortError>> {
        let snapshots = Arc::clone(&self.snapshots);
        let reads = Arc::clone(&self.reads);
        let data_folder = self.data_folder.clone();
        let WorkflowRunSnapshotPointRequest {
            workflow_run_id,
            point,
            ..
        } = request;
        async move {
            take_point(&snapshots, &reads, &data_folder, workflow_run_id, point)
                .await
                .map_err(PortError::from)
        }
        .boxed()
    }
}

// Captures `point` of run `workflow_run_id`'s checkout, answering once the ref is written; the pack
// follows on the service's own folder work, off the run's path.
async fn take_point(
    snapshots: &TurnSnapshotService,
    reads: &DatabaseReadPool,
    data_folder: &Path,
    workflow_run_id: WorkflowRunId,
    point: WorkflowRunSnapshotPoint,
) -> Result<(), RunSnapshotPointError> {
    let Some((checkout, definition_id)) = reads
        .read(ReadLength::Short, move |reader| {
            read_point_checkout(reader, workflow_run_id)
        })
        .await?
    else {
        return Ok(());
    };
    let input = TurnSnapshotCaptureInput {
        checkout: CheckoutCaptureInput {
            owner_folder: workflow_run_folder(data_folder, &definition_id, &workflow_run_id),
            is_plain: checkout.is_plain,
            execution_root: checkout.execution_root,
            checkout_root: checkout.checkout_root,
            lineage_id: checkout.lineage_id,
            captured_at: Timestamp::now(),
        },
        point: RunSnapshotPoint::WorkflowRun {
            workflow_run_id,
            point,
        },
    };
    match snapshots
        .capture_turn_snapshot(checkout.place.as_ref(), &input)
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
        }),
    }
}

// The run's checkout and its workflow, on one connection; `None` for a run in a chat's folder or
// with no folder, which has no execution context. A context with no run row fails the read.
fn read_point_checkout(
    reader: &Connection,
    workflow_run_id: WorkflowRunId,
) -> Result<Option<(RunCheckout, WorkflowDefinitionId)>, RunSnapshotPointError> {
    let Some(checkout) = read_run_checkout(reader, RunContextKey::from(workflow_run_id))? else {
        return Ok(None);
    };
    let definition_id = reader
        .prepare_cached(SELECT_RUN_DEFINITION_SQL)?
        .query_row(
            named_params! { "@workflow_run_id": workflow_run_id.text().as_str() },
            |row| text_column(row, 0, |text| WorkflowDefinitionId::new(&text)),
        )?;
    Ok(Some((checkout, definition_id)))
}
