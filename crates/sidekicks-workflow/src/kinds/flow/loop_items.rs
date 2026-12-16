//! A loop pass holds references into the run's existing outputs. It never copies an unused tail.

use std::sync::Arc;

use serde_json::{Map, Value};
use sidekicks_contracts::workflow::definition::item::{WorkflowItem, WorkflowPairedItems};
use sidekicks_contracts::workflow::run::step::record::WorkflowStepSource;

use super::{StepContext, StepFailure, StepOutcome, fail, paired};
use crate::expressions::lineage::StepOutputs;

/// The loop's position after the last settled batch, reconstructed in the same order on replay.
#[derive(Clone)]
pub(crate) struct LoopPass {
    /// The original list.
    pub(crate) entry: WorkflowStepSource,
    /// The first item not yet sent to the body.
    pub(crate) next_index: usize,
    /// Each earlier return from the body, in pass order.
    pub(crate) returned: Vec<WorkflowStepSource>,
}

/// A snapshot of the cursor and the items it addresses at the start of a pass.
pub(crate) struct LoopBatch {
    /// The last settled position of this node.
    pub(crate) pass: Arc<LoopPass>,
    /// Prior outputs of this run.
    pub(crate) outputs: Arc<StepOutputs>,
    /// Whether only the first item of each input is in use.
    pub(crate) execute_once: bool,
}

impl LoopBatch {
    fn items(&self, source: &WorkflowStepSource) -> &[WorkflowItem] {
        let items = self.outputs.source_items(source);
        if self.execute_once {
            &items[..items.len().min(1)]
        } else {
            items
        }
    }
}

/// Emits a batch or, only on the call after the last batch, the accumulated returns.
pub(super) fn batch(
    context: &StepContext,
    params: &Map<String, Value>,
    inputs: Vec<Vec<WorkflowItem>>,
) -> Result<StepOutcome, StepFailure> {
    let size = params
        .get("batchSize")
        .map_or(Some(1), Value::as_u64)
        .and_then(|size| usize::try_from(size).ok())
        .filter(|size| *size > 0)
        .ok_or_else(|| fail("Batch size must be a whole number of at least 1."))?;
    if context
        .graph_param("reset")
        .is_some_and(|value| !value.is_boolean())
    {
        return Err(fail("Reset must be on or off."));
    }
    let mut current = inputs.into_iter().next().unwrap_or_default();
    let (mut batch, start) = if let Some(previous) = &context.loop_batch {
        let start = previous.pass.next_index;
        let entry = previous.items(&previous.pass.entry);
        if start >= entry.len() {
            let mut done = Vec::new();
            for (input, source) in previous.pass.returned.iter().enumerate() {
                let mut returned = previous.items(source).to_vec();
                pair(&mut returned, 0, Some(input));
                done.append(&mut returned);
            }
            pair(&mut current, 0, Some(previous.pass.returned.len()));
            done.append(&mut current);
            return Ok(StepOutcome::Outputs(vec![done, vec![]]));
        }
        (
            entry[start..entry.len().min(start.saturating_add(size))].to_vec(),
            start,
        )
    } else {
        current.truncate(size);
        (current, 0)
    };
    pair(&mut batch, start, None);
    Ok(StepOutcome::Outputs(vec![vec![], batch]))
}

fn pair(items: &mut [WorkflowItem], start: usize, input: Option<usize>) {
    for (index, item) in items.iter_mut().enumerate() {
        item.paired_item = Some(WorkflowPairedItems::One(paired(start + index, input)));
    }
}
