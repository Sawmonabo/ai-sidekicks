//! What a node's own settings do to the items around its executor: a pin replaces the run, an
//! execute-once node reads only its first items, a per-item kind runs once per item, the engine
//! fills the lineage a kind leaves unset, and an always-output node never outputs nothing.

use serde_json::{Map, Value};
use sidekicks_contracts::wire::AnyValue;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::workflow::definition::document::WorkflowNode;
use sidekicks_contracts::workflow::definition::item::{
    WorkflowItem, WorkflowPairedItem, WorkflowPairedItems, WorkflowPinnedItem,
};
use sidekicks_contracts::workflow::kind::{WorkflowNodeKindSpec, WorkflowOutputHandleSpec};

use super::RunPin;

/// The main inputs among a step's `inputs`, one list per input handle of `spec` in spec order: the
/// lists at the inputs whose `is_tool()` is false, in spec order, borrowed or taken as `inputs` is.
#[cfg_attr(not(test), expect(dead_code, reason = "the daemon's workflow engine"))]
pub(crate) fn main_inputs<Input>(
    spec: &WorkflowNodeKindSpec,
    inputs: impl IntoIterator<Item = Input>,
) -> impl Iterator<Item = Input> {
    spec.inputs
        .as_slice()
        .iter()
        .zip(inputs)
        .filter(|(handle, _)| !handle.is_tool())
        .map(|(_, items)| items)
}

/// How many main inputs a kind lists: its inputs whose `is_tool()` is false.
#[cfg_attr(not(test), expect(dead_code, reason = "the daemon's workflow engine"))]
pub(crate) fn main_input_count(spec: &WorkflowNodeKindSpec) -> usize {
    spec.inputs
        .as_slice()
        .iter()
        .filter(|input| !input.is_tool())
        .count()
}

/// How many items each of a step's main inputs holds, in spec order.
#[cfg_attr(not(test), expect(dead_code, reason = "the daemon's workflow engine"))]
pub(crate) fn main_input_lengths(
    spec: &WorkflowNodeKindSpec,
    inputs: &[Vec<WorkflowItem>],
) -> Vec<usize> {
    main_inputs(spec, inputs).map(Vec::len).collect()
}

/// How many main outputs `outputs` lists: those whose `is_tool()` is false. A kind's spec lists
/// only what its executor gives; a node's handles also count the error output it adds.
pub(crate) fn main_output_count(outputs: &[WorkflowOutputHandleSpec]) -> usize {
    outputs.iter().filter(|output| !output.is_tool()).count()
}

/// The outputs a pinned node gives in place of running: its `pin`'s items on the first main output
/// and every other of its `main_output_count` outputs empty. A run holds pins only when manual.
#[cfg_attr(not(test), expect(dead_code, reason = "the daemon's workflow engine"))]
pub(crate) fn pinned_outputs(pin: &RunPin, main_output_count: usize) -> Vec<Vec<WorkflowItem>> {
    let items = pin.items.iter().cloned().map(pinned_item).collect();
    place_on_first_output(items, main_output_count)
}

/// The outputs of a step that gives `items` whole: `items` on the first main output and every
/// other of its `main_output_count` outputs empty, one output at the least.
#[cfg_attr(not(test), expect(dead_code, reason = "the daemon's workflow engine"))]
pub(crate) fn place_on_first_output(
    items: Vec<WorkflowItem>,
    main_output_count: usize,
) -> Vec<Vec<WorkflowItem>> {
    let mut outputs = vec![items];
    outputs.resize_with(main_output_count.max(1), Vec::new);
    outputs
}

/// The inputs an execute-once node runs over: every input list, of every input handle, cut to
/// its first item; the inputs unchanged when the node does not set it.
#[cfg_attr(not(test), expect(dead_code, reason = "the daemon's workflow engine"))]
pub(crate) fn execute_once_inputs(
    node: &WorkflowNode,
    mut inputs: Vec<Vec<WorkflowItem>>,
) -> Vec<Vec<WorkflowItem>> {
    if node.execute_once == Some(true) {
        for input in &mut inputs {
            input.truncate(1);
        }
    }
    inputs
}

/// The calls a per-item kind makes over its one main input: one call per item, in item order,
/// each call's inputs a single list holding that item.
#[cfg_attr(not(test), expect(dead_code, reason = "the daemon's workflow engine"))]
pub(crate) fn per_item_calls(main_input: Vec<WorkflowItem>) -> Vec<Vec<Vec<WorkflowItem>>> {
    main_input
        .into_iter()
        .map(|item| vec![vec![item]])
        .collect()
}

/// A per-item kind's outputs: its calls' outputs joined handle by handle in call order, each
/// item's lineage pointing at the input item its call saw, since each call saw only that one.
/// No calls join to no outputs.
#[cfg_attr(not(test), expect(dead_code, reason = "the daemon's workflow engine"))]
pub(crate) fn join_per_item_outputs(calls: Vec<Vec<Vec<WorkflowItem>>>) -> Vec<Vec<WorkflowItem>> {
    let mut joined: Vec<Vec<WorkflowItem>> = Vec::new();
    for (call_index, call_outputs) in calls.into_iter().enumerate() {
        let call_item = SafeInt::from_usize(call_index);
        if joined.len() < call_outputs.len() {
            joined.resize_with(call_outputs.len(), Vec::new);
        }
        for (joined_output, call_output) in joined.iter_mut().zip(call_outputs) {
            joined_output.extend(call_output.into_iter().map(|mut item| {
                item.paired_item = Some(lineage_at(item.paired_item.take(), call_item));
                item
            }));
        }
    }
    joined
}

/// Fills the lineage of every output item whose `pairedItem` is unset, where it can only be one
/// thing: every item came from the one item of a single main input, or a single main input and a
/// single output hold as many items each and item k came from item k. Any other shape, a collapse
/// among them, is left for the kind to set. `main_input_lengths` is how many items each main input
/// held.
#[cfg_attr(not(test), expect(dead_code, reason = "the daemon's workflow engine"))]
fn fill_paired_items(main_input_lengths: &[usize], outputs: &mut [Vec<WorkflowItem>]) {
    let is_single_item = matches!(main_input_lengths, [1]);
    let is_same_count = matches!(
        (main_input_lengths, &*outputs),
        ([input_length], [output]) if *input_length == output.len()
    );
    if !is_single_item && !is_same_count {
        return;
    }
    for output in outputs.iter_mut() {
        for (position, item) in output.iter_mut().enumerate() {
            if item.paired_item.is_none() {
                let source = if is_single_item { 0 } else { position };
                item.paired_item = Some(WorkflowPairedItems::One(WorkflowPairedItem {
                    item: SafeInt::from_usize(source),
                    input: None,
                }));
            }
        }
    }
}

/// Shapes the outputs a node gives, pinned or run, around main inputs holding as many items as
/// `main_input_lengths` says: the lineage it can only have is filled in, then an always-output node
/// gains its empty item.
#[cfg_attr(not(test), expect(dead_code, reason = "the daemon's workflow engine"))]
pub(crate) fn shape_outputs(
    node: &WorkflowNode,
    main_input_lengths: &[usize],
    outputs: &mut Vec<Vec<WorkflowItem>>,
) {
    fill_paired_items(main_input_lengths, outputs);
    ensure_output_item(node, main_input_lengths, outputs);
}

/// Gives an always-output node one empty item on its first output where that output is missing
/// or empty, its lineage every item of every main input, input by input, each main input holding
/// as many items as `main_input_lengths` says; the outputs unchanged when the node does not set it
/// or its first output holds an item.
#[cfg_attr(not(test), expect(dead_code, reason = "the daemon's workflow engine"))]
fn ensure_output_item(
    node: &WorkflowNode,
    main_input_lengths: &[usize],
    outputs: &mut Vec<Vec<WorkflowItem>>,
) {
    if node.always_output_data != Some(true)
        || outputs.first().is_some_and(|first| !first.is_empty())
    {
        return;
    }
    let lineage = main_input_lengths
        .iter()
        .enumerate()
        .flat_map(|(input_index, input_length)| {
            (0..*input_length).map(move |item_index| WorkflowPairedItem {
                item: SafeInt::from_usize(item_index),
                input: Some(SafeInt::from_usize(input_index)),
            })
        })
        .collect();
    let empty_item = WorkflowItem {
        json: AnyValue(Value::Object(Map::new())),
        binary: None,
        paired_item: Some(WorkflowPairedItems::Many(lineage)),
        error: None,
    };
    match outputs.first_mut() {
        Some(first) => *first = vec![empty_item],
        None => outputs.push(vec![empty_item]),
    }
}

/// A pinned item as the item it stands for; a pinned item never carries a binary value.
#[cfg_attr(not(test), expect(dead_code, reason = "the daemon's workflow engine"))]
fn pinned_item(pinned: WorkflowPinnedItem) -> WorkflowItem {
    WorkflowItem {
        json: pinned.json,
        binary: None,
        paired_item: pinned.paired_item,
        error: pinned.error,
    }
}

/// `lineage` with every entry pointing at input item `call_item`, its input kept; an unset one
/// becomes that item alone.
#[cfg_attr(not(test), expect(dead_code, reason = "the daemon's workflow engine"))]
fn lineage_at(lineage: Option<WorkflowPairedItems>, call_item: SafeInt<0>) -> WorkflowPairedItems {
    match lineage {
        None => WorkflowPairedItems::One(WorkflowPairedItem {
            item: call_item,
            input: None,
        }),
        Some(WorkflowPairedItems::One(entry)) => WorkflowPairedItems::One(WorkflowPairedItem {
            item: call_item,
            ..entry
        }),
        Some(WorkflowPairedItems::Many(entries)) => WorkflowPairedItems::Many(
            entries
                .into_iter()
                .map(|entry| WorkflowPairedItem {
                    item: call_item,
                    ..entry
                })
                .collect(),
        ),
    }
}
