//! The public output list returns one entry per finished agent or human execution. It reads
//! neither step inputs and logs nor the bytes of any stored artifact.

use std::sync::LazyLock;

use rusqlite::named_params;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::workflow::run::id::WorkflowRunId;
use sidekicks_contracts::workflow::run::status::WorkflowStepStatus;
use sidekicks_contracts::workflow::run::step::methods::{
    WorkflowStepOutput, WorkflowStepOutputListResponse, WorkflowStepOutputs,
};
use sidekicks_contracts::workflow::run::step::record::WorkflowPayloadRef;
use sidekicks_store::database::stored_column::{closed_word, safe_int_column, text_column};

use super::{WorkflowRunStore, WorkflowRunStoreError};
use crate::not_found::WorkflowNotFound;

// Keep the run's row even when it has no matching step, distinguishing an empty list from a
// missing run. Each execution's own version determines which nodes are agent or human steps.
static OUTPUTS_SQL: LazyLock<String> = LazyLock::new(|| {
    let succeeded = <&'static str>::from(WorkflowStepStatus::Succeeded);
    let failed = <&'static str>::from(WorkflowStepStatus::Failed);
    format!(
        "SELECT step.node_id, step.execution_index, step.status, step.finished_at, step.output_ref
       FROM workflow_runs AS run
       LEFT JOIN workflow_steps AS step
         ON step.workflow_run_id = run.id AND step.status IN ('{succeeded}', '{failed}')
        AND step.node_id IN (
          SELECT json_extract(node.value, '$.id')
            FROM workflow_versions AS version, json_each(version.definition_body, '$.nodes') AS node
           WHERE version.id = step.workflow_version_id
             AND (json_extract(node.value, '$.kind') GLOB 'agent.*'
               OR json_extract(node.value, '$.kind') GLOB 'human.*')
        )
      WHERE run.id = @run_id
      ORDER BY step.execution_index, step.attempt"
    )
});

impl WorkflowRunStore<'_> {
    /// Reads output summaries in execution order, refusing a run that no longer exists.
    pub(super) fn outputs(
        &self,
        workflow_run_id: WorkflowRunId,
    ) -> Result<WorkflowStepOutputListResponse, WorkflowRunStoreError> {
        let mut statement = self.reader.prepare_cached(&OUTPUTS_SQL)?;
        let mut rows =
            statement.query(named_params! {"@run_id":workflow_run_id.text().as_str()})?;
        let Some(first) = rows.next()? else {
            return Err(WorkflowNotFound::Run { workflow_run_id }.into());
        };
        let mut row = Some(first);
        let mut steps = Vec::new();
        while let Some(step) = row {
            if step.get::<_, Option<i64>>(1)?.is_none() {
                break;
            }
            let finished = text_column(step, 3, WireInstant::try_from)?;
            let payload = text_column(step, 4, |text| serde_json::from_str(&text))?;
            steps.push(WorkflowStepOutputs {
                node_id: text_column(step, 0, closed_word)?,
                execution_index: safe_int_column(step, 1)?,
                status: text_column(step, 2, closed_word)?,
                outputs: summaries(payload, finished),
            });
            row = rows.next()?;
        }
        Ok(WorkflowStepOutputListResponse { steps })
    }
}

fn summaries(payload: WorkflowPayloadRef, produced_at: WireInstant) -> Vec<WorkflowStepOutput> {
    let count = |number| {
        if number == 1 {
            "1 item".to_owned()
        } else {
            format!("{number} items")
        }
    };
    match payload {
        WorkflowPayloadRef::Artifact {
            artifact_id,
            item_count,
            ..
        } => vec![WorkflowStepOutput::ArtifactRef {
            artifact_id,
            summary: count(item_count.get()),
            produced_at,
        }],
        WorkflowPayloadRef::Inline { items } => {
            if items.is_empty() {
                return Vec::new();
            }
            let mut outputs = vec![WorkflowStepOutput::Inline {
                summary: count(items.len() as u64),
                produced_at: produced_at.clone(),
            }];
            for files in items.iter().filter_map(|item| item.binary.as_ref()) {
                for file in files.as_map().values() {
                    outputs.push(WorkflowStepOutput::ArtifactRef {
                        artifact_id: file.artifact_id,
                        summary: file.file_name.as_str().to_owned(),
                        produced_at: produced_at.clone(),
                    });
                }
            }
            outputs
        }
    }
}
