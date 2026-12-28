//! The port a workflow step calls a tool server's tool through, on the session's own connection
//! to that server; the MCP client implements it.

use std::borrow::Cow;

use futures::future::BoxFuture;
use rusqlite::{Connection, OptionalExtension as _};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sidekicks_contracts::mcp::server::{McpServerBindingRef, McpServerName, McpToolName};
use sidekicks_contracts::release_manifest::Sha256Hex;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::controls::methods::PermissionLevel;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::id::ClientUuid;
use sidekicks_contracts::workflow::run::id::WorkflowRunId;
use sidekicks_store::database::statement::{StatementBindings, WriteStatement};
use tokio_util::sync::CancellationToken;

use crate::engine::ports::PortError;
use crate::runs::step_action::StepAction;
use crate::secrets::redaction::RunRedaction;

/// What the client needs to reach exactly the server this workflow was granted.
#[derive(Clone, Copy)]
pub struct StepToolTarget<'step> {
    /// The agent that requested this tool, only for a call on an attached node.
    pub caller: Option<&'step super::attached::AttachedCall>,
    /// The owning step's cancellation, distinct from an item's deadline.
    pub(crate) step_cancel: &'step CancellationToken,
    /// The exact server selected by the workflow author.
    pub binding: &'step McpServerBindingRef,
    /// The run's level determines which sandbox the server needs.
    pub permission_level: PermissionLevel,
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

impl StepToolTarget<'_> {
    /// Mark an independent server cancellation before waiting for the receipt write.
    /// A timeout cancels only the call, and an attached tool never owns its agent's step.
    pub fn confirm_canceled(self, call: &StepToolCall) {
        if matches!(call.command_id, ToolCommandId::Item { .. }) && !call.cancel.is_cancelled() {
            self.step_cancel.cancel();
        }
    }
}

/// The result of opening a workflow's tool before asking for approval.
pub enum StepToolPreparation<'call> {
    /// The server supplied the facts for this check. Only poll the dispatch after approval.
    Ready {
        /// The action on the connection that will receive the call.
        action: StepAction,
        /// A changed connection, tool list or approval mode returns `None` before any claim.
        /// Prepare the same call again in that case. A claimed call can never return `None`.
        dispatch: BoxFuture<'call, Result<Option<StepToolCallEnd>, PortError>>,
    },
    /// The caller canceled, the session closed or the service stopped before approval.
    Ended(StepToolCallEnd),
}

/// Calls a tool server's tool for a step and records the call's receipt.
pub trait StepToolCaller: Send + Sync {
    /// Checks the binding and reads the tool on its live connection. Fails on a disabled or
    /// unavailable target. The dispatch takes the arguments only once the call is authorized.
    fn prepare<'call>(
        &'call self,
        call: &'call mut StepToolCall,
        target: StepToolTarget<'call>,
    ) -> BoxFuture<'call, Result<StepToolPreparation<'call>, PortError>>;

    /// Recovers an earlier dispatch by its receipt. None means nothing was sent for this item.
    fn reattach<'call>(
        &'call self,
        call: &'call StepToolCall,
        target: StepToolTarget<'call>,
    ) -> BoxFuture<'call, Result<Option<StepToolCallEnd>, PortError>>;
}

/// The receipt namespace recovered with the workflow's session and redaction context.
const WORKFLOW_COMMAND_PREFIX: &str = "workflow/";

const CALL_PREFIX: &str = "call/";

/// Which part of a workflow can still rejoin this server command.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum StepReceiptOwner {
    /// The unfinished main step recovers it with its own redaction and cancellation.
    Step,
    /// The original agent may rejoin it while the step and calling run are live.
    Caller,
    /// A connected call outlived the step that granted it.
    Detached,
}

/// Identify a pending workflow command without taking over an agent's live callback.
pub fn step_receipt_owner(
    connection: &Connection,
    command_id: &str,
) -> rusqlite::Result<Option<StepReceiptOwner>> {
    let Some((run_id, tail)) = command_id
        .strip_prefix(WORKFLOW_COMMAND_PREFIX)
        .and_then(|rest| rest.split_once('/'))
    else {
        return Ok(None);
    };
    let Some((execution_index, slot)) = tail.split_once('/') else {
        return Ok(None);
    };
    let active: bool = connection
        .prepare_cached(
            "SELECT EXISTS(SELECT 1 FROM workflow_steps
           WHERE workflow_run_id=? AND execution_index=? AND finished_at IS NULL)",
        )?
        .query_row([run_id, execution_index], |row| row.get(0))?;
    Ok(match (slot.starts_with(CALL_PREFIX), active) {
        (true, true) => Some(StepReceiptOwner::Caller),
        (true, false) => Some(StepReceiptOwner::Detached),
        (false, true) => Some(StepReceiptOwner::Step),
        (false, false) => None,
    })
}

/// The original provider invocation on one authenticated workflow agent.
/// The key includes the session, calling run and provider-supplied call id.
#[derive(Clone, Debug)]
pub struct AttachedReceipt {
    /// The workflow owning this conversation.
    pub workflow: WorkflowRunId,
    /// Its outer step execution, shared by all connected nodes.
    pub execution: u64,
    /// A verified native idempotency key. Transport ids cannot supply one.
    pub key: ClientUuid,
    /// Binds this receipt to the exact request, including the selected edge.
    pub digest: Sha256Hex,
}

/// A connected call can return a prior answer or join the original action.
#[derive(Serialize, Deserialize)]
pub enum ToolAnswer {
    /// Result before decoding a server's media and error blocks.
    Mcp(StepToolCallEnd),
    /// The scrubbed JSON returned by a Code node or an agent.
    Output(Value),
    /// A definitive failure of a connected node.
    Failed(String),
}

/// A request that has never passed this boundary can be admitted once.
pub enum AttachedProgress {
    /// Record the reservation before any effect.
    New(WriteStatement),
    /// An interrupted operation needs its original command or child receipt.
    Pending,
    /// The terminal result, including a refusal or failure.
    Answer(ToolAnswer),
}

// Main items and connected calls occupy distinct slots on the same step.
fn read_slot(
    connection: &Connection,
    workflow: &WorkflowRunId,
    execution: i64,
    slot: &str,
) -> rusqlite::Result<Option<(Option<String>, Option<String>)>> {
    connection
        .prepare_cached(
            "SELECT request_digest, result_json FROM workflow_tool_results
          WHERE workflow_run_id = ? AND execution_index = ? AND slot = ?",
        )?
        .query_row(
            rusqlite::params![workflow.text().as_str(), execution, slot],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
}

impl AttachedReceipt {
    fn slot(&self) -> String {
        format!("{CALL_PREFIX}{}", self.key.as_str())
    }

    /// Refuses a changed payload even when it points to another kind of tool.
    pub fn read(&self, connection: &Connection) -> Result<AttachedProgress, PortError> {
        let execution = i64::try_from(self.execution)?;
        let run = self.workflow.text();
        let slot = self.slot();
        if let Some((digest, result)) = read_slot(connection, &self.workflow, execution, &slot)? {
            if digest.as_deref() != Some(self.digest.as_str()) {
                return Err("This workflow tool call already has different input.".into());
            }
            return match result {
                Some(json) => Ok(AttachedProgress::Answer(serde_json::from_str(&json)?)),
                None => Ok(AttachedProgress::Pending),
            };
        }
        Ok(AttachedProgress::New(WriteStatement {
            sql: Cow::Borrowed(
                "INSERT INTO workflow_tool_results
                 (workflow_run_id, execution_index, slot, request_digest)
                 SELECT workflow_run_id, execution_index, ?, ? FROM workflow_steps
                  WHERE workflow_run_id = ? AND execution_index = ? AND finished_at IS NULL",
            ),
            bindings: StatementBindings::Positional(vec![
                slot.into(),
                self.digest.as_str().to_owned().into(),
                run.as_str().to_owned().into(),
                execution.into(),
            ]),
            expected_row_count: Some(1),
        }))
    }

    /// Record a scrubbed answer without resurrecting an already settled step.
    pub fn finish(&self, answer: &ToolAnswer) -> WriteStatement {
        WriteStatement {
            sql: Cow::Borrowed(
                "UPDATE workflow_tool_results SET result_json = ?
                  WHERE workflow_run_id = ? AND execution_index = ? AND slot = ?
                    AND request_digest = ? AND result_json IS NULL",
            ),
            bindings: StatementBindings::Positional(vec![
                serde_json::to_string(answer)
                    .expect("a tool answer holds JSON")
                    .into(),
                self.workflow.text().as_str().to_owned().into(),
                i64::try_from(self.execution)
                    .expect("an execution index is a safe integer")
                    .into(),
                self.slot().into(),
                self.digest.as_str().to_owned().into(),
            ]),
            expected_row_count: None,
        }
    }
}

/// Main steps and connected calls with stable native identity can recover their answers.
#[derive(Clone, Debug)]
pub enum ToolCommandId {
    /// An independent call's unique command id.
    Independent(String),
    /// A provider call within a workflow agent's own run.
    Attached(AttachedReceipt),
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
            Self::Attached(call) => write!(
                formatter,
                "{WORKFLOW_COMMAND_PREFIX}{}/{}/{}",
                call.workflow,
                call.execution,
                call.slot()
            ),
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
        let (run_id, execution_index, item_index) = match self {
            Self::Attached(call) => return Some(call.finish(&ToolAnswer::Mcp(end))),
            Self::Item {
                run_id,
                execution_index,
                item_index,
            } => (run_id, execution_index, item_index),
            Self::Independent(_) => return None,
        };
        let encoded = serde_json::to_string(&end).expect("a tool answer holds JSON");
        Some(WriteStatement {
            sql: Cow::Borrowed(
                "INSERT INTO workflow_tool_results
              (workflow_run_id,execution_index,slot,result_json) VALUES (?,?,?,?)",
            ),
            bindings: StatementBindings::Positional(vec![
                run_id.text().as_str().to_owned().into(),
                i64::try_from(*execution_index)
                    .expect("a safe integer")
                    .into(),
                item_index.to_string().into(),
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
        let (run_id, execution_index, item_index) = match self {
            Self::Independent(_) => return Ok(None),
            Self::Attached(call) => {
                return match call.read(connection)? {
                    AttachedProgress::Answer(ToolAnswer::Mcp(end)) => Ok(Some(end)),
                    AttachedProgress::Pending => Ok(None),
                    AttachedProgress::New(_) | AttachedProgress::Answer(_) => {
                        Err("The workflow tool receipt no longer matches this call.".into())
                    }
                };
            }
            Self::Item {
                run_id,
                execution_index,
                item_index,
            } => (run_id, execution_index, item_index),
        };
        let Some((_, Some(text))) = read_slot(
            connection,
            run_id,
            i64::try_from(*execution_index)?,
            &item_index.to_string(),
        )?
        else {
            return Ok(None);
        };
        Ok(Some(serde_json::from_str(&text)?))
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
    /// Cancels this call, including when the item's deadline expires.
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
    fn prepare<'call>(
        &'call self,
        _call: &'call mut StepToolCall,
        _target: StepToolTarget<'call>,
    ) -> BoxFuture<'call, Result<StepToolPreparation<'call>, PortError>> {
        Box::pin(async { Err(super::REFUSED_PORT_CALL.into()) })
    }
    fn reattach<'call>(
        &'call self,
        _call: &'call StepToolCall,
        _target: StepToolTarget<'call>,
    ) -> BoxFuture<'call, Result<Option<StepToolCallEnd>, PortError>> {
        Box::pin(async { Err(super::REFUSED_PORT_CALL.into()) })
    }
}
