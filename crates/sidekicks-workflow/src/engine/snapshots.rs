//! Snapshot failures belong to the execution context, which stays readable after the run ends.

use sidekicks_contracts::git::local::WorkflowRunSnapshotPoint;
use sidekicks_contracts::wire::text::ComposedText;
use sidekicks_contracts::workflow::definition::document::WorkflowDefinitionId;
use sidekicks_contracts::workflow::run::id::WorkflowRunId;
use sidekicks_contracts::workflow::run::snapshot::{WorkflowRunEpoch, WorkflowRunPauseNumber};
use sidekicks_contracts::workflow::run::step::record::{WorkflowStepKey, WorkflowStepReviewPause};
use sidekicks_std::error_description::describe_error;
use sidekicks_store::database::statement::{StatementBindings, WriteStatement, text_binding};

use super::ports::{PortError, RunSnapshotPoints, WorkflowRunSnapshotPointRequest};

/// Captures the last state before the ending releases the checkout. A failure goes in the same
/// transaction as the ending, so the review always has the reason it cannot open.
pub(super) async fn end_point(
    snapshots: &dyn RunSnapshotPoints,
    definition_id: WorkflowDefinitionId,
    workflow_run_id: WorkflowRunId,
    epoch: WorkflowRunEpoch,
) -> Option<WriteStatement> {
    let request = WorkflowRunSnapshotPointRequest {
        definition_id,
        workflow_run_id,
        point: WorkflowRunSnapshotPoint::End { epoch },
    };
    snapshots
        .take(request)
        .await
        .err()
        .map(|error| capture_fault(workflow_run_id, &error))
}

/// Stores a pause by the step's execution index, so a missed pause does not mask a good end point.
pub(super) fn pause_point(
    step: &WorkflowStepKey,
    epoch: WorkflowRunEpoch,
    pause_number: WorkflowRunPauseNumber,
    result: &Result<(), PortError>,
) -> WriteStatement {
    let review = match result {
        Ok(()) => WorkflowStepReviewPause::Pinned {
            epoch,
            pause_number,
        },
        Err(error) => WorkflowStepReviewPause::Missing {
            reason: ComposedText::new(describe_error(&**error))
                .expect("a capture failure names its cause"),
        },
    };
    WriteStatement {
        sql: "UPDATE run_execution_contexts
              SET review_pauses_json = json_set(review_pauses_json, @step, json(@review))
              WHERE run_id = @run_id"
            .into(),
        bindings: StatementBindings::Named(vec![
            text_binding("@run_id", step.workflow_run_id.text().as_str()),
            text_binding("@step", &format!(r#"$."{}""#, step.execution_index.get())),
            text_binding(
                "@review",
                &serde_json::to_string(&review).expect("a pause writes as JSON"),
            ),
        ]),
        expected_row_count: None,
    }
}

/// Keeps the first reason a point could not be taken, even when the end point fails as well.
pub(super) fn capture_fault(run_id: WorkflowRunId, error: &PortError) -> WriteStatement {
    WriteStatement {
        sql: "UPDATE run_execution_contexts SET point_capture_error = @error
              WHERE run_id = @run_id AND point_capture_error IS NULL"
            .into(),
        bindings: StatementBindings::Named(vec![
            text_binding("@run_id", run_id.text().as_str()),
            text_binding("@error", &describe_error(&**error)),
        ]),
        expected_row_count: None,
    }
}
