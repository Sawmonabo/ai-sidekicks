//! What follows a failed step: the end of its run for a failure that ends it, else a retry while
//! tries are left, else its node's `onError`, which parks the run or passes the step's input on;
//! and, on a park or an end, which of the run's other live steps stop.

use std::time::Duration;

use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::workflow::definition::document::{
    WorkflowNode, WorkflowNodeId, WorkflowNodeOnError,
};
use sidekicks_contracts::workflow::definition::item::{
    WorkflowItem, WorkflowPairedItem, WorkflowPairedItems, WorkflowStepError,
};
use sidekicks_contracts::workflow::kind::WorkflowNodeKindSpec;
use sidekicks_contracts::workflow::run::failures::{
    WorkflowStepTimedOutCause, WorkflowStepTimedOutDetails,
};
use sidekicks_contracts::workflow::run::step::events::WorkflowPhaseCancellationReason;
use sidekicks_contracts::workflow::run::step::record::WorkflowStepKey;
use tokio_util::sync::CancellationToken;

use crate::engine::tick::StepReport;
use crate::engine::tick::branch_cancellation::{BranchLoser, BranchWave, cancel_branches};
use crate::engine::tick::dispatch::error_members;
use crate::engine::tick::node_settings::{main_inputs, main_output_count, place_on_first_output};
use crate::kinds::{StepFailure, coded_step_error, uncoded_step_error};

/// The most tries the engine gives a step, whatever its node's `retry.maxTries` asks.
#[cfg_attr(not(test), expect(dead_code, reason = "the daemon's workflow engine"))]
pub(crate) const RETRY_TRIES_CEILING: u64 = 5;

/// The longest wait the engine leaves between two tries, whatever its node's `retry.waitMs` asks.
#[cfg_attr(not(test), expect(dead_code, reason = "the daemon's workflow engine"))]
pub(crate) const RETRY_WAIT_CEILING: Duration = Duration::from_millis(5_000);

/// The tries a node's step gets and the wait between them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(not(test), expect(dead_code, reason = "the daemon's workflow engine"))]
pub(crate) struct StepRetry {
    /// The tries, counted from 1.
    pub(crate) max_tries: u64,
    /// The wait before each new try.
    pub(crate) wait: Duration,
}

/// The tries `node`'s step gets: one with no wait when it sets no `retry`, else its `retry` held
/// under [`RETRY_TRIES_CEILING`] and [`RETRY_WAIT_CEILING`]. The clamp is the engine's; the
/// document's numbers are never trusted past it.
#[cfg_attr(not(test), expect(dead_code, reason = "the daemon's workflow engine"))]
pub(crate) fn step_retry(node: &WorkflowNode) -> StepRetry {
    match node.retry {
        None => StepRetry {
            max_tries: 1,
            wait: Duration::ZERO,
        },
        Some(retry) => StepRetry {
            max_tries: retry.max_tries.get().min(RETRY_TRIES_CEILING),
            wait: Duration::from_millis(retry.wait_ms.get()).min(RETRY_WAIT_CEILING),
        },
    }
}

/// What follows a failed step.
#[cfg_attr(not(test), expect(dead_code, reason = "the daemon's workflow engine"))]
pub(crate) enum StepFailureRoute {
    /// The step runs again as its next attempt, which the walk's retry numbers, after `wait`.
    Retry {
        /// The wait before it runs.
        wait: Duration,
    },
    /// The run parks: nothing new starts. Its siblings stop as [`RunStop::Park`].
    Park,
    /// The run ends, as the step's failure asked. Its siblings stop as [`RunStop::End`].
    End,
    /// The run goes on with the step's input passed on as its outputs.
    PassOn {
        /// The outputs, one list per main output, the error output last where the node has one.
        outputs: Vec<Vec<WorkflowItem>>,
    },
}

/// What follows `step`'s `failure` on `node`, a node of the kind `spec`, over `inputs`, one list
/// per input handle of `spec`: the run's end for a failure that ends it; else a retry while tries
/// are left, never for a decline; else what [`passed_on_outputs`] answers, or a park where
/// `onError` goes on past nothing.
#[cfg_attr(not(test), expect(dead_code, reason = "the daemon's workflow engine"))]
pub(crate) fn route_step_failure(
    node: &WorkflowNode,
    spec: &WorkflowNodeKindSpec,
    step: &WorkflowStepKey,
    failure: &StepFailure,
    inputs: &[Vec<WorkflowItem>],
) -> StepFailureRoute {
    match failure {
        StepFailure::EndsRun(_) => return StepFailureRoute::End,
        StepFailure::Crashed(_) => return StepFailureRoute::Park,
        StepFailure::Failed(_) | StepFailure::Declined { .. } => {}
    }
    let retry = step_retry(node);
    if matches!(failure, StepFailure::Failed(_)) && step.attempt.get() < retry.max_tries {
        return StepFailureRoute::Retry { wait: retry.wait };
    }
    match passed_on_outputs(node, spec, failure, inputs) {
        Some(outputs) => StepFailureRoute::PassOn { outputs },
        None => StepFailureRoute::Park,
    }
}

/// The outputs `node`'s `onError` gives `failure` over `inputs`, one list per input handle of
/// `spec`, when it goes on past it: `continue` passes the inputs' items on the first main output,
/// and `continueErrorOutput` sends them down the error output, after the kind's main outputs.
/// `None` for `stop` and an unset `onError`, which go on past nothing.
#[cfg_attr(not(test), expect(dead_code, reason = "the daemon's workflow engine"))]
pub(crate) fn passed_on_outputs(
    node: &WorkflowNode,
    spec: &WorkflowNodeKindSpec,
    failure: &StepFailure,
    inputs: &[Vec<WorkflowItem>],
) -> Option<Vec<Vec<WorkflowItem>>> {
    let main_output_count = main_output_count(spec.outputs.as_slice());
    match node.on_error {
        None | Some(WorkflowNodeOnError::Stop) => None,
        Some(WorkflowNodeOnError::Continue) => Some(place_on_first_output(
            passed_on_items(node, spec, failure, inputs),
            main_output_count,
        )),
        Some(WorkflowNodeOnError::ContinueErrorOutput) => {
            let mut outputs = vec![Vec::new(); main_output_count];
            outputs.push(passed_on_items(node, spec, failure, inputs));
            Some(outputs)
        }
    }
}

/// Every main input's items, input by input, each pointing at the input item it is and carrying
/// the step's error on `node`: on the one item of the first main input the error's item index
/// names, the input a per-item kind runs over, or on every item when it names none. A decline's
/// error names the decline and carries its words where the person typed any.
#[cfg_attr(not(test), expect(dead_code, reason = "the daemon's workflow engine"))]
fn passed_on_items(
    node: &WorkflowNode,
    spec: &WorkflowNodeKindSpec,
    failure: &StepFailure,
    inputs: &[Vec<WorkflowItem>],
) -> Vec<WorkflowItem> {
    let mut error = step_failure_error(&node.id, failure);
    let failed_item = error_members(&mut error).2.map(SafeInt::get);
    main_inputs(spec, inputs)
        .enumerate()
        .flat_map(|(input_index, items)| {
            items
                .iter()
                .enumerate()
                .map(move |(item_index, item)| (input_index, item_index, item))
        })
        .map(|(input_index, item_index, item)| {
            let is_failed = failed_item.is_none_or(|failed| {
                input_index == 0 && SafeInt::from_usize(item_index).get() == failed
            });
            WorkflowItem {
                json: item.json.clone(),
                binary: item.binary.clone(),
                paired_item: Some(WorkflowPairedItems::One(WorkflowPairedItem {
                    item: SafeInt::from_usize(item_index),
                    input: Some(SafeInt::from_usize(input_index)),
                })),
                error: is_failed.then(|| error.clone()),
            }
        })
        .collect()
}

/// The error `failure` records on the step of node `node_id`: its own, naming that node where it
/// names none, or for a decline one naming the decline and carrying its words where the person
/// typed any.
#[cfg_attr(not(test), expect(dead_code, reason = "the daemon's workflow engine"))]
pub(crate) fn step_failure_error(
    node_id: &WorkflowNodeId,
    failure: &StepFailure,
) -> WorkflowStepError {
    let mut error = match failure {
        StepFailure::Failed(error) | StepFailure::EndsRun(error) | StepFailure::Crashed(error) => {
            (**error).clone()
        }
        StepFailure::Declined { words, .. } => uncoded_step_error(match words {
            Some(words) => format!("The step was declined: {}", words.as_str()),
            None => "The step was declined".to_owned(),
        }),
    };
    error_members(&mut error)
        .1
        .get_or_insert_with(|| node_id.clone());
    error
}

/// The failure the run cap gives the step it cuts, `limit_ms` the cap: `workflow.step.timedOut`,
/// cause `runCap`, a failure that ends its run.
#[cfg_attr(not(test), expect(dead_code, reason = "the daemon's workflow engine"))]
pub(crate) fn run_cap_failure(limit_ms: SafeInt<1>) -> StepFailure {
    let details = WorkflowStepTimedOutDetails {
        cause: WorkflowStepTimedOutCause::RunCap,
        limit_ms,
    };
    StepFailure::EndsRun(Box::new(coded_step_error(
        RefusalCode::WorkflowStepTimedOut,
        "The run passed its time cap".to_owned(),
        serde_json::to_value(details).expect("the timed-out details write as JSON"),
        None,
    )))
}

/// The failure the restart's sweep gives `step`, which was running when the daemon stopped:
/// `workflow.step.crashed`, a failure that parks its run.
pub(crate) fn crashed_step_failure(step: &WorkflowStepKey) -> StepFailure {
    StepFailure::Crashed(Box::new(coded_step_error(
        RefusalCode::WorkflowStepCrashed,
        "The daemon stopped while the step ran".to_owned(),
        serde_json::json!({}),
        Some(step.node_id.clone()),
    )))
}

/// How a failure stops its run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(not(test), expect(dead_code, reason = "the daemon's workflow engine"))]
pub(crate) enum RunStop {
    /// The run parks and can be resumed.
    Park,
    /// The run ends.
    End,
}

/// Where one of the run's other live steps stands when a failure stops the run.
#[cfg_attr(not(test), expect(dead_code, reason = "the daemon's workflow engine"))]
pub(crate) enum SiblingState {
    /// The step runs, with its cancel.
    Running(CancellationToken),
    /// The step is in the entry line or held at the memory gate, with its cancel.
    Held(CancellationToken),
    /// The step waits on a person or on its agent run's spent account.
    Waiting,
}

/// One of the run's other live steps.
#[cfg_attr(not(test), expect(dead_code, reason = "the daemon's workflow engine"))]
pub(crate) struct RunSibling {
    /// The step.
    pub(crate) step: WorkflowStepKey,
    /// Where it stands.
    pub(crate) state: SiblingState,
}

/// What stopping a run's siblings answers.
#[cfg_attr(not(test), expect(dead_code, reason = "the daemon's workflow engine"))]
pub(crate) struct SiblingStop {
    /// A `Canceling` for each running sibling.
    pub(crate) reports: Vec<StepReport>,
    /// The running siblings, winding down as one wave, when there are any.
    pub(crate) wave: Option<BranchWave>,
    /// The waiting siblings canceled by an end; a park keeps them waiting.
    pub(crate) canceled_waits: Vec<WorkflowStepKey>,
}

/// Stops the run's live `siblings` when the run stops as `stop` for `reason`, `deciding` the step
/// the wave's event sits on: each running sibling winds down in one wave, each held one is
/// canceled at once and settles from its own driver, and a waiting one keeps waiting on a park
/// and is canceled on an end. The commit writes each canceled wait's `workflow.step.canceled` and
/// clears its live columns.
#[cfg_attr(not(test), expect(dead_code, reason = "the daemon's workflow engine"))]
pub(crate) fn stop_siblings(
    deciding: WorkflowStepKey,
    stop: RunStop,
    reason: WorkflowPhaseCancellationReason,
    siblings: Vec<RunSibling>,
) -> SiblingStop {
    let mut losers = Vec::new();
    let mut canceled_waits = Vec::new();
    for sibling in siblings {
        match sibling.state {
            SiblingState::Running(cancel) => losers.push(BranchLoser {
                step: sibling.step,
                is_running: true,
                cancel,
            }),
            SiblingState::Held(cancel) => losers.push(BranchLoser {
                step: sibling.step,
                is_running: false,
                cancel,
            }),
            SiblingState::Waiting => {
                if stop == RunStop::End {
                    canceled_waits.push(sibling.step);
                }
            }
        }
    }
    let (reports, wave) = cancel_branches(deciding, reason, losers);
    SiblingStop {
        reports,
        wave,
        canceled_waits,
    }
}
