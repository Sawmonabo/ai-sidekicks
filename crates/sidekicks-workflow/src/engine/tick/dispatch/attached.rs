//! Tool edges belong to one step's pinned graph. Each call gets a fresh executor and gate
//! ticket. Its output goes to the calling agent alone.

use std::collections::HashMap;
use std::sync::Arc;

use futures::future::BoxFuture;
use serde_json::{Map, Value};
use sidekicks_contracts::session::controls::methods::PermissionLevel;
use sidekicks_contracts::wire::AnyValue;
use sidekicks_contracts::workflow::definition::document::WorkflowNodeId;
use sidekicks_contracts::workflow::definition::item::WorkflowItem;
use sidekicks_contracts::workflow::run::step::record::{WorkflowPayloadRef, WorkflowStepKey};
use tokio_util::sync::CancellationToken;

use super::run::execute;
use super::{StepDispatch, error_members, prepare_program_admission};
use crate::engine::ports::attached::{
    AgentStepScope, AgentStepTools, AttachedCall, AttachedTool, AttachedToolResult,
};
use crate::engine::ports::{AdmissionOutcome, AgentStepRun, PortError, StepAdmissionTicket};
use crate::engine::tick::live_runs::{LiveRun, LiveStep};
use crate::engine::tick::{ReadyStep, RunScope, RunSnapshot, StepSettlement};
use crate::expressions::lineage::StepOutputs;
use crate::kinds::developer::{callback_tool, mcp_tool};
use crate::kinds::flow::loop_items::LoopPass;
use crate::kinds::{StepAdmissionNeed, StepFailure, StepOutcome};

#[derive(Clone)]
struct AttachedNodes {
    dispatch: StepDispatch,
    scope: Arc<RunScope>,
    step: WorkflowStepKey,
    run_index: u64,
    outputs: Arc<StepOutputs>,
    variables: Arc<Map<String, Value>>,
    loops: Arc<HashMap<WorkflowNodeId, Arc<LoopPass>>>,
    ancestors: Vec<WorkflowNodeId>,
}

impl StepDispatch {
    /// Captures the same bindings as the calling node. Only calls themselves execute the edges.
    pub(super) fn agent_scope(
        &self,
        scope: &Arc<RunScope>,
        snapshot: &RunSnapshot,
        step: &WorkflowStepKey,
        run_index: u64,
    ) -> AgentStepScope {
        let tools = scope.tools.contains_key(&step.node_id).then(|| {
            Arc::new(AttachedNodes {
                dispatch: self.clone(),
                scope: Arc::clone(scope),
                step: step.clone(),
                run_index,
                outputs: Arc::clone(&snapshot.outputs),
                variables: Arc::clone(&snapshot.run_variables),
                loops: Arc::clone(&snapshot.loop_passes),
                ancestors: Vec::new(),
            }) as Arc<dyn AgentStepTools>
        });
        AgentStepScope {
            processes: Arc::clone(&self.ports.processes),
            redaction: Arc::clone(&scope.redaction),
            tools,
            caller: None,
        }
    }

    /// Restores a parked agent's tool bindings from the pinned run. The queue retains its
    /// admitted permission level and supplies it on each call.
    pub(crate) fn reattach_agent_run<'call>(
        &'call self,
        live: &LiveRun,
        step: &'call LiveStep,
    ) -> BoxFuture<'call, Result<Option<Box<dyn AgentStepRun>>, PortError>> {
        let tools = live.scope.tools.contains_key(&step.step.node_id).then(|| {
            Arc::new(AttachedNodes {
                dispatch: self.clone(),
                scope: Arc::clone(&live.scope),
                step: step.step.clone(),
                run_index: step.run_index,
                outputs: Arc::new(live.outputs.clone()),
                variables: Arc::clone(&live.run_variables),
                loops: Arc::new(live.walk.loop_passes()),
                ancestors: Vec::new(),
            }) as Arc<dyn AgentStepTools>
        });
        self.ports.agent_steps.reattach(
            &step.step,
            AgentStepScope {
                processes: Arc::clone(&self.ports.processes),
                redaction: Arc::clone(&live.scope.redaction),
                tools,
                caller: None,
            },
        )
    }
}

impl AgentStepTools for AttachedNodes {
    fn list(&self) -> Result<Vec<AttachedTool>, PortError> {
        self.scope.tools[&self.step.node_id]
            .iter()
            .map(|id| {
                let node = &self.scope.nodes[id];
                if node.kind.0.as_str() == callback_tool::KIND {
                    let name = node
                        .params
                        .as_map()
                        .get(callback_tool::TOOL_PARAM)
                        .and_then(|value| value.0.as_str())
                        .ok_or("Choose an app tool for this sidekick.")?;
                    return Ok(AttachedTool::Callback(name.to_owned()));
                }
                Ok(AttachedTool::Node {
                    id: id.clone(),
                    name: node.name.as_str().to_owned(),
                    kind: node.kind.0.as_str().to_owned(),
                })
            })
            .collect()
    }

    fn needs_admission(&self, target: &WorkflowNodeId) -> bool {
        if !self.scope.tools[&self.step.node_id].contains(target) {
            return false;
        }
        let node = &self.scope.nodes[target];
        self.dispatch
            .kinds
            .kind_of(node)
            .is_some_and(|kind| kind.executor.admission_need(node) != StepAdmissionNeed::Unweighed)
    }

    fn call(
        &self,
        level: PermissionLevel,
        target: WorkflowNodeId,
        input: Map<String, Value>,
        cancel: CancellationToken,
        call: AttachedCall,
    ) -> BoxFuture<'_, Result<AttachedToolResult, PortError>> {
        Box::pin(self.execute_target(level, target, input, cancel, call))
    }
}

impl AttachedNodes {
    async fn execute_target(
        &self,
        level: PermissionLevel,
        target: WorkflowNodeId,
        input: Map<String, Value>,
        cancel: CancellationToken,
        call: AttachedCall,
    ) -> Result<AttachedToolResult, PortError> {
        if !self.scope.tools[&self.step.node_id].contains(&target) {
            return Err("This tool is not attached to the calling sidekick.".into());
        }
        if target == self.step.node_id || self.ancestors.contains(&target) {
            return Err("This sidekick is already waiting for the call to finish.".into());
        }
        let step = WorkflowStepKey {
            node_id: target,
            ..self.step.clone()
        };
        let (node, kind) = self.dispatch.look_up_step(&self.scope, &step);
        if node.kind.0.as_str() == callback_tool::KIND {
            return Err("Call this session tool by its own name.".into());
        }
        let admission = kind.executor.admission_need(node);
        let task = if matches!(admission, StepAdmissionNeed::OwnRun) {
            Some(
                input
                    .get("task")
                    .and_then(Value::as_str)
                    .filter(|task| !task.trim().is_empty())
                    .ok_or("Give the sidekick a task.")?
                    .to_owned(),
            )
        } else {
            None
        };
        let item = WorkflowItem {
            json: AnyValue(Value::Object(input)),
            binary: None,
            paired_item: None,
            error: None,
        };
        let mut inputs = vec![Vec::new(); kind.spec.inputs.as_slice().len()];
        let slot = kind
            .spec
            .inputs
            .as_slice()
            .iter()
            .position(|slot| !slot.is_tool())
            .ok_or("The node has no input.")?;
        inputs[slot].push(item);
        let mut ready = ReadyStep {
            step,
            inputs,
            run_index: self.run_index,
            input_ref: WorkflowPayloadRef::Inline { items: Vec::new() },
            is_taken_back: call.recovering,
            is_continuing: false,
        };
        let snapshot = RunSnapshot {
            loop_passes: Arc::clone(&self.loops),
            outputs: Arc::clone(&self.outputs),
            run_variables: Arc::clone(&self.variables),
            permission_level: level,
        };
        if call.recovering && task.is_none() && node.kind.0.as_str() != mcp_tool::KIND {
            return Err("The interrupted tool call’s outcome is unknown.".into());
        }
        let mut context = self
            .dispatch
            .launch(&self.scope, &snapshot, &ready, kind, cancel.clone())
            .await
            .map_err(failed_call)?;
        let call = Arc::new(call);
        call.check()?;
        context.tool_call = Some(Arc::clone(&call));
        if cancel.is_cancelled() {
            return Err("The tool call was canceled.".into());
        }
        if let Some(task) = task {
            let StepOutcome::AgentRun(mut request) = execute(node, kind, &context, ready.inputs)
                .await
                .map_err(failed_call)?
            else {
                return Err("The sidekick did not prepare a run.".into());
            };
            let prompt = request
                .params
                .get("prompt")
                .and_then(Value::as_str)
                .ok_or("The sidekick needs a prompt.")?;
            let words = format!("{prompt}\n\n{task}");
            request
                .params
                .insert("prompt".to_owned(), Value::String(words));
            let tools = self.scope.tools.contains_key(&node.id).then(|| {
                let mut peer = self.clone();
                peer.ancestors.push(self.step.node_id.clone());
                peer.step = ready.step;
                Arc::new(peer) as Arc<dyn AgentStepTools>
            });
            return Ok(AttachedToolResult::Peer { request, tools });
        }
        if let StepAdmissionNeed::Gate(shape) = admission {
            let work =
                prepare_program_admission(shape, context.node_key.clone(), &mut ready.inputs)?;
            let ticket: Arc<dyn StepAdmissionTicket> =
                Arc::from(self.dispatch.ports.admission.enqueue(work));
            let mut admitted = ticket.admitted();
            let waiting = admitted.wait_for(Option::is_some);
            let outcome = tokio::select! {
                biased;
                () = cancel.cancelled() => return Err("The tool call was canceled.".into()),
                outcome = AttachedCall::prepare(Some(&call), waiting) => *outcome??,
            };
            if cancel.is_cancelled() {
                return Err("The tool call was canceled.".into());
            }
            if outcome != Some(AdmissionOutcome::Admitted) {
                return Err("The tool left the memory queue.".into());
            }
            context.admission = Some(ticket);
            call.check()?;
        }
        let answer = self
            .dispatch
            .run_executor(node, kind, &context, ready.inputs)
            .await;
        call.check()?;
        match answer {
            Some(StepSettlement::Completed { outputs, .. }) => {
                let mut items: Vec<_> = outputs.into_iter().flatten().collect();
                // A main path can continue with a failed item's input. That input is never a
                // tool's answer, even if the caller supplied something resembling an MCP reply.
                if let Some(error) = items.iter_mut().find_map(|item| item.error.take()) {
                    return Err(failed_call(StepFailure::Failed(Box::new(error))));
                }
                if node.kind.0.as_str() == mcp_tool::KIND {
                    let item = items.pop().ok_or("The tool returned no answer.")?;
                    let reply = mcp_tool::attached_reply(&context, item).await?;
                    return Ok(AttachedToolResult::Mcp(reply));
                }
                let output = if items.len() == 1 {
                    items.remove(0).json.0
                } else {
                    Value::Array(items.into_iter().map(|item| item.json.0).collect())
                };
                Ok(AttachedToolResult::Output(output))
            }
            Some(StepSettlement::Failed { failure, .. }) => Err(failed_call(failure)),
            _ => Err("The tool call did not complete.".into()),
        }
    }
}

fn failed_call(mut failure: StepFailure) -> PortError {
    if let Some(error) = failure.error_mut() {
        error_members(error).0.as_str().to_owned().into()
    } else if let StepFailure::Declined {
        words: Some(words), ..
    } = failure
    {
        words.as_str().to_owned().into()
    } else {
        "The person declined this tool call.".into()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use serde_json::json;
    use sidekicks_contracts::session::controls::methods::PermissionLevel;
    use sidekicks_contracts::workflow::run::trigger::WorkflowRunMode;
    use sidekicks_store::database::writer::test_file::TestDatabase;
    use tokio_util::sync::CancellationToken;

    use super::super::tests::test_node;
    use super::super::{test_dispatch, test_ready_step, test_run_snapshot};
    use super::{AttachedCall, AttachedToolResult};
    use crate::engine::tick::test_run_scope;
    use crate::engine::tick::walk::RunGraph;
    use crate::kinds::agent;
    use crate::schema::schema_parts;

    #[tokio::test]
    async fn a_peer_takes_its_callers_task_but_only_its_own_tools() {
        let database = TestDatabase::new(schema_parts());
        let (dispatch, _reports) = test_dispatch(&database, Vec::from(agent::kinds()));
        let node = |id| {
            test_node(&json!({
                "id": id, "kind":"agent.run", "name": id, "params":{"prompt":"Check the change."}
            }))
        };
        let lead = node("lead");
        let peer = node("peer");
        let nested = node("nested");
        let mut scope = test_run_scope(
            WorkflowRunMode::Manual,
            vec![lead.clone(), peer.clone(), nested.clone()],
        );
        let edge = |source, target| {
            serde_json::from_value(json!({
            "id": format!("{source}-{target}"), "source": source, "sourceHandle":"outputs/tool/0",
            "target": target, "targetHandle":"inputs/tool/0"
        })).expect("a tool edge")
        };
        scope.tools = RunGraph::new(
            &scope.nodes,
            &lead.id,
            &[
                edge("peer", "lead"),
                edge("nested", "peer"),
                edge("lead", "peer"),
            ],
            &dispatch.kinds,
        )
        .expect("a pinned graph")
        .tools;
        let ready = test_ready_step(&scope, &lead, vec![]);
        let tools = dispatch
            .agent_scope(&Arc::new(scope), &test_run_snapshot(&lead), &ready.step, 0)
            .tools
            .expect("the lead has a peer");
        let task = || serde_json::from_value(json!({"task":"Read the tests."})).expect("a task");
        let level = PermissionLevel::Ask;
        let call = || {
            AttachedCall::new(
                CancellationToken::new().into(),
                sidekicks_contracts::run::id::RunId::new(
                    ready.step.workflow_run_id.text().as_str(),
                )
                .expect("a workflow UUID"),
                None,
                false,
            )
        };
        assert!(
            tools
                .call(
                    level,
                    nested.id.clone(),
                    task(),
                    CancellationToken::new(),
                    call()
                )
                .await
                .is_err()
        );
        let AttachedToolResult::Peer {
            request,
            tools: Some(peers_tools),
        } = tools
            .call(
                level,
                peer.id.clone(),
                task(),
                CancellationToken::new(),
                call(),
            )
            .await
            .expect("an attached peer")
        else {
            panic!("the peer should be runnable")
        };
        assert_eq!(
            request.params["prompt"],
            "Check the change.\n\nRead the tests."
        );
        assert!(
            peers_tools
                .call(level, lead.id, task(), CancellationToken::new(), call())
                .await
                .is_err()
        );
        let AttachedToolResult::Peer { request, .. } = peers_tools
            .call(
                level,
                nested.id.clone(),
                task(),
                CancellationToken::new(),
                call(),
            )
            .await
            .expect("the peer can delegate")
        else {
            panic!("a nested peer")
        };
        assert_eq!(request.step.node_id, nested.id);
    }
}
