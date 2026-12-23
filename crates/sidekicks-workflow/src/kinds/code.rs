//! The Code step. Quick runs an isolated JavaScript function over the input items. Full runs a
//! saved program with a locked environment, reading and writing the same items as JSON.

use std::sync::Arc;

use futures::future::BoxFuture;
use garde::Validate as _;
use serde::Serialize;
use serde_json::{Value, json};
use sidekicks_contracts::workflow::definition::document::WorkflowNode;
use sidekicks_contracts::workflow::definition::expression_template::{
    CODE_KIND, CODE_MODE_PARAM, CODE_PARAM,
};
use sidekicks_contracts::workflow::definition::item::WorkflowItem;
use sidekicks_contracts::workflow::definition::params::{
    DEFAULT_CODE_MEMORY_MIB, code_budget_bytes,
};
use sidekicks_store::database::connection::read_pool::DatabaseReadPool;

use super::step_context::{StepContext, read_step_timeout};
use super::{
    NodeExecutor, NodeKind, StepAdmissionNeed, StepAdmissionShape, StepFailure, StepOutcome,
    uncoded_step_error,
};
use crate::engine::ports::ScriptRuntime;
use crate::packages::CodePackages;

pub(crate) mod full;
pub(crate) mod quick;

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
enum RunMode {
    AllItems,
    PerItem,
}

/// One full-tier source file and the interpreter it uses.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Program<'a> {
    /// The literal source as stored in the node.
    pub(crate) source: &'a str,
    /// The source file's extension, including the language distinction within Bun.
    pub(crate) extension: &'static str,
    /// The interpreter the memory gate admits.
    pub(crate) runtime: ScriptRuntime,
}

struct Code {
    packages: Arc<CodePackages>,
    pool: Arc<DatabaseReadPool>,
}

/// The Code kind, including its callable tool output and the tier requiring a sandbox.
pub(crate) fn kind(packages: Arc<CodePackages>, pool: Arc<DatabaseReadPool>) -> NodeKind {
    let spec = json!({
        "kind": CODE_KIND, "version": 1, "category": "developer",
        "displayName": "Code", "icon": "code",
        "description": "Shape items with JavaScript or run a program with packages.",
        "inputs": [{ "type": "main", "id": "inputs/main/0", "label": "In" }],
        "outputs": [
            { "type": "main", "id": "outputs/main/0", "label": "Out" },
            { "type": "tool", "id": "outputs/tool/0", "label": "Tool" }
        ],
        "outputsDeriveFromParams": false,
        "perItem": { (CODE_MODE_PARAM): [RunMode::PerItem] },
        "capabilities": {
            "cancelable": true, "resumable": false, "sideEffects": "local", "repository": false,
            "sandbox": { "tier": ["full"] }
        },
        "params": [
            { "id": "tier", "label": "Tier", "type": "select", "default": "quick",
              "options": [
                { "value": "quick", "label": "Quick" },
                { "value": "full", "label": "Full" }
              ] },
            { "id": CODE_MODE_PARAM, "label": "Runs", "type": "select",
              "default": RunMode::AllItems, "options": [
                { "value": RunMode::AllItems, "label": "Once for all items" },
                { "value": RunMode::PerItem, "label": "Once per item" }
              ] },
            { "id": "language", "label": "Language", "type": "select",
              "default": "javascript", "showWhen": { "tier": ["full"] },
              "options": [
                { "value": "javascript", "label": "JavaScript" },
                { "value": "typescript", "label": "TypeScript" },
                { "value": "python", "label": "Python" }
              ] },
            { "id": CODE_PARAM, "label": "Code", "type": "text", "required": true,
              "help": concat!("Quick reads the items array in JavaScript and returns an array. ",
                  "Full reads and writes JSON arrays on standard input and output. ",
                  "Once per item gives each call a single-item array.") },
            { "id": "memoryMiB", "label": "Memory (MiB)", "type": "number",
              "default": DEFAULT_CODE_MEMORY_MIB, "showWhen": { "tier": ["quick"] } },
            { "id": "credential", "label": "Credential", "type": "secret", "sensitive": true,
              "help": "Available to the program as SIDEKICKS_CREDENTIAL.",
              "showWhen": { "tier": ["full"] } },
            { "id": "timeoutMs", "label": "Timeout (ms)", "type": "number",
              "help": "Empty means no limit." }
        ]
    });
    NodeKind {
        spec: serde_json::from_value(spec).expect("the Code kind's specification reads"),
        shell_line_param: None,
        loop_output: None,
        executor: Box::new(Code { packages, pool }),
    }
}

impl NodeExecutor for Code {
    fn execute<'step>(
        &'step self,
        context: &'step StepContext,
        inputs: Vec<Vec<WorkflowItem>>,
    ) -> BoxFuture<'step, Result<StepOutcome, StepFailure>> {
        Box::pin(async move {
            let params = context.item_params(0).await.map_err(failed)?;
            let items = inputs.into_iter().next().unwrap_or_default();
            let timeout = read_step_timeout(params.get("timeoutMs"))?;
            let source = params
                .get(CODE_PARAM)
                .and_then(Value::as_str)
                .ok_or_else(|| failed("Enter the code to run."))?;
            let output = match params
                .get("tier")
                .and_then(Value::as_str)
                .unwrap_or("quick")
            {
                "quick" => {
                    let budget = code_budget_bytes(params.get("memoryMiB"))
                        .ok_or_else(|| failed("Memory must be a positive whole number of MiB."))?;
                    quick::run(context, source.to_owned(), items, budget, timeout).await?
                }
                "full" => {
                    let program = Program::new(source, params.get("language"))
                        .ok_or_else(|| failed("Choose JavaScript, TypeScript or Python."))?;
                    self.run_full(context, program, items, timeout).await?
                }
                _ => return Err(failed("Choose Quick or Full.")),
            };
            Ok(StepOutcome::Outputs(vec![output]))
        })
    }

    fn admission_need(&self, node: &WorkflowNode) -> StepAdmissionNeed {
        let shape = if let Some(program) = Program::of(node) {
            StepAdmissionShape::Script {
                runtime: program.runtime,
            }
        } else {
            let budget_bytes = code_budget_bytes(node_param(node, "memoryMiB")).unwrap_or_default();
            StepAdmissionShape::QuickCode {
                budget_bytes,
                output_max_bytes: budget_bytes,
            }
        };
        StepAdmissionNeed::Gate(shape)
    }
}

const LANGUAGES: [(&str, ScriptRuntime, &str); 3] = [
    ("javascript", ScriptRuntime::Bun, "js"),
    ("typescript", ScriptRuntime::Bun, "ts"),
    ("python", ScriptRuntime::Python, "py"),
];

impl<'a> Program<'a> {
    /// The program on a full-tier Code node. Other kinds and the quick tier have no package lock.
    pub(crate) fn of(node: &'a WorkflowNode) -> Option<Self> {
        if node.kind.0.as_str() != CODE_KIND
            || node_param(node, "tier").and_then(Value::as_str) != Some("full")
        {
            return None;
        }
        Self::new(
            node_param(node, CODE_PARAM)?.as_str()?,
            node_param(node, "language"),
        )
    }

    fn new(source: &'a str, language: Option<&Value>) -> Option<Self> {
        let language = language.and_then(Value::as_str).unwrap_or("javascript");
        let (_, runtime, extension) = LANGUAGES.into_iter().find(|entry| entry.0 == language)?;
        Some(Self {
            source,
            extension,
            runtime,
        })
    }
}

fn node_param<'a>(node: &'a WorkflowNode, key: &str) -> Option<&'a Value> {
    node.params.as_map().get(key).map(|value| &value.0)
}

fn checked_output(
    decoded: serde_json::Result<Vec<WorkflowItem>>,
) -> Result<Vec<WorkflowItem>, StepFailure> {
    let output =
        decoded.map_err(|error| failed(format!("Expected a JSON array of items. {error}")))?;
    output.validate().map_err(failed)?;
    Ok(output)
}

fn failed(message: impl std::fmt::Display) -> StepFailure {
    StepFailure::Failed(Box::new(uncoded_step_error(format!(
        "Code step failed. {message}"
    ))))
}
