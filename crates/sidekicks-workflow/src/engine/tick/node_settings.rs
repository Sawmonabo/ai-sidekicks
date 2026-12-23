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
use sidekicks_contracts::workflow::kind::WorkflowNodeKindSpec;

use super::RunPin;

/// The main inputs among a step's `inputs`, one list per input handle of `spec` in spec order: the
/// lists at the inputs whose `is_tool()` is false, in spec order, borrowed or taken as `inputs` is.
pub(crate) fn main_inputs<Input>(
    spec: &WorkflowNodeKindSpec,
    inputs: impl IntoIterator<Item = Input>,
) -> impl Iterator<Item = Input> {
    inputs
        .into_iter()
        .enumerate()
        .filter(|(index, _)| {
            spec.inputs_derive_from_params
                || spec
                    .inputs
                    .as_slice()
                    .get(*index)
                    .is_some_and(|input| !input.is_tool())
        })
        .map(|(_, items)| items)
}

/// How many main inputs a kind lists: its inputs whose `is_tool()` is false.
pub(crate) fn main_input_count(spec: &WorkflowNodeKindSpec) -> usize {
    spec.inputs
        .as_slice()
        .iter()
        .filter(|input| !input.is_tool())
        .count()
}

/// How many items each of a step's main inputs holds, in spec order.
pub(crate) fn main_input_lengths(
    spec: &WorkflowNodeKindSpec,
    inputs: &[Vec<WorkflowItem>],
) -> Vec<usize> {
    main_inputs(spec, inputs).map(Vec::len).collect()
}

/// The single output of a node whose pin the run's graph accepted.
pub(crate) fn pinned_outputs(pin: &RunPin) -> Vec<Vec<WorkflowItem>> {
    vec![pin.items.iter().cloned().map(pinned_item).collect()]
}

/// The outputs of a step that gives `items` whole: `items` on the first main output and every
/// other of its `main_output_count` outputs empty, one output at the least.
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

/// Appends one call's outputs by handle, pairing each result with the input item the call saw.
pub(crate) fn append_item_outputs(
    joined: &mut Vec<Vec<WorkflowItem>>,
    call_outputs: Vec<Vec<WorkflowItem>>,
    call_index: usize,
) {
    if joined.len() < call_outputs.len() {
        joined.resize_with(call_outputs.len(), Vec::new);
    }
    for (joined_output, call_output) in joined.iter_mut().zip(call_outputs) {
        joined_output.extend(call_output.into_iter().map(|mut item| {
            item.paired_item = Some(lineage_at(call_index));
            item
        }));
    }
}

/// Fills the lineage of every output item whose `pairedItem` is unset, where it can only be one
/// thing: every item came from the one item of a single main input, or a single main input and a
/// single output hold as many items each and item k came from item k. Any other shape, a collapse
/// among them, is left for the kind to set. `main_input_lengths` is how many items each main input
/// held.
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
                item.paired_item = Some(lineage_at(source));
            }
        }
    }
}

/// Shapes the outputs a node gives, pinned or run, around main inputs holding as many items as
/// `main_input_lengths` says: the lineage it can only have is filled in, then an always-output node
/// gains its empty item.
pub(crate) fn shape_outputs(
    node: &WorkflowNode,
    main_input_lengths: &[usize],
    outputs: &mut Vec<Vec<WorkflowItem>>,
) {
    fill_paired_items(main_input_lengths, outputs);
    ensure_output_item(node, main_input_lengths, outputs);
}

/// Only a step that emitted nothing gets an empty item on its first output. A branch left empty
/// by a successful routing decision stays empty.
fn ensure_output_item(
    node: &WorkflowNode,
    main_input_lengths: &[usize],
    outputs: &mut Vec<Vec<WorkflowItem>>,
) {
    if node.always_output_data != Some(true) || outputs.iter().any(|output| !output.is_empty()) {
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
fn pinned_item(pinned: WorkflowPinnedItem) -> WorkflowItem {
    WorkflowItem {
        json: pinned.json,
        binary: None,
        paired_item: pinned.paired_item,
        error: pinned.error,
    }
}

/// An output's link to item `index` of a step's single main input.
pub(crate) fn lineage_at(index: usize) -> WorkflowPairedItems {
    WorkflowPairedItems::One(WorkflowPairedItem {
        item: SafeInt::from_usize(index),
        input: None,
    })
}
