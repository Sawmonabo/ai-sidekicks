//! The table of node kinds: for a node's kind and version, the kind's spec, its executor and the
//! param holding its shell line, and the rules a save checks the node against. An executor
//! describes what its step does; the engine acts on it, opening a wait or starting an agent run
//! through its ports and producing the step's output from the answer.

pub(crate) mod records;
pub(crate) mod step_context;

use crate::packages::CodePackages;
use sidekicks_contracts::workflow::run::gate_resolution::WorkflowApprovalPurpose;
use sidekicks_contracts::workflow::run::step::events::WorkflowStepPublication;
use sidekicks_contracts::workflow::run::step::record::WorkflowStepProcessExit;
use sidekicks_store::database::connection::read_pool::DatabaseReadPool;
use sidekicks_store::database::writer::DatabaseWriter;
use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::sync::Arc;
use std::time::Duration;

use futures::future::BoxFuture;
use serde_json::{Map, Value};
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::wire::text::{ComposedText, NonEmptyText};
use sidekicks_contracts::workflow::definition::document::{
    WorkflowNode, WorkflowNodeId, WorkflowNodeKindId,
};
use sidekicks_contracts::workflow::definition::item::{
    WorkflowItem, WorkflowStepCodedError, WorkflowStepError, WorkflowStepErrorCode,
    WorkflowStepUncodedError,
};
use sidekicks_contracts::workflow::definition::refusals::WorkflowNodeHandles;
use sidekicks_contracts::workflow::kind::WorkflowNodeKindSpec;

use crate::engine::ports::{AgentStepRequest, ScriptRuntime};
use crate::engine::tick::node_settings::main_input_count;
use crate::kinds::step_context::StepContext;

pub(crate) mod agent;
mod browser;
pub(crate) mod code;
pub(crate) mod developer;
pub(crate) mod execute;
pub(crate) mod files;
pub(crate) mod flow;
mod human;
mod items;
mod output;
mod rows;
mod shell;
mod triggers;

pub(crate) use triggers::chat_argument_hint;

/// The param holding a command step's shell line.
pub(crate) const COMMAND_PARAM: &str = "command";

/// The optional positive millisecond budget for one workflow step.
fn timeout_param() -> Value {
    serde_json::json!({
        "id": "timeoutMs", "type": "number", "label": "Timeout (ms)",
        "help": "Empty means no limit."
    })
}

/// Runs one kind's step. Only the engine calls an executor.
pub(crate) trait NodeExecutor: Send + Sync {
    /// Runs the step over `inputs`, one list of items per input handle in handle order. Its
    /// outputs come one list per main output, before any error output. Fails with
    /// [`StepFailure`] when the step fails or the person declines its action.
    fn execute<'step>(
        &'step self,
        context: &'step StepContext,
        inputs: Vec<Vec<WorkflowItem>>,
    ) -> BoxFuture<'step, Result<StepOutcome, StepFailure>>;

    /// What the step of `node` needs from the memory gate before it starts. The engine fills in
    /// the node's key and a quick step's input size, which a kind cannot know.
    fn admission_need(&self, _node: &WorkflowNode) -> StepAdmissionNeed {
        StepAdmissionNeed::Unweighed
    }

    /// Whether the step of `node` runs on the first main input that settles with items, the
    /// branches feeding its other inputs canceled; otherwise it waits for every main input.
    fn readies_on_first_input(&self, _node: &WorkflowNode) -> bool {
        false
    }
}

/// What a step the memory gate weighs runs, as its kind declares it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum StepAdmissionShape {
    /// A script step, reserved at its node's learned peak, else its runtime's estimate.
    Script {
        /// Its interpreter.
        runtime: ScriptRuntime,
    },
    /// A quick Code step, reserved at its budget, its input and its output room.
    QuickCode {
        /// Its interpreter's memory budget, in bytes.
        budget_bytes: u64,
        /// How many bytes to reserve for output before the step measures it.
        output_bytes: u64,
    },
}

/// How a kind's step is admitted: at once, after a wait at the memory gate, or with the agent run
/// it creates.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum StepAdmissionNeed {
    /// The gate does not weigh the step, so it is admitted in the turn that readies it.
    Unweighed,
    /// The step waits at the gate, reserved by what it runs.
    Gate(StepAdmissionShape),
    /// An agent step, whose run joins the gate when it is created.
    OwnRun,
}

/// What a step's run asks of the engine: its output, a wait on a person, or an agent run, which
/// the engine opens and whose answer or outcome it makes the step's output.
#[derive(Debug)]
pub(crate) enum StepOutcome {
    /// The step's output items, one list per main output.
    Outputs(Vec<Vec<WorkflowItem>>),
    /// A message that takes effect only if the step's completion commits.
    Publication {
        /// The items passed to the next step.
        outputs: Vec<Vec<WorkflowItem>>,
        /// The message the step publishes.
        publication: WorkflowStepPublication,
    },
    /// The step waits on a person.
    PersonWait(PersonWait),
    /// The step runs as an agent run.
    AgentRun(AgentStepRequest),
    /// Its child cannot start until the chain's question is answered.
    ChainHeld,
    /// The waiting step resumes at this instant.
    Timer(WireInstant),
}

/// A wait on a person a step asks for, and how long it waits.
#[derive(Debug)]
pub(crate) struct PersonWait {
    /// What the person is asked.
    pub(crate) ask: PersonAsk,
    /// How long the step waits for an answer; `None` waits until it is answered.
    pub(crate) timeout: Option<Duration>,
}

/// What a step waiting on a person asks.
#[derive(Debug)]
pub(crate) enum PersonAsk {
    /// An approval card.
    Approval {
        /// What the card asks.
        prompt: ComposedText,
        /// What the person would authorize.
        purpose: WorkflowApprovalPurpose,
    },
    /// A form.
    Form {
        /// What the form asks.
        prompt: ComposedText,
        /// The JSON Schema of the answer's fields.
        input_schema: Map<String, Value>,
    },
    /// A chat reply.
    Reply {
        /// What the question asks.
        prompt: ComposedText,
    },
}

/// Why a step's run failed.
#[derive(Debug)]
pub(crate) enum StepFailure {
    /// The step failed; its node's `onError` decides what follows. Boxed, so a result that may
    /// carry it stays small.
    Failed(Box<WorkflowStepError>),
    /// An external call may have taken effect. Park for the person's decision,
    /// even when the node is configured to try ordinary failures again.
    OutcomeUnknown(Box<WorkflowStepError>),
    /// A failed command's error and the process outcome recorded alongside it.
    Process {
        /// What the step reports.
        error: Box<WorkflowStepError>,
        /// The exit or signal the launcher observed.
        exit: Box<WorkflowStepProcessExit>,
    },
    /// The step failed in a way that ends its run: on purpose, as `Stop and error` does, or when
    /// the output its node's `onError` passes on cannot be stored either. It is never retried, its
    /// node's `onError` does not apply, and the run ends.
    EndsRun(Box<WorkflowStepError>),
    /// The person declined the step's own card: the step fails and is never retried.
    Declined {
        /// The `why not` words, where the person typed any.
        words: Option<NonEmptyText>,
        /// When the decline was recorded.
        at: WireInstant,
    },
}

impl StepFailure {
    /// The failure's error, `None` for a decline, which carries words instead.
    pub(crate) fn error_mut(&mut self) -> Option<&mut WorkflowStepError> {
        match self {
            Self::Failed(error)
            | Self::OutcomeUnknown(error)
            | Self::EndsRun(error)
            | Self::Process { error, .. } => Some(error),
            Self::Declined { .. } => None,
        }
    }
}

/// A step failure with no code of its own, saying `message`, its node and item left for the step's
/// driver to set.
pub fn uncoded_step_error(message: String) -> WorkflowStepError {
    WorkflowStepError::Uncoded(WorkflowStepUncodedError {
        message: NonEmptyText::new(message).expect("a step failure's text is never empty"),
        node_id: None,
        item_index: None,
        code: None,
        details: None,
    })
}

/// A step failure carrying `code`, a `workflow.*` refusal code, with `details`, a JSON object,
/// saying `message`; its node is `node_id` where the caller knows it, else left with its item for
/// the step's driver to set.
pub(crate) fn coded_step_error(
    code: RefusalCode,
    message: String,
    details: Value,
    node_id: Option<WorkflowNodeId>,
) -> WorkflowStepError {
    WorkflowStepError::Coded(WorkflowStepCodedError {
        message: NonEmptyText::new(message).expect("a step failure's text is never empty"),
        node_id,
        item_index: None,
        code: WorkflowStepErrorCode::new(code.as_str().to_owned())
            .expect("a workflow refusal's code follows the step failure code's grammar"),
        details: Some(
            serde_json::from_value(details).expect("a step failure's details are a JSON object"),
        ),
    })
}

/// One kind's version: its spec, the param holding its shell line, the loop's loop output, and
/// its executor.
pub(crate) struct NodeKind {
    /// The kind's spec, as the catalog lists it.
    pub(crate) spec: WorkflowNodeKindSpec,
    /// The id of the param holding the kind's shell line, one the spec lists, so a save holds it to
    /// its spec like any other param; `None` for a kind that runs none.
    pub(crate) shell_line_param: Option<&'static str>,
    /// For the loop kind, the index among its main outputs of its loop output, which starts its
    /// body on each pass; `None` for any other kind. The loop's one input takes both its entry and
    /// the edge its body's last node wires back, so an edge from its body into it closes the loop.
    pub(crate) loop_output: Option<usize>,
    /// What runs the kind's step.
    pub(crate) executor: Box<dyn NodeExecutor>,
}

/// What a save checks a node against from its kind: its category and handles, and the param
/// holding the shell line the kind runs, whose fills the save reads.
#[derive(Clone, Debug)]
pub(crate) struct WorkflowNodeKindRules {
    /// The kind's category and the node's handles.
    pub(crate) handles: WorkflowNodeHandles,
    /// The id of the param holding the kind's shell line; `None` for a kind that runs none.
    pub(crate) shell_line_param: Option<&'static str>,
}

/// Why a table of kinds could not be built.
#[derive(Debug, thiserror::Error)]
pub(crate) enum NodeKindTableError {
    /// Two entries list one kind at one version.
    #[error("the kind {} is listed twice at version {}", .kind.0.as_str(), .version.get())]
    Repeated {
        /// The kind.
        kind: WorkflowNodeKindId,
        /// The version.
        version: SafeInt<1>,
    },
    /// A kind that runs once per item lists any input but one main input, so no one input's items
    /// say what to run over, or a call over one item would lose another input's place.
    #[error(
        "the kind {} at version {} runs once per item but lists inputs other than one main input",
        .kind.0.as_str(),
        .version.get()
    )]
    PerItemInputs {
        /// The kind.
        kind: WorkflowNodeKindId,
        /// The version.
        version: SafeInt<1>,
    },
}

/// Every kind the engine runs, by kind and version, so a node runs the exact version it records.
pub(crate) struct NodeKindTable {
    /// The kinds by id, then by version.
    kinds: HashMap<WorkflowNodeKindId, HashMap<SafeInt<1>, NodeKind>>,
}

impl NodeKindTable {
    /// The same kinds are offered by the catalog, checked on save and dispatched at run time.
    pub(crate) fn builtins(
        git: sidekicks_workspace::git::process::GitRunner,
        packages: Arc<CodePackages>,
        pool: Arc<DatabaseReadPool>,
        writer: Arc<DatabaseWriter>,
        children: Arc<crate::engine::children::ChildWorkflows>,
    ) -> Result<Self, NodeKindTableError> {
        let mut kinds = vec![
            execute::kind(children),
            shell::developer_shell(),
            code::kind(packages, pool, writer),
        ];
        kinds.extend(agent::kinds());
        kinds.extend(triggers::kinds());
        kinds.extend(human::wait_kinds());
        kinds.extend(browser::kinds());
        kinds.extend(developer::kinds(git));
        kinds.extend(files::kinds());
        kinds.extend(output::kinds());
        kinds.extend(flow::kinds());
        Self::new(kinds)
    }

    /// The catalog in stable order for clients listing the available kinds.
    pub(crate) fn specs(&self) -> Vec<WorkflowNodeKindSpec> {
        let mut specs: Vec<_> = self
            .kinds
            .values()
            .flat_map(|versions| versions.values().map(|kind| kind.spec.clone()))
            .collect();
        specs.sort_by(|left, right| {
            left.kind
                .0
                .as_str()
                .cmp(right.kind.0.as_str())
                .then(left.version.get().cmp(&right.version.get()))
        });
        specs
    }

    /// The table of `kinds`. Fails with [`NodeKindTableError::Repeated`] when two list one kind at
    /// one version, and with [`NodeKindTableError::PerItemInputs`] when a kind that runs once per
    /// item lists any input but one main input, a tool input among them.
    pub(crate) fn new(kinds: Vec<NodeKind>) -> Result<Self, NodeKindTableError> {
        let mut table: HashMap<WorkflowNodeKindId, HashMap<SafeInt<1>, NodeKind>> = HashMap::new();
        for kind in kinds {
            let is_one_main_input =
                kind.spec.inputs.as_slice().len() == 1 && main_input_count(&kind.spec) == 1;
            if kind.spec.per_item.is_some() && !is_one_main_input {
                return Err(NodeKindTableError::PerItemInputs {
                    kind: kind.spec.kind,
                    version: kind.spec.version,
                });
            }
            let versions = table.entry(kind.spec.kind.clone()).or_default();
            match versions.entry(kind.spec.version) {
                Entry::Occupied(_) => {
                    return Err(NodeKindTableError::Repeated {
                        kind: kind.spec.kind,
                        version: kind.spec.version,
                    });
                }
                Entry::Vacant(slot) => {
                    slot.insert(kind);
                }
            }
        }
        Ok(Self { kinds: table })
    }

    /// The kind `node` names at the version it records, `None` for one the table does not list.
    pub(crate) fn kind_of(&self, node: &WorkflowNode) -> Option<&NodeKind> {
        self.kinds.get(&node.kind)?.get(&node.kind_version)
    }

    /// The rules a save checks `node` against, `None` for a kind or version the table does not
    /// list. A node whose `onError` sends failures to its error output gains that output last,
    /// after the kind's own, as the next main output, labeled `Error`.
    pub(crate) fn kind_rules(&self, node: &WorkflowNode) -> Option<WorkflowNodeKindRules> {
        let kind = self.kind_of(node)?;
        Some(WorkflowNodeKindRules {
            handles: kind.spec.handles(&node.params, node.on_error),
            shell_line_param: kind.shell_line_param,
        })
    }
}

/// A step whose output is the input the start prepared for it.
pub(crate) struct PassThroughExecutor;

impl NodeExecutor for PassThroughExecutor {
    fn execute<'step>(
        &'step self,
        _context: &'step StepContext,
        inputs: Vec<Vec<WorkflowItem>>,
    ) -> BoxFuture<'step, Result<StepOutcome, StepFailure>> {
        Box::pin(async move { Ok(StepOutcome::Outputs(inputs)) })
    }
}

/// A kind other than the loop whose spec is `spec`, a `workflow.kind.list` entry's JSON, that holds
/// its shell line in `shell_line_param` and runs its steps through `executor`.
#[cfg(test)]
pub(crate) fn test_kind(
    spec: Value,
    shell_line_param: Option<&'static str>,
    executor: Box<dyn NodeExecutor>,
) -> NodeKind {
    NodeKind {
        spec: serde_json::from_value(spec).expect("the test kind's spec reads"),
        shell_line_param,
        loop_output: None,
        executor,
    }
}

/// The test kind `kind` in `category` with `input_count` main inputs and `output_count` main
/// outputs, `inputs/main/<i>` and `outputs/main/<i>`, run by `executor`.
#[cfg(test)]
pub(crate) fn main_test_kind(
    kind: &str,
    category: &str,
    (input_count, output_count): (usize, usize),
    executor: Box<dyn NodeExecutor>,
) -> NodeKind {
    let handles = |side: &str, label: &str, count: usize| -> Vec<Value> {
        (0..count)
            .map(|index| {
                serde_json::json!({
                    "type": "main", "id": format!("{side}/main/{index}"), "label": label,
                })
            })
            .collect()
    };
    test_kind(
        serde_json::json!({
            "kind": kind, "version": 1, "category": category, "displayName": kind,
            "description": "A test kind.", "icon": "test", "params": [],
            "outputsDeriveFromParams": false,
            "inputs": handles("inputs", "In", input_count),
            "outputs": handles("outputs", "Out", output_count),
        }),
        None,
        executor,
    )
}

/// The loop kind `test.loop`, with one main input, its done output and the loop output that
/// starts its body, passing its inputs on.
#[cfg(test)]
pub(crate) fn loop_test_kind() -> NodeKind {
    NodeKind {
        loop_output: Some(1),
        ..main_test_kind(
            "test.loop",
            "developer",
            (1, 2),
            Box::new(PassThroughExecutor),
        )
    }
}

/// The command step `developer.shell` at version 1, with one main input and one main output,
/// whose shell line is the `command` param it lists, which runs in its provider's sandbox, passing
/// its inputs on as its outputs.
#[cfg(test)]
pub(crate) fn command_test_kind() -> NodeKind {
    NodeKind {
        executor: Box::new(PassThroughExecutor),
        ..shell::developer_shell()
    }
}
