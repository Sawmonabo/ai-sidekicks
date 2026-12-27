//! Numbered inputs retain their original indices in every item's lineage.

use std::collections::{BTreeMap, HashMap};

use serde::Deserialize;
use serde_json::{Map, Value, json};
use sidekicks_contracts::wire::AnyValue;
use sidekicks_contracts::wire::record::Record;
use sidekicks_contracts::workflow::definition::document::WorkflowMergeMode;
use sidekicks_contracts::workflow::definition::handle::{DEFAULT_FLOW_BRANCHES, merge_input_count};
use sidekicks_contracts::workflow::definition::item::{WorkflowItem, WorkflowPairedItems};

use super::{StepContext, StepFailure, StepOutcome, fail, paired, text};

// Equal keys on several inputs multiply the output, even for a small set of input items.
const MAX_FIELD_MATCHES: usize = 10_000;

/// The input count determines the handles even before the mode runs.
pub(super) fn params() -> Value {
    json!([
        {"id":"numberInputs","type":"number","label":"Number of inputs",
         "default":DEFAULT_FLOW_BRANCHES},
        {"id":"mode","type":"select","label":"Mode","required":true,"default":"append","options":[
            {"value":"append","label":"Append"},
            {"value":"combineByField","label":"Combine by field"},
            {"value":"combineByPosition","label":"Combine by position"},
            {"value":"chooseBranch","label":"Choose branch"},
            {"value":"firstToArrive","label":"First to arrive"}
        ]},
        {"id":"field","type":"string","label":"Field","required":true,
         "showWhen":{"mode":["combineByField"]},
         "help":format!("Keep all matches, up to {MAX_FIELD_MATCHES} items.")},
        {"id":"input","type":"number","label":"Input","default":1,
         "showWhen":{"mode":["chooseBranch"]}}
    ])
}

/// Combines settled inputs. In a race the engine has already canceled the losing branches.
pub(super) fn join(
    context: &StepContext,
    params: &Map<String, Value>,
    inputs: Vec<Vec<WorkflowItem>>,
) -> Result<StepOutcome, StepFailure> {
    let count = merge_input_count(context.graph_param("numberInputs")).map_err(fail)?;
    let mode = context
        .graph_param("mode")
        .map(WorkflowMergeMode::deserialize)
        .transpose()
        .map_err(|_invalid_mode| fail("Choose a merge mode."))?
        .unwrap_or(WorkflowMergeMode::Append);
    let output = match mode {
        WorkflowMergeMode::Append => inputs
            .into_iter()
            .enumerate()
            .flat_map(|(index, items)| branch(index, items))
            .collect(),
        WorkflowMergeMode::ChooseBranch => {
            let index = params
                .get("input")
                .map_or(Some(1), Value::as_u64)
                .and_then(|number| usize::try_from(number).ok())
                .filter(|number| (1..=count).contains(number))
                .ok_or_else(|| fail(format!("Choose an input from 1 to {count}.")))?
                - 1;
            branch(index, inputs.into_iter().nth(index).unwrap_or_default()).collect()
        }
        WorkflowMergeMode::FirstToArrive => inputs
            .into_iter()
            .enumerate()
            .find(|(_, items)| !items.is_empty())
            .map_or_else(Vec::new, |(index, items)| branch(index, items).collect()),
        WorkflowMergeMode::CombineByPosition => {
            let length = inputs.iter().map(Vec::len).min().unwrap_or_default();
            (0..length)
                .map(|index| combine(&inputs, std::iter::repeat_n(index, inputs.len())))
                .collect::<Result<_, _>>()?
        }
        WorkflowMergeMode::CombineByField => by_field(context, &inputs, text(params, "field")?)?,
    };
    Ok(StepOutcome::Outputs(vec![output]))
}

fn branch(input: usize, items: Vec<WorkflowItem>) -> impl Iterator<Item = WorkflowItem> {
    items.into_iter().enumerate().map(move |(index, mut item)| {
        item.paired_item = Some(WorkflowPairedItems::One(paired(index, Some(input))));
        item
    })
}

fn combine(
    inputs: &[Vec<WorkflowItem>],
    indices: impl Iterator<Item = usize>,
) -> Result<WorkflowItem, StepFailure> {
    let mut fields = Map::new();
    let mut binary = BTreeMap::new();
    let mut sources = Vec::with_capacity(inputs.len());
    let mut error = None;
    for (input, index) in indices.enumerate() {
        let item = &inputs[input][index];
        let object = item
            .json
            .0
            .as_object()
            .ok_or_else(|| fail(format!("Input {} needs objects to combine.", input + 1)))?;
        fields.extend(object.clone());
        if let Some(values) = &item.binary {
            binary.extend(values.as_map().clone());
        }
        if item.error.is_some() {
            error.clone_from(&item.error);
        }
        sources.push(paired(index, Some(input)));
    }
    Ok(WorkflowItem {
        json: AnyValue(Value::Object(fields)),
        binary: (!binary.is_empty())
            .then(|| Record::new(binary).expect("the input records have valid names")),
        paired_item: Some(WorkflowPairedItems::Many(sources)),
        error,
    })
}

fn by_field(
    context: &StepContext,
    inputs: &[Vec<WorkflowItem>],
    field: &str,
) -> Result<Vec<WorkflowItem>, StepFailure> {
    let Some((first, rest)) = inputs
        .split_first()
        .filter(|_| !inputs.iter().any(Vec::is_empty))
    else {
        return Ok(Vec::new());
    };
    let others: Vec<_> = rest
        .iter()
        .map(|items| {
            let mut index: HashMap<&Value, Vec<usize>> = HashMap::new();
            for (position, item) in items.iter().enumerate() {
                if let Some(key) = item.json.0.get(field) {
                    index.entry(key).or_default().push(position);
                }
            }
            index
        })
        .collect();
    let mut output = Vec::new();
    let mut indices = vec![0; inputs.len()];
    for (position, item) in first.iter().enumerate() {
        let Some(key) = item.json.0.get(field) else {
            continue;
        };
        let Some(matches) = others
            .iter()
            .map(|index| index.get(key))
            .collect::<Option<Vec<_>>>()
        else {
            continue;
        };
        let combinations = matches
            .iter()
            .try_fold(1_usize, |count, branch| count.checked_mul(branch.len()))
            .filter(|count| *count <= MAX_FIELD_MATCHES - output.len())
            .ok_or_else(|| {
                fail(format!(
                    "Combine by field exceeds the limit of {MAX_FIELD_MATCHES} matching items."
                ))
            })?;
        indices[0] = position;
        // Vary the last input fastest, as successive left-to-right joins would.
        for mut choice in 0..combinations {
            if context.cancel.is_cancelled() {
                return Err(fail("Merge was canceled."));
            }
            for (index, branch) in indices[1..].iter_mut().zip(&matches).rev() {
                *index = branch[choice % branch.len()];
                choice /= branch.len();
            }
            output.push(combine(inputs, indices.iter().copied())?);
        }
    }
    Ok(output)
}
