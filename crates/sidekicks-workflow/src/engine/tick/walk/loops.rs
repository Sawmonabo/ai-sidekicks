//! The walk advances a loop only on settlement, so retry and replay see the same cursor.

use std::collections::HashMap;
use std::sync::Arc;

use sidekicks_contracts::workflow::definition::document::WorkflowNodeId;
use sidekicks_contracts::workflow::run::step::record::{WorkflowStepKey, WorkflowStepSource};

use super::{LiveStep, RunWalk, WalkTurn};
use crate::kinds::flow::loop_items::LoopPass;

impl RunWalk {
    /// Shares only the active cursors with steps dispatched this turn.
    pub(crate) fn loop_passes(&self) -> HashMap<WorkflowNodeId, Arc<LoopPass>> {
        self.loops
            .iter()
            .map(|(&place, (pass, _))| (self.graph.node(place).id.clone(), Arc::clone(pass)))
            .collect()
    }

    /// Follows disabled nodes to the source that actually stores the items.
    pub(super) fn stored_source<'a>(
        &'a self,
        mut source: Option<&'a WorkflowStepSource>,
    ) -> Option<&'a WorkflowStepSource> {
        while let Some((skip, passed)) =
            source.and_then(|skip| Some((skip, self.passed_on.get(&skip.execution_index.get())?)))
        {
            source = passed.as_ref().filter(|_| skip.output_index.get() == 0);
        }
        source
    }

    /// A batch originates at the entry. The collected items originate at successive body returns.
    pub(crate) fn output_sources(
        &self,
        step: &WorkflowStepKey,
        lengths: &[usize],
        sources: Vec<Option<WorkflowStepSource>>,
    ) -> Vec<Option<WorkflowStepSource>> {
        let place = self.graph.place(&step.node_id);
        if !self.graph.node(place).keeps_batches {
            return sources;
        }
        let source = self
            .stored_source(sources.first().and_then(Option::as_ref))
            .cloned();
        let Some((pass, _)) = self.loops.get(&place) else {
            return vec![source];
        };
        if self
            .graph
            .node(place)
            .loop_output
            .and_then(|output| lengths.get(output))
            .is_some_and(|&length| length > 0)
        {
            vec![Some(pass.entry.clone())]
        } else {
            pass.returned
                .iter()
                .cloned()
                .map(Some)
                .chain([source])
                .collect()
        }
    }

    /// A node run reaches a target inside a loop on its first batch. Neither an actual
    /// return from a sibling nor an empty return at flush may start a second batch.
    pub(super) fn stops_after_first_batch(&self, place: usize) -> bool {
        self.sealed
            .is_some_and(|target| target == place || self.graph.is_in_loop_body(target, place))
    }

    /// Saves the cursor of an ongoing loop and drops it on completion.
    pub(super) fn advance_loop(&mut self, step: &LiveStep, lengths: &[usize]) {
        let place = step.place;
        let node = self.graph.node(place);
        let Some(output) = node.loop_output else {
            return;
        };
        if !node.keeps_batches || self.stops_after_first_batch(place) {
            return;
        }
        let count = lengths.get(output).copied().unwrap_or_default();
        if count == 0 {
            self.loops.remove(&place);
            return;
        }
        let source = self
            .stored_source(step.sources.first().and_then(Option::as_ref))
            .cloned();
        if let Some((pass, _)) = self.loops.get_mut(&place) {
            let pass = Arc::make_mut(pass);
            pass.next_index += count;
            pass.returned.extend(source);
        } else if let Some(entry) = source {
            let pass = LoopPass {
                entry,
                next_index: count,
                returned: Vec::new(),
            };
            self.loops
                .insert(place, (Arc::new(pass), step.lineage.clone()));
        }
    }

    /// A body can filter out a whole batch before reaching its return edge. Once every feed has
    /// settled, resume the innermost such loop with an empty return.
    pub(super) fn continue_empty_loop(&mut self, turn: &mut WalkTurn) {
        let Some((&place, (_, lineage))) = self.loops.iter().find(|(place, _)| {
            !self
                .loops
                .keys()
                .any(|&other| self.graph.is_in_loop_body(other, **place))
        }) else {
            return;
        };
        let lineage = lineage.clone();
        let step = self.take_ready_step(place);
        let run_index = self.rounds[place].next_run_index;
        self.rounds[place].next_run_index += 1;
        self.ready(place, step, run_index, vec![None], lineage, turn);
    }
}
