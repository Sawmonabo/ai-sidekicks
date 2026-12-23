//! The port a workflow step calls a tool server's tool through, on the session's own connection
//! to that server; the MCP client implements it.

use std::borrow::Cow;

use futures::future::BoxFuture;
use rusqlite::{Connection, OptionalExtension as _};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sidekicks_contracts::mcp::server::{McpApprovalMode, McpServerName, McpToolName};
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::workflow::definition::document::WorkflowToolBinding;
use sidekicks_contracts::workflow::run::id::WorkflowRunId;
use sidekicks_policy::tool_call_approval::McpToolAnnotations;
use sidekicks_store::database::statement::{StatementBindings, WriteStatement};
use tokio_util::sync::CancellationToken;

use crate::engine::ports::PortError;
use crate::secrets::redaction::RunRedaction;

/// What the client needs to reach exactly the server this workflow was granted.
#[derive(Clone, Copy)]
pub struct StepToolTarget<'step> {
    /// The server and tool named by the workflow author.
    pub binding: &'step WorkflowToolBinding,
    /// The workflow project that limits which declarations the server may use.
    pub project: Option<sidekicks_contracts::project::ProjectId>,
    /// The working folder's native location or distribution.
    pub place: Option<&'step sidekicks_contracts::place::Place>,
    /// Where this step's commands run.
    pub working_folder: &'step std::path::Path,
    /// Project values for the provider's MCP entry.
    pub environment_rows: &'step [sidekicks_contracts::machine::settings::EnvironmentRow],
    /// What to remove before committing a tool result.
    pub redaction: &'step RunRedaction,
}

/// The approval settings and latest tool hints for the exact binding a workflow will call.
pub struct StepToolApproval {
    /// The effective setting after per-tool overrides.
    pub mode: McpApprovalMode,
    /// Only the hints the server actually reported.
    pub annotations: McpToolAnnotations,
}

/// Calls a tool server's tool for a step and records the call's receipt.
pub trait StepToolCaller: Send + Sync {
    /// Reads this exact binding's policy, refusing unavailable or disabled tools.
    fn read_approval<'call>(
        &'call self,
        target: StepToolTarget<'call>,
    ) -> BoxFuture<'call, Result<StepToolApproval, PortError>>;

    /// Recovers an earlier dispatch by its receipt. None means nothing was sent for this item.
    fn reattach<'call>(
        &'call self,
        call: &'call StepToolCall,
        target: StepToolTarget<'call>,
    ) -> BoxFuture<'call, Result<Option<StepToolCallEnd>, PortError>>;

    /// Calls `call`'s tool and returns how the call ended. Fails when the call was not sent for a
    /// reason other than its cancel or the daemon's stop, when its end was not recorded, or when
    /// the call ended without an end the client could read, its receipt recorded failed or unknown.
    fn call_tool<'call>(
        &'call self,
        call: StepToolCall,
        target: StepToolTarget<'call>,
    ) -> BoxFuture<'call, Result<StepToolCallEnd, PortError>>;
}

/// The receipt namespace recovered with the workflow's session and redaction context.
const WORKFLOW_COMMAND_PREFIX: &str = "workflow/";

/// Leaves an unfinished step's receipts for its own restart, with the run's redaction set.
pub fn has_unfinished_step(connection: &Connection, command_id: &str) -> rusqlite::Result<bool> {
    let Some((run_id, tail)) = command_id
        .strip_prefix(WORKFLOW_COMMAND_PREFIX)
        .and_then(|rest| rest.split_once('/'))
    else {
        return Ok(false);
    };
    let Some((execution_index, _)) = tail.split_once('/') else {
        return Ok(false);
    };
    connection
        .prepare_cached(
            "SELECT EXISTS(SELECT 1 FROM workflow_steps
           WHERE workflow_run_id=? AND execution_index=? AND finished_at IS NULL)",
        )?
        .query_row([run_id, execution_index], |row| row.get(0))
}

/// Commands issued by an agent or hook are independent. A main step can recover each item.
#[derive(Clone, Debug)]
pub enum ToolCommandId {
    /// An independent call's unique command id.
    Independent(String),
    /// A main step's durable identity, stable across daemon restarts.
    Item {
        /// The workflow run.
        run_id: WorkflowRunId,
        /// The step execution, unique across all retries.
        execution_index: u64,
        /// This item's ordinal within that execution.
        item_index: usize,
    },
}

impl std::fmt::Display for ToolCommandId {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Independent(id) => formatter.write_str(id),
            Self::Item {
                run_id,
                execution_index,
                item_index,
            } => write!(
                formatter,
                "{WORKFLOW_COMMAND_PREFIX}{run_id}/{execution_index}/{item_index}"
            ),
        }
    }
}

impl ToolCommandId {
    /// A scrubbed answer for the receipt's write. A completed step clears these answers atomically.
    pub fn answer(
        &self,
        mut end: StepToolCallEnd,
        redaction: &RunRedaction,
    ) -> Option<WriteStatement> {
        let Self::Item {
            run_id,
            execution_index,
            item_index,
        } = self
        else {
            return None;
        };
        // Only the server's data is untrusted. Preserve the receipt's discriminant and keys.
        if let StepToolCallEnd::Answered { result: body }
        | StepToolCallEnd::Failed { error: body } = &mut end
        {
            let mut value = Value::Object(std::mem::take(body));
            redaction.scrub_json(&mut value);
            let Value::Object(members) = value else {
                unreachable!("redaction preserves objects")
            };
            *body = members;
        }
        let encoded = serde_json::to_string(&end).expect("a tool answer holds JSON");
        Some(WriteStatement {
            sql: Cow::Borrowed(
                "INSERT INTO workflow_tool_results
              (workflow_run_id,execution_index,item_index,result_json) VALUES (?,?,?,?)",
            ),
            bindings: StatementBindings::Positional(vec![
                run_id.text().as_str().to_owned().into(),
                i64::try_from(*execution_index)
                    .expect("a safe integer")
                    .into(),
                i64::try_from(*item_index)
                    .expect("an item array length fits a signed integer")
                    .into(),
                encoded.into(),
            ]),
            expected_row_count: Some(1),
        })
    }

    /// The answer recorded before an interrupted step could publish all of its outputs.
    pub fn read_answer(
        &self,
        connection: &Connection,
    ) -> Result<Option<StepToolCallEnd>, PortError> {
        let Self::Item {
            run_id,
            execution_index,
            item_index,
        } = self
        else {
            return Ok(None);
        };
        let text:Option<String>=connection.prepare_cached(
            "SELECT result_json FROM workflow_tool_results WHERE workflow_run_id=? AND execution_index=? AND item_index=?")?
            .query_row(rusqlite::params![run_id.text().as_str(),
 i64::try_from(*execution_index).expect("an execution index is a safe integer"),
 i64::try_from(*item_index).expect("an item array length fits a signed integer")],|row|row.get(0)).optional()?;
        Ok(text.as_deref().map(serde_json::from_str).transpose()?)
    }
}

/// One tool call a step makes.
#[derive(Debug)]
pub struct StepToolCall {
    /// The session whose connection to the server the call goes over.
    pub session_id: SessionId,
    /// The run the call belongs to, whose questions a task's server asks.
    pub run_id: RunId,
    /// The server's name in the session.
    pub server: McpServerName,
    /// The tool's name on that server.
    pub tool: McpToolName,
    /// The tool's arguments.
    pub arguments: Option<Map<String, Value>>,
    /// The call's receipt key, unique per call: a reused one fails the call before anything is
    /// sent.
    pub command_id: ToolCommandId,
    /// The step's cancel, which ends the call.
    pub cancel: CancellationToken,
}

/// How a step's tool call ended.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum StepToolCallEnd {
    /// The server's `CallToolResult`, as it sent it; reading its `isError` is the step's job.
    Answered {
        /// The result.
        result: Map<String, Value>,
    },
    /// The server's task failed with this JSON-RPC error.
    Failed {
        /// The error object.
        error: Map<String, Value>,
    },
    /// The call was canceled.
    Canceled,
    /// The call's outcome is unknown: the session closed under the call, or the server lost its
    /// task or the input it waited on.
    Unknown,
    /// The daemon is stopping: nothing was written, any receipt stays in flight, and the step
    /// drops its work.
    Stopping,
}

#[cfg(test)]
impl StepToolCaller for super::RefusingPorts {
    fn read_approval<'call>(
        &'call self,
        _target: StepToolTarget<'call>,
    ) -> BoxFuture<'call, Result<StepToolApproval, PortError>> {
        Box::pin(async { Err(super::REFUSED_PORT_CALL.into()) })
    }
    fn reattach<'call>(
        &'call self,
        _call: &'call StepToolCall,
        _target: StepToolTarget<'call>,
    ) -> BoxFuture<'call, Result<Option<StepToolCallEnd>, PortError>> {
        Box::pin(async { Err(super::REFUSED_PORT_CALL.into()) })
    }
    fn call_tool<'call>(
        &'call self,
        _call: StepToolCall,
        _target: StepToolTarget<'call>,
    ) -> BoxFuture<'call, Result<StepToolCallEnd, PortError>> {
        Box::pin(async { Err(super::REFUSED_PORT_CALL.into()) })
    }
}
