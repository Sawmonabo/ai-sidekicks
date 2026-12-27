//! A workflow agent can invoke only the tools wired to its pinned node and the helpers
//! selected on that node. A peer goes back through run admission with its caller as parent.

use std::fmt::Write as _;
use std::sync::{Arc, Weak};

use serde_json::{Map, Value};
use sidekicks_agent::definition::run_start_resolution::helper_description;
use sidekicks_agent::tools::bridge::{ATTACHED_TOOL, WorkflowToolArguments};
use sidekicks_contracts::agent::definition::binding::AgentBindingOverrides;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::provider::driver::tools::SessionCallbackTool;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::queued::WorkflowAgentOpening;
use sidekicks_contracts::session::controls::methods::PermissionLevel;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::workflow::definition::document::WorkflowNodeId;
use sidekicks_contracts::workflow::definition::item::WorkflowStepError;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_provider::driver::callback_tool::{
    CallbackToolInvocation, CallbackToolResult, CallbackWrite,
};
use sidekicks_store::database::connection::read_pool::{DatabaseReadPool, ReadLength};
use sidekicks_store::events::log_service::admission::AppendCancellation;
use sidekicks_workflow::engine::ports::attached::{
    AgentStepScope, AgentStepTools, AttachedCall, AttachedTool, AttachedToolResult,
};
use sidekicks_workflow::engine::ports::tool_call::{AttachedProgress, AttachedReceipt, ToolAnswer};
use sidekicks_workflow::engine::ports::{
    AgentStepOutcome, AgentStepRefusal, AgentStepRequest, PortError,
};
use tokio_util::sync::CancellationToken;

use super::{QueueAdmission, WorkflowTurn, stored};
use crate::error::QueueError;
use crate::service::RunQueue;
use crate::service::receipts::SendKey;

const NODE: &str = "node/";
const HELPER: &str = "helper/";

/// Narrows the session's callbacks to the explicitly selected ones. A wired callback is a
/// grant in its own right. Only a node with callable targets gets the invocation tool.
pub(super) async fn prepare(
    pool: &DatabaseReadPool,
    session_id: SessionId,
    allowed: &sidekicks_agent::definition::run_start_resolution::AgentToolSelection<'_>,
    callbacks: &mut Option<Vec<SessionCallbackTool>>,
    opening: &WorkflowAgentOpening,
    tools: Option<&dyn AgentStepTools>,
) -> Result<(), PortError> {
    let mut grants = Vec::new();
    let mut targets = Vec::new();
    let mut descriptions = String::new();
    for tool in tools
        .map(AgentStepTools::list)
        .transpose()?
        .unwrap_or_default()
    {
        match tool {
            AttachedTool::Callback(name) => {
                if !callbacks.iter().flatten().any(|tool| tool.name == name) {
                    return Err(format!("The attached tool {name} is unavailable.").into());
                }
                grants.push(name);
            }
            AttachedTool::Node { id, name, kind } => {
                let key = format!("{NODE}{}", id.as_str());
                write!(descriptions, "\n{key}: {name} ({kind})")?;
                targets.push(Value::String(key));
            }
        }
    }
    if let Some(callbacks) = callbacks {
        callbacks.retain(|tool| {
            allowed
                .workflow_callback(&tool.name, grants.contains(&tool.name))
                .is_some()
        });
    }
    for (index, helper) in opening.helpers.iter().enumerate() {
        let binding = helper
            .binding
            .as_ref()
            .map(|binding| {
                serde_json::from_value::<AgentBindingOverrides>(serde_json::to_value(binding)?)
            })
            .transpose()?;
        let (name, description) = helper_description(
            pool,
            session_id,
            helper.definition,
            binding.and_then(|binding| binding.provider_name),
        )
        .await
        .map_err(|error| AgentStepRefusal(error.into_step_error()))?;
        let key = format!("{HELPER}{index}");
        write!(
            descriptions,
            "\n{key}: {} (team member). {description}",
            name.as_str()
        )?;
        targets.push(Value::String(key));
    }
    if !targets.is_empty() {
        let mut tool = ATTACHED_TOOL.callback_tool();
        if allowed.workflow_callback(&tool.name, true).is_none() {
            return Ok(());
        }
        tool.description.push_str(&descriptions);
        tool.input_schema
            .get_mut("properties")
            .expect("the tool has two fields")["target"]["enum"] = Value::Array(targets);
        callbacks.get_or_insert_with(Vec::new).push(tool);
    }
    Ok(())
}

impl QueueAdmission {
    /// Only the calling session's live run can use its pinned targets.
    pub(super) fn workflow_caller(
        &self,
        session_id: SessionId,
        run_id: RunId,
    ) -> Result<Arc<WorkflowTurn>, PortError> {
        self.lock()
            .workflows
            .get(&run_id)
            .and_then(Weak::upgrade)
            .filter(|turn| {
                turn.session_id == session_id
                    && !turn.signals.canceled.is_cancelled()
                    && turn.signals.status.borrow().ended.is_none()
            })
            .ok_or_else(|| "The calling workflow step is no longer running.".into())
    }
}

impl RunQueue {
    /// Losing the caller prevents a new effect. Only the workflow cancels admitted work.
    pub async fn call_workflow_tool(
        self: &Arc<Self>,
        invocation: CallbackToolInvocation,
    ) -> CallbackToolResult {
        let admission = self.admission();
        let turn = match admission.workflow_caller(invocation.session_id, invocation.run_id) {
            Ok(turn) => turn,
            Err(error) => {
                return CallbackToolResult::Denied {
                    error: Some(error.to_string()),
                };
            }
        };
        let (Some(level), Some(standing)) =
            (invocation.acting_level(), invocation.standing.as_ref())
        else {
            return CallbackToolResult::expired();
        };
        let receipt = standing
            .native_request_key
            .clone()
            .map(|key| {
                invocation
                    .bridge_digest(None)
                    .map(|digest| AttachedReceipt {
                        key,
                        digest,
                        workflow: turn.opening.step.workflow_run_id,
                        execution: turn.opening.step.execution_index.get(),
                    })
            })
            .transpose();
        let redaction = Arc::clone(&turn.scope.redaction);
        let abandoned = CancellationToken::new();
        let _guard = abandoned.clone().drop_guard();
        let original = Arc::downgrade(&turn);
        let standing = standing
            .clone()
            .until(abandoned.clone().cancelled_owned())
            .until(turn.signals.canceled.clone().cancelled_owned())
            .requiring(move || {
                !abandoned.is_cancelled()
                    && original.upgrade().is_some_and(|turn| {
                        turn.admission
                            .workflow_caller(turn.session_id, turn.run_id)
                            .is_ok_and(|current| Arc::ptr_eq(&current, &turn))
                    })
            });
        let queue = Arc::clone(self);
        let task = admission.tasks.spawn(async move {
            let receipt = receipt?;
            let arguments = serde_json::from_value(Value::Object(invocation.arguments))?;
            CallbackWrite::Action
                .submit(Some(&standing), |guard| {
                    queue.invoke(
                        &turn,
                        arguments,
                        level,
                        receipt,
                        guard.expect("a hosted workflow call"),
                    )
                })
                .await
        });
        match task.await {
            Ok(Ok(reply)) => reply,
            Ok(Err(error))
                if error
                    .downcast_ref::<QueueError>()
                    .is_some_and(QueueError::is_canceled)
                    || error
                        .downcast_ref::<DomainError>()
                        .is_some_and(|error| error.code == RefusalCode::AuthCallerRefused) =>
            {
                CallbackToolResult::expired()
            }
            Ok(Err(error)) => {
                let words = match error.downcast::<AgentStepRefusal>() {
                    Ok(refused) => failure_message(refused.0),
                    Err(error) => error.to_string(),
                };
                CallbackToolResult::Failed {
                    error: Some(redaction.scrub(&words).into_owned()),
                }
            }
            Err(error) => CallbackToolResult::Failed {
                error: Some(redaction.scrub(&error.to_string()).into_owned()),
            },
        }
    }

    async fn invoke(
        &self,
        turn: &WorkflowTurn,
        arguments: WorkflowToolArguments,
        level: PermissionLevel,
        receipt: Option<AttachedReceipt>,
        guard: AppendCancellation,
    ) -> Result<CallbackToolResult, PortError> {
        let Some(receipt) = receipt else {
            return self
                .run_tool(turn, arguments, level, guard, None, false)
                .await;
        };
        let _call = guard
            .prepare(turn.calls.acquire(receipt.key.clone()))
            .await
            .ok_or(QueueError::Canceled)?;
        let deps = &turn.admission.deps;
        let lookup = receipt.clone();
        let progress = deps
            .pool
            .read(ReadLength::Short, move |db| lookup.read(db))
            .await?;
        QueueError::check_admission(Some(&guard))?;
        let recovering = match progress {
            AttachedProgress::New(write) => {
                deps.recorder.record_dispatch(vec![write]).await?;
                false
            }
            AttachedProgress::Answer(ToolAnswer::Output(output)) => {
                return Ok(turn.completed(output));
            }
            AttachedProgress::Answer(ToolAnswer::Failed(error)) => {
                return Ok(CallbackToolResult::Failed { error: Some(error) });
            }
            // The MCP port reads its answer from the same row and restores native media.
            AttachedProgress::Answer(ToolAnswer::Mcp(_)) | AttachedProgress::Pending => true,
        };
        let result = self
            .run_tool(
                turn,
                arguments,
                level,
                guard.clone(),
                Some(&receipt),
                recovering,
            )
            .await;
        let answer = match &result {
            Ok(CallbackToolResult::Completed {
                output: Some(output),
                ..
            }) => Some(ToolAnswer::Output(output.clone())),
            // A failed rejoin cannot settle a still-pending child or server command.
            Err(error)
                if !recovering && !guard.is_canceled() && !*turn.admission.stopping.borrow() =>
            {
                let words = match error.downcast_ref::<AgentStepRefusal>() {
                    Some(refused) => failure_message(refused.0.clone()),
                    None => error.to_string(),
                };
                Some(ToolAnswer::Failed(
                    turn.scope.redaction.scrub(&words).into_owned(),
                ))
            }
            _ => None,
        };
        if let Some(answer) = answer {
            deps.recorder
                .record_dispatch(vec![receipt.finish(answer)])
                .await?;
        }
        result
    }

    async fn run_tool(
        &self,
        turn: &WorkflowTurn,
        arguments: WorkflowToolArguments,
        level: PermissionLevel,
        guard: AppendCancellation,
        receipt: Option<&AttachedReceipt>,
        recovering: bool,
    ) -> Result<CallbackToolResult, PortError> {
        QueueError::check_admission(Some(&guard))?;
        let cancel = turn.signals.canceled.child_token();
        let WorkflowToolArguments { target, input } = arguments;
        let wait_for_tool = || {
            let place = turn.admission.lock().places.get(&turn.run_id).cloned();
            place.map(|place| place.wait_for_tool())
        };
        let (request, tools, _waiting) = if let Some(node) = target.strip_prefix(NODE) {
            let node_id = WorkflowNodeId::new(node.to_owned()).ok_or("Choose a workflow tool.")?;
            let edges = turn
                .scope
                .tools
                .as_ref()
                .ok_or("This step has no attached tools.")?;
            let waiting = edges
                .needs_admission(&node_id)
                .then(wait_for_tool)
                .flatten();
            match edges
                .call(
                    level,
                    node_id,
                    input,
                    cancel.clone(),
                    AttachedCall::new(guard.clone(), turn.run_id, receipt.cloned(), recovering),
                )
                .await?
            {
                AttachedToolResult::Output(output) => return Ok(turn.completed(output)),
                AttachedToolResult::Mcp(reply) => {
                    // The workflow scrubbed the JSON and the decoded media before encoding.
                    return Ok(CallbackToolResult::Mcp(serde_json::from_value(reply)?));
                }
                AttachedToolResult::Peer { request, tools } => (request, tools, waiting),
            }
        } else if let Some(index) = target.strip_prefix(HELPER) {
            let position = index.parse::<usize>()?;
            if index != position.to_string() {
                return Err("Choose one of this team's sidekicks.".into());
            }
            let request = turn.member_task(position, input, level)?;
            (request, None, wait_for_tool())
        } else {
            return Err("Choose one of the attached tools.".into());
        };
        if cancel.is_cancelled() {
            return Err("The tool call was canceled.".into());
        }
        let scope = AgentStepScope {
            processes: Arc::clone(&turn.scope.processes),
            redaction: Arc::clone(&turn.scope.redaction),
            caller: Some(turn.run_id),
            tools,
        };
        let previous = match receipt.filter(|_| recovering) {
            Some(receipt) => {
                SendKey {
                    id: receipt.key.clone(),
                    digest: Some(receipt.digest.clone()),
                }
                .read(&turn.admission.deps.pool, turn.session_id)
                .await?
            }
            None => None,
        };
        QueueError::check_admission(Some(&guard))?;
        let peer = if let Some(item) = previous {
            let (prior, state) =
                stored::read_turn(self.admission(), request.step, scope, Some(item))
                    .await?
                    .ok_or("The original workflow agent is unavailable.")?;
            prior.attach(state).await?
        } else {
            self.run_workflow_agent(request, scope, Some(guard), receipt)
                .await?
        };
        let outcome = tokio::select! {
            biased;
            () = cancel.cancelled() => {
                peer.cancel().await?;
                return Err("The sidekick task was canceled.".into());
            }
            outcome = peer.outcome() => outcome?,
        };
        match outcome {
            AgentStepOutcome::Completed { items, .. } => items
                .into_iter()
                .next()
                .map(|item| turn.completed(item.json.0))
                .ok_or_else(|| "The sidekick returned no answer.".into()),
            AgentStepOutcome::Failed { error } => Err(failure_message(error).into()),
            AgentStepOutcome::AccountSpent { .. } => {
                Err("The sidekick reached its account limit.".into())
            }
        }
    }
}

impl WorkflowTurn {
    fn completed(&self, mut output: Value) -> CallbackToolResult {
        self.scope.redaction.scrub_json(&mut output);
        CallbackToolResult::Completed {
            output: Some(output),
            session_links: Vec::new(),
        }
    }

    fn member_task(
        &self,
        index: usize,
        input: Map<String, Value>,
        permission_level: PermissionLevel,
    ) -> Result<AgentStepRequest, PortError> {
        let member = self
            .opening
            .helpers
            .get(index)
            .ok_or("Choose one of this team's sidekicks.")?;
        let task = input
            .get("task")
            .and_then(Value::as_str)
            .filter(|task| !task.trim().is_empty())
            .ok_or("Give the sidekick a task.")?;
        let mut params = Map::new();
        params.insert(
            "definition".into(),
            serde_json::to_value(member.definition)?,
        );
        if let Some(binding) = &member.binding {
            params.insert("binding".into(), serde_json::to_value(binding)?);
        }
        params.insert("prompt".into(), Value::String(task.to_owned()));
        Ok(AgentStepRequest {
            session_id: self.session_id,
            step: self.opening.step.clone(),
            node_key: self.node_key.clone(),
            working_folder: self.opening.working_folder.as_str().into(),
            permission_level,
            params,
        })
    }
}

fn failure_message(error: WorkflowStepError) -> String {
    match error {
        WorkflowStepError::Uncoded(error) => error.message.as_str().to_owned(),
        WorkflowStepError::Coded(error) => error.message.as_str().to_owned(),
        WorkflowStepError::AgentResolution(error) => error.message.as_str().to_owned(),
    }
}
