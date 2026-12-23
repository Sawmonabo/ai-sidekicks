//! The handle grammar: an edge names each end by one string, `<mode>/<type>/<index>`, such as
//! `outputs/main/1` or `inputs/tool/0`, so the side, the connection type and the branch index are
//! recoverable from a stored edge alone. The read is tolerant so a document always opens; whether
//! the string named a declared type is kept, so the daemon's check at save can refuse it.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::typescript::{Definition, TypeScriptModule};
use crate::wire::integer::{SafeInt, canonical_index};
use crate::wire::record::JsonRecord;
use crate::wire::text::NonEmptyText;
use crate::workflow::definition::document::WorkflowNodeOnError;
use crate::workflow::definition::refusals::WorkflowNodeHandles;
use crate::workflow::kind::{
    InputMainHandleId, OutputMainHandleId, WorkflowInputHandleSpec, WorkflowNodeKindSpec,
    WorkflowOutputHandleSpec,
};

/// The initial branch count on a switch and the initial input count on a merge.
pub const DEFAULT_FLOW_BRANCHES: usize = 2;

// A scalar from a document must not cause an unbounded allocation in a canvas or a run.
const MAX_BRANCHES: usize = 1_024;

/// The number of rules, before the fallback. An invalid count fails the step by name.
pub fn switch_rule_count(rules: Option<&serde_json::Value>) -> Result<usize, String> {
    branch_count(rules, "Rules", 1)
}

/// The number of single-edge inputs to a merge.
pub fn merge_input_count(inputs: Option<&serde_json::Value>) -> Result<usize, String> {
    branch_count(inputs, "Number of inputs", 2)
}

fn branch_count(
    value: Option<&serde_json::Value>,
    label: &str,
    minimum: usize,
) -> Result<usize, String> {
    let Some(value) = value else {
        return Ok(DEFAULT_FLOW_BRANCHES);
    };
    value
        .as_u64()
        .and_then(|number| usize::try_from(number).ok())
        .filter(|count| (minimum..=MAX_BRANCHES).contains(count))
        .ok_or_else(|| format!("{label} must be a whole number from {minimum} to {MAX_BRANCHES}."))
}

/// One input per branch. Each merge input takes one connection.
pub fn merge_inputs(count: usize) -> Vec<WorkflowInputHandleSpec> {
    (0..count)
        .map(|index| WorkflowInputHandleSpec::Main {
            id: InputMainHandleId::new(index as u64).expect("a branch index fits a handle"),
            label: NonEmptyText::new(format!("Input {}", index + 1))
                .expect("a numbered input has a label"),
            max_connections: SafeInt::new(1),
            required: None,
        })
        .collect()
}

fn labeled_output(index: usize, label: String) -> WorkflowOutputHandleSpec {
    WorkflowOutputHandleSpec::Main {
        id: OutputMainHandleId::new(index as u64).expect("a branch index fits a handle"),
        label: NonEmptyText::new(label).expect("a branch has a label"),
        max_connections: None,
        required: None,
    }
}

/// One output per switch rule, then the fallback.
pub fn switch_outputs(count: usize) -> Vec<WorkflowOutputHandleSpec> {
    (0..count)
        .map(|index| labeled_output(index, format!("Rule {}", index + 1)))
        .chain([labeled_output(count, "Fallback".to_owned())])
        .collect()
}

/// How many main outputs `outputs` lists: those whose `is_tool()` is false. A kind's spec lists
/// only what its executor gives; a node's handles also count the error output it adds.
pub fn main_output_count(outputs: &[WorkflowOutputHandleSpec]) -> usize {
    outputs.iter().filter(|output| !output.is_tool()).count()
}

impl WorkflowNodeKindSpec {
    /// Test data replaces the kind's single main output, independent of error routing.
    pub fn can_pin(&self, params: &JsonRecord) -> bool {
        self.main_output_count(params) == 1
    }

    /// The outputs a configured node produces, excluding a separate error output.
    pub fn main_output_count(&self, params: &JsonRecord) -> usize {
        if self.outputs_derive_from_params {
            switch_rule_count(params.as_map().get("rules").map(|value| &value.0))
                .unwrap_or(DEFAULT_FLOW_BRANCHES)
                + 1
        } else {
            main_output_count(self.outputs.as_slice())
        }
    }

    /// The handles the graph and canvas use, including the optional error branch. An incomplete
    /// edit keeps the default ports until its count reads as a valid number.
    pub fn handles(
        &self,
        params: &JsonRecord,
        on_error: Option<WorkflowNodeOnError>,
    ) -> WorkflowNodeHandles {
        let inputs = if self.inputs_derive_from_params {
            merge_inputs(
                merge_input_count(params.as_map().get("numberInputs").map(|value| &value.0))
                    .unwrap_or(DEFAULT_FLOW_BRANCHES),
            )
        } else {
            self.inputs.as_slice().to_vec()
        };
        let mut outputs = if self.outputs_derive_from_params {
            switch_outputs(
                switch_rule_count(params.as_map().get("rules").map(|value| &value.0))
                    .unwrap_or(DEFAULT_FLOW_BRANCHES),
            )
        } else {
            self.outputs.as_slice().to_vec()
        };
        // A tool with no main handles never runs as a step, so it cannot route a failure.
        if on_error == Some(WorkflowNodeOnError::ContinueErrorOutput)
            && (inputs.iter().any(|input| !input.is_tool())
                || outputs.iter().any(|output| !output.is_tool()))
        {
            outputs.push(labeled_output(
                main_output_count(&outputs),
                "Error".to_owned(),
            ));
        }
        WorkflowNodeHandles {
            category: self.category,
            can_pin: self.can_pin(params),
            inputs,
            outputs,
            needs_repository: self.needs_repository(),
            repository_param: self.repository_param().cloned(),
        }
    }
}

/// The side of a node a handle stands on.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum WorkflowHandleMode {
    /// Where edges come in.
    Inputs,
    /// Where edges go out.
    Outputs,
}

/// What a handle carries: items on `main`, a capability an agent can call on `tool`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum WorkflowHandleType {
    /// Items.
    Main,
    /// A capability an agent can call.
    Tool,
}

/// A handle id as read. `isTypeKnown` is false when the stored string named a type other than
/// `main` or `tool`, read as `main`, or could not be read at all, read as `outputs/main/0`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WorkflowHandle {
    /// The side.
    pub mode: WorkflowHandleMode,
    /// The connection type.
    #[serde(rename = "type")]
    pub handle_type: WorkflowHandleType,
    /// The branch index.
    pub index: SafeInt<0>,
    /// Whether the stored string named a declared type.
    pub is_type_known: bool,
}

/// What a string that is not a handle id reads as: the first `main` output, its type unknown.
const FALLBACK_HANDLE: WorkflowHandle = WorkflowHandle {
    mode: WorkflowHandleMode::Outputs,
    handle_type: WorkflowHandleType::Main,
    index: SafeInt::<0>::new(0).expect("0 is a whole number"),
    is_type_known: false,
};

/// Reads a handle id and never fails. A well-formed id (`inputs` or `outputs`, a non-empty type
/// with no `/`, and a whole number from 0 to 2^53 − 1 with no leading zero) whose type is neither
/// `main` nor `tool` reads as `main` on its own mode and index; anything else reads as the first
/// `main` output.
pub fn parse_workflow_handle(id: &str) -> WorkflowHandle {
    let Some((mode, rest)) = id
        .strip_prefix("inputs/")
        .map(|rest| (WorkflowHandleMode::Inputs, rest))
        .or_else(|| {
            id.strip_prefix("outputs/")
                .map(|rest| (WorkflowHandleMode::Outputs, rest))
        })
    else {
        return FALLBACK_HANDLE;
    };
    let Some((type_text, index_text)) = rest.split_once('/') else {
        return FALLBACK_HANDLE;
    };
    let Some(index) = canonical_index(index_text).and_then(SafeInt::new) else {
        return FALLBACK_HANDLE;
    };
    if type_text.is_empty() {
        return FALLBACK_HANDLE;
    }
    let (handle_type, is_type_known) = match type_text {
        "main" => (WorkflowHandleType::Main, true),
        "tool" => (WorkflowHandleType::Tool, true),
        _ => (WorkflowHandleType::Main, false),
    };
    WorkflowHandle {
        mode,
        handle_type,
        index,
        is_type_known,
    }
}

/// The TypeScript module of the handle grammar.
pub(crate) const TYPESCRIPT_MODULE: TypeScriptModule = TypeScriptModule {
    path: "workflow/definition/handle",
    doc: "The handle grammar: an edge names each end by one string, `<mode>/<type>/<index>`, so \
          the side, the connection type and the branch index are recoverable from a stored edge \
          alone.",
    definitions: &[
        Definition::read::<WorkflowHandleMode>(),
        Definition::read::<WorkflowHandleType>(),
        Definition::read::<WorkflowHandle>(),
    ],
    constants: &[],
    method_tables: &[],
};

#[cfg(test)]
mod tests {
    use serde::Deserialize;

    use super::{WorkflowHandle, parse_workflow_handle};

    /// The table the client's handle suite reads too.
    const CASES: &str = include_str!("../../../tests/fixtures/workflow-handle.json");

    /// One case: a stored handle string and what it reads as.
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct HandleCase {
        id: String,
        handle: WorkflowHandle,
    }

    #[test]
    fn a_handle_string_reads_as_the_client_reads_it() {
        let cases: Vec<HandleCase> = serde_json::from_str(CASES).expect("the cases read");
        for case in cases {
            assert_eq!(
                parse_workflow_handle(&case.id),
                case.handle,
                "{:?}",
                case.id
            );
        }
    }
}
