//! The listing and the call of each workflow tool share the same argument type. Reads are
//! session-scoped and changes pass the level gate before the resolved target's policy.

use std::sync::Arc;

use futures::FutureExt as _;
use futures::future::BoxFuture;
use serde_json::{Map, Value};
use sidekicks_agent::tools::gate::CallbackToolGate;
use sidekicks_agent::tools::group::{AgentTool, ToolGroupLoading};
use sidekicks_agent::tools::session::ToolDescription;
use sidekicks_approval::callback_tool_approvals::CallbackToolApprovals;
use sidekicks_contracts::method_descriptor::EmptyPayload;
use sidekicks_contracts::trust_statement::DeviceId;
use sidekicks_contracts::workflow::definition::methods::{
    WorkflowDefinitionCreateRequest, WorkflowDefinitionListRequest,
};
use sidekicks_contracts::workflow::run::tool::{
    WORKFLOW_RUN_DESCRIPTION, WORKFLOW_RUN_NAME, WorkflowRunToolInput,
};
use sidekicks_provider::callback_tools::host::CallbackToolPortError;
use sidekicks_provider::driver::callback_tool::{
    CallbackExecution, CallbackToolInvocation, CallbackToolResult,
};
use sidekicks_session::run::agent::RunAgentReader;
use sidekicks_store::database::connection::read_pool::{DatabaseReadPool, ReadLength};
use sidekicks_workflow::agent_tools::callback::{WorkflowCaller, WorkflowToolError, WorkflowTools};
use sidekicks_workflow::agent_tools::inputs::{
    WorkflowCancelToolInput, WorkflowEnableToolInput, WorkflowNodeExecuteToolInput,
    WorkflowReadToolInput, WorkflowResumeToolInput, WorkflowRunIdToolInput, WorkflowRunsToolInput,
    WorkflowScheduleSetToolInput, WorkflowStepReadToolInput, WorkflowUpdateToolInput,
    WorkflowValidateToolInput,
};

use super::{AgentToolError, settle_action};

/// The handler and whether it must settle an admitted action.
pub(super) type Answer = (Handler, CallbackExecution);

type Handler = for<'call> fn(
    &'call WorkflowTools,
    &'call WorkflowCaller,
    Map<String, Value>,
) -> BoxFuture<'call, Result<String, WorkflowToolError>>;

macro_rules! tool {
    ($name:expr, $summary:expr, $body:expr, $input:ty, $gate:ident, $answer:ident) => {
        (
            AgentTool {
                loading: ToolGroupLoading::Deferred,
                withdrawal: if matches!(CallbackToolGate::$gate, CallbackToolGate::Level) {
                    CallbackExecution::Settle
                } else {
                    CallbackExecution::Cancelable
                },
                ..AgentTool::of::<$input>(
                    ToolDescription {
                        name: $name,
                        summary: $summary,
                        body: $body,
                    },
                    CallbackToolGate::$gate,
                )
            },
            |tools, caller, arguments| {
                async move {
                    let input: $input = serde_json::from_value(Value::Object(arguments))
                        .map_err(|error| WorkflowToolError::Fault(Box::new(error)))?;
                    tools.$answer(caller, input).await
                }
                .boxed()
            },
        )
    };
}

const TOOLS: [(AgentTool, Handler); 16] = [
    tool!(
        "workflow_kinds",
        "List every node kind a workflow can use: each kind's id, display name, inputs, outputs and parameters with their types. Read it before writing a workflow with workflow_create or workflow_update, so each node names a kind and parameters that exist.",
        "",
        EmptyPayload,
        Read,
        kinds
    ),
    tool!(
        "workflow_list",
        "List the workflows in the library, a page at a time: each one's id, name, latest version, trigger, whether its triggers are on, its schedule and next run, its last run, tags and run count.",
        r#"{}
{"cursor":"…"}"#,
        WorkflowDefinitionListRequest,
        Read,
        list
    ),
    tool!(
        "workflow_read",
        "Read one workflow's document, at its latest version or a version you name; with diff_from_version, also what changed since that earlier version. Read the latest before workflow_update, which names the version you read.",
        r#"{"definition_id":"wf-7c1"}
{"definition_id":"wf-7c1","diff_from_version":3}"#,
        WorkflowReadToolInput,
        Read,
        read
    ),
    tool!(
        "workflow_runs",
        "List workflow runs, newest first: each run's id, workflow, status, trigger, who started it, when, how long it took, its step count and its cost.",
        r#"{"definition_id":"wf-7c1","status":["failed"]}"#,
        WorkflowRunsToolInput,
        Read,
        runs
    ),
    tool!(
        "workflow_run_read",
        "Read one run: its workflow and version, status, trigger, who started it, its timings, and every step with its status; a waiting run also names the step that waits and why.",
        r#"{"workflow_run_id":"r-912"}"#,
        WorkflowRunIdToolInput,
        Read,
        read_run
    ),
    tool!(
        "workflow_step_read",
        "Read one step of a run: the items it ran on, the items it produced, or its log, a page at a time. Secret values were removed before anything was stored, so a read never returns one.",
        r#"{"workflow_run_id":"r-912","node_id":"n4","attempt":1,"execution_index":0,"which":"log"}"#,
        WorkflowStepReadToolInput,
        Read,
        read_step
    ),
    tool!(
        "workflow_validate",
        "Check a workflow document as a save would, without saving it. The result lists every finding a save would refuse, each with its rule and the nodes it names, or says a save would accept it.",
        r#"{"document":{…}}"#,
        WorkflowValidateToolInput,
        Read,
        validate
    ),
    tool!(
        "workflow_create",
        "Create a workflow and save its first version. Read workflow_kinds for available nodes and use workflow_validate to check the document before saving.",
        "",
        WorkflowDefinitionCreateRequest,
        Level,
        create
    ),
    tool!(
        "workflow_update",
        "Save a new version of a workflow. Read workflow_read first and send the version number you read as expected_version_number.",
        "",
        WorkflowUpdateToolInput,
        Level,
        update
    ),
    tool!(
        "workflow_schedule_set",
        "Set or turn off the schedule of a workflow's schedule trigger: a cron expression, every N minutes, hours or days, or off. It saves a new version of the workflow, so name the version you read; a save made since then refuses it.",
        r#"{"definition_id":"wf-7c1","expected_version_number":4,"expression":"0 0 8 * * 1-5","time_zone":"America/New_York"}"#,
        WorkflowScheduleSetToolInput,
        Level,
        schedule
    ),
    tool!(
        "workflow_enable",
        "Turn a workflow's triggers on or off. Off, none of its triggers starts a run until it is turned on again.",
        r#"{"definition_id":"wf-7c1","enabled":false}"#,
        WorkflowEnableToolInput,
        Level,
        enable
    ),
    tool!(
        WORKFLOW_RUN_NAME,
        WORKFLOW_RUN_DESCRIPTION,
        "",
        WorkflowRunToolInput,
        Level,
        run
    ),
    tool!(
        "workflow_node_execute",
        "Run one node of a saved workflow, or the node and every node before it, as the builder's Run this node and Run from here do. The run lives in this session and works in its folder, or in the repository of the project you name. The daemon decides which nodes run again and which reuse data from earlier runs.",
        r#"{"definition_name":"nightly-deps","node_id":"n4","scope":"fromHere"}"#,
        WorkflowNodeExecuteToolInput,
        Level,
        execute_node
    ),
    tool!(
        "workflow_cancel",
        "Cancel a run that has not ended: one that is new, running or waiting, or a run parked on a failed or stopped step.",
        r#"{"workflow_run_id":"r-912","reason":"The person asked to stop the nightly run."}"#,
        WorkflowCancelToolInput,
        Level,
        cancel
    ),
    tool!(
        "workflow_resume",
        "Resume a run that is waiting, or a run parked on a failed or stopped step. It continues on the version it was pinned to; to move it to another version of its workflow, name that version.",
        r#"{"workflow_run_id":"r-912"}"#,
        WorkflowResumeToolInput,
        Level,
        resume
    ),
    tool!(
        "workflow_results_post",
        "Post a finished run's results into this session's transcript as its results row, for the person to see. A run started in this session posts its results here on its own when it ends; use this for any other finished run.",
        r#"{"workflow_run_id":"r-912"}"#,
        WorkflowRunIdToolInput,
        Level,
        post
    ),
];

/// The same ordered tools supply the listing, picker and approval table.
pub(crate) fn tools() -> impl Iterator<Item = AgentTool> {
    TOOLS.into_iter().map(|(tool, _)| tool)
}

/// The handler if this name is a workflow tool.
pub(super) fn handler_of(name: &str) -> Option<Answer> {
    TOOLS.iter().find_map(|(tool, answer)| {
        (tool.description.name == name).then_some((*answer, tool.withdrawal))
    })
}

/// The workflow services for calls from the shared agent tool server.
pub(crate) struct WorkflowExecutor {
    /// The device the server runs on.
    pub(crate) device_id: DeviceId,
    /// The running engine and scheduler.
    pub(crate) tools: WorkflowTools,
    /// The same approval service that checked the caller's level.
    pub(crate) approvals: Arc<CallbackToolApprovals>,
}

impl WorkflowExecutor {
    /// Resolves the caller from the invocation's live turn. A lookup failure fails the tool.
    pub(super) async fn execute(
        &self,
        pool: &DatabaseReadPool,
        mut invocation: CallbackToolInvocation,
        (answer, withdrawal): Answer,
    ) -> Result<CallbackToolResult, CallbackToolPortError> {
        let session_id = invocation.session_id;
        let run_id = invocation.run_id;
        let (agent_id, agent_name) = pool
            .read(ReadLength::Short, move |connection| {
                let agent =
                    RunAgentReader::new(connection).read_agent_binding(&session_id, &run_id)?;
                Ok::<_, CallbackToolPortError>((agent.agent_id, agent.name))
            })
            .await?;
        let Some(standing) = invocation
            .standing
            .as_ref()
            .filter(|held| held.is_current())
        else {
            return Ok(CallbackToolResult::expired());
        };
        let approvals = Arc::clone(&self.approvals);
        let mut caller = WorkflowCaller {
            cancel_before_queue: None,
            session_id,
            run_id,
            native_request_key: standing.native_request_key.clone(),
            agent_id,
            agent_name,
            device_id: self.device_id.clone(),
            authorize: Box::new(move |action| {
                let approvals = Arc::clone(&approvals);
                async move { approvals.check_workflow_action(action, run_id).await }.boxed()
            }),
        };
        let arguments = std::mem::take(&mut invocation.arguments);
        let result = if withdrawal == CallbackExecution::Settle {
            let tools = self.tools.clone();
            settle_action(&invocation, move |cancel| async move {
                caller.cancel_before_queue = Some(cancel);
                answer(&tools, &caller, arguments)
                    .await
                    .map_err(AgentToolError::from)
            })
            .await
        } else {
            let words = answer(&self.tools, &caller, arguments).await;
            if !standing.is_current() {
                return Ok(CallbackToolResult::expired());
            }
            words.map_err(AgentToolError::from)
        };
        Ok(match result {
            Ok(words) => CallbackToolResult::Completed {
                output: Some(Value::String(words)),
                session_links: Vec::new(),
            },
            Err(AgentToolError::Denied(reason)) => CallbackToolResult::Denied {
                error: Some(reason),
            },
            Err(AgentToolError::Refused(reason)) => CallbackToolResult::Failed {
                error: Some(reason),
            },
            Err(AgentToolError::Failed(error)) => {
                tracing::error!(
                    %session_id,
                    tool = invocation.tool_name.as_str(),
                    error = error.as_ref() as &(dyn std::error::Error + 'static),
                    "a workflow tool failed"
                );
                CallbackToolResult::Failed {
                    error: Some(
                        "The background service couldn't complete the workflow call.".to_owned(),
                    ),
                }
            }
        })
    }
}

impl From<WorkflowToolError> for AgentToolError {
    fn from(error: WorkflowToolError) -> Self {
        match error {
            WorkflowToolError::Denied(reason) => Self::Denied(reason),
            WorkflowToolError::Refused(reason) => Self::Refused(reason),
            WorkflowToolError::Fault(error) => Self::Failed(error),
        }
    }
}
