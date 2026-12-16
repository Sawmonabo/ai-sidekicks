//! A workflow's kept values: what `Keep for later runs` holds for the workflow's later runs, and
//! clearing them, with its method table.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::method::methods;
use crate::typescript::{Definition, TypeScriptModule};
use crate::wire::AnyValue;
use crate::wire::instant::WireInstant;
use crate::wire::integer::SafeInt;
use crate::workflow::definition::document::WorkflowDefinitionId;
use crate::workflow::run::id::WorkflowRunId;

/// The workflow whose kept values to list or clear.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct WorkflowKeptValueRequest {
    /// The workflow.
    pub definition_id: WorkflowDefinitionId,
}

/// One value a workflow keeps: its name, the value, the run that kept it and when.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct WorkflowKeptValue {
    /// The name later runs read it by.
    pub name: String,
    /// The value.
    pub value: AnyValue,
    /// The run that kept it.
    pub kept_by_run_id: WorkflowRunId,
    /// When it was kept.
    #[garde(dive)]
    pub kept_at: WireInstant,
}

/// All values later runs of this workflow can read by name.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct WorkflowKeptValueListResponse {
    /// The values ordered by name.
    #[garde(dive)]
    pub values: Vec<WorkflowKeptValue>,
}

/// The `workflow.keptValue.clear` result: how many kept values went.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct WorkflowKeptValueClearResponse {
    /// The workflow.
    pub definition_id: WorkflowDefinitionId,
    /// How many kept values were cleared.
    pub cleared_count: SafeInt<0>,
}

methods! {
    /// Methods for inspecting and clearing kept values.
    pub const WORKFLOW_KEPT_VALUE_METHOD_DESCRIPTORS = [
        /// Lists the current values with the runs that kept them.
        WorkflowKeptValueList = query "workflow.keptValue.list" {
            mutating: false,
            params: WorkflowKeptValueRequest,
            result: WorkflowKeptValueListResponse,
            refusals: [WorkflowDefinitionNotFound],
        },
        /// Clears the values one workflow's runs kept for later runs.
        WorkflowKeptValueClear = mutation "workflow.keptValue.clear" {
            mutating: true,
            params: WorkflowKeptValueRequest,
            result: WorkflowKeptValueClearResponse,
            refusals: [WorkflowDefinitionNotFound],
        },
    ];
}

/// The TypeScript module of a workflow's kept values.
pub(crate) const TYPESCRIPT_MODULE: TypeScriptModule = TypeScriptModule {
    path: "workflow/kept-values",
    doc: "A workflow's kept values: what `Keep for later runs` holds for the workflow's later \
          runs, and clearing them, with its method table.",
    definitions: &[
        Definition::read::<WorkflowKeptValueRequest>(),
        Definition::read::<WorkflowKeptValue>(),
        Definition::read::<WorkflowKeptValueListResponse>(),
        Definition::read::<WorkflowKeptValueClearResponse>(),
    ],
    constants: &[],
    method_tables: &[&WORKFLOW_KEPT_VALUE_METHOD_DESCRIPTORS],
};
