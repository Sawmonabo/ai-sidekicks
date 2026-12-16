//! A timer resumes and completes in one turn, passing its stored input on exactly once.

use sidekicks_contracts::workflow::run::status::{WorkflowStepStatus, WorkflowWaitCause};

use super::RunTurn;
use crate::engine::tick::live_runs::LiveRun;
use crate::engine::tick::node_settings::{execute_once_inputs, shape_outputs};
use crate::engine::tick::{StepReport, StepReportKind, StepSettlement};
use crate::kinds::flow::wait::pass_through;

/// Turns the matching due report into the timer's completion. Late and duplicate reports do
/// nothing, as do reports of a spent account, whose own resume starts its agent again.
pub(super) fn complete_timer(live: &mut LiveRun, turn: &mut RunTurn, report: &mut StepReport) {
    let StepReportKind::ResumeDue { resume_at } = &report.kind else {
        return;
    };
    let index = report.step.execution_index.get();
    let Some(waiting) = live.steps.get(&index) else {
        return;
    };
    if live.ending.is_some()
        || waiting.is_winding_down
        || waiting.wait_cause != Some(WorkflowWaitCause::Timer)
        || waiting.resume_at.as_ref() != Some(resume_at)
    {
        return;
    }
    let node = &live.scope.nodes[&report.step.node_id];
    let mut outputs = pass_through(execute_once_inputs(node, waiting.inputs.clone()));
    let lengths = [outputs.first().map_or(0, Vec::len)];
    shape_outputs(node, &lengths, &mut outputs);
    turn.commit
        .resume_step(&report.step, None, WorkflowWaitCause::Timer, &report.at);
    live.move_step(index, WorkflowStepStatus::Running, None);
    report.kind = StepReportKind::Settled(StepSettlement::Completed {
        publication: None,
        outputs,
        cost: None,
        log_lines: Vec::new(),
        run_variables: std::collections::BTreeMap::new(),
    });
}
