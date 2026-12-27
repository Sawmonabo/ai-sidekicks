//! A step's launch, which its driver runs before the step's executor or agent run starts: before
//! its turn in the memory gate's line for a step that waits at the gate or makes its own run, and
//! after the dispatch admits it for any other. Its secrets resolve, its params are read and its
//! templates opened on the expression thread, and its context is built.

use std::sync::Arc;

use sidekicks_contracts::workflow::definition::item::WorkflowItem;
use tokio_util::sync::CancellationToken;

use super::StepDispatch;
use crate::engine::event_record::{EngineFault, EngineIntent, EngineOutcome};
use crate::engine::ports::WorkflowNodeKey;
use crate::engine::tick::node_settings::main_inputs;
use crate::engine::tick::{ReadyStep, RunScope, RunSnapshot};
use crate::expressions::bindings::ExpressionBindings;
use crate::expressions::lineage::StepKey;
use crate::kinds::step_context::{StepContext, StepContextParts, StepParams};
use crate::kinds::{NodeKind, StepFailure, uncoded_step_error};
use crate::secrets::resolution::resolve_node_secrets;

impl StepDispatch {
    /// Launches `ready`, a step of kind `kind` in the run of `scope`, reading `snapshot`: resolves
    /// its node's secrets, reads its params, opens its templates on the expression thread when it
    /// has any, and builds its context around `cancel`, holding no place at the memory gate yet.
    /// Its inputs arrive already cut for an execute-once node. Reports nothing; fails
    /// when a secret, a param or a template does, preserving uncertainty for an interrupted
    /// tool and recording failed keychain or secret reads in the engine's record first.
    pub(crate) async fn launch(
        &self,
        scope: &RunScope,
        snapshot: &RunSnapshot,
        ready: &ReadyStep,
        kind: &NodeKind,
        cancel: CancellationToken,
    ) -> Result<StepContext, StepFailure> {
        let record = self
            .recorder
            .for_run(scope.run_id, Arc::clone(&scope.redaction));
        let intent = record
            .intent(Some(&ready.step), EngineIntent::DispatchingStep)
            .await;
        let context = self
            .prepare_context(scope, snapshot, ready, kind, cancel)
            .await
            .map_err(|failure| failure.before_tool_receipt(ready.recovering_tool(scope)));
        let outcome = match &context {
            Ok(_) => EngineOutcome::Done,
            Err(failure) => EngineOutcome::LaunchFailed(failure),
        };
        record.outcome(intent, outcome).await;
        context
    }

    async fn prepare_context(
        &self,
        scope: &RunScope,
        snapshot: &RunSnapshot,
        ready: &ReadyStep,
        kind: &NodeKind,
        cancel: CancellationToken,
    ) -> Result<StepContext, StepFailure> {
        let node = scope
            .nodes
            .get(&ready.step.node_id)
            .expect("the step's driver looked its node up in the run's nodes");
        let resolved = resolve_node_secrets(
            &self.reads,
            &self.secrets,
            scope.project.as_ref(),
            &kind.spec,
            &node.params,
        )
        .await;
        let secrets = match resolved {
            Ok(secrets) => secrets,
            Err(refusal) => {
                if refusal.has_failure_underneath() {
                    self.record_fault(scope, &ready.step, EngineFault::SecretReadFailed, &refusal)
                        .await;
                }
                let error = refusal.into_step_error(&self.reads, scope.project).await;
                return Err(StepFailure::Failed(Box::new(error)));
            }
        };
        let (params, templates) = StepParams::read(
            &node.params,
            kind.shell_line_param,
            kind.spec.kind.0.as_str(),
        )
        .map_err(|refusal| {
            StepFailure::Failed(Box::new(uncoded_step_error(refusal.to_string())))
        })?;
        let expressions = if templates.is_empty() {
            None
        } else {
            let input_items: Arc<[WorkflowItem]> = main_inputs(&kind.spec, &ready.inputs)
                .next()
                .map_or_else(|| Arc::from([]), |items| Arc::from(items.as_slice()));
            let bindings = ExpressionBindings {
                step: StepKey {
                    node_id: ready.step.node_id.clone(),
                    execution_index: ready.step.execution_index.get(),
                },
                input_items,
                references: node.expression_bindings.clone(),
                steps: Arc::clone(&snapshot.outputs),
                node_params: Arc::clone(&scope.node_params),
                run_index: ready.run_index,
                run_started_at: scope.run_started_at,
                time_zone: scope.time_zone.clone(),
                environment_rows: Arc::clone(&scope.environment_rows),
                run_variables: Arc::clone(&snapshot.run_variables),
                kept_values: Arc::clone(&scope.kept_values),
                run_id: scope.run_id,
                run_trigger: scope.trigger.clone(),
                workflow_id: scope.workflow_id,
                workflow_name: scope.workflow_name.clone(),
            };
            let opened = self
                .evaluator
                .open_step(bindings, templates, &cancel)
                .await
                .map_err(|error| {
                    StepFailure::Failed(Box::new(uncoded_step_error(error.to_string())))
                })?;
            Some(opened)
        };
        Ok(StepContext::new(StepContextParts {
            page: Arc::clone(&scope.page),
            file_writes: self.ports.file_writes.clone(),
            session_id: scope.session_id,
            step: ready.step.clone(),
            workflow_version_id: scope.workflow_version_id,
            node_key: WorkflowNodeKey::new(scope.workflow_id, &node.id),
            node_name: node.name.clone(),
            loop_batch: snapshot.loop_passes.get(&node.id).map(|pass| {
                crate::kinds::flow::loop_items::LoopBatch {
                    pass: Arc::clone(pass),
                    outputs: Arc::clone(&snapshot.outputs),
                    execute_once: node.execute_once == Some(true),
                }
            }),
            run_index: ready.run_index,
            permission_level: snapshot.permission_level,
            place: scope.place.clone(),
            working_folder: crate::wsl::working_folder(scope, self.ports.processes.as_ref())
                .await
                .map_err(|error| {
                    StepFailure::Failed(Box::new(uncoded_step_error(error.to_string())))
                })?,
            project: scope.project,
            provider: scope.provider.clone(),
            environment_rows: Arc::clone(&scope.environment_rows),
            secrets,
            cancel,
            redaction: Arc::clone(&scope.redaction),
            admission: None,
            step_actions: Arc::clone(&self.ports.step_actions),
            processes: Arc::clone(&self.ports.processes),
            payloads: Arc::clone(&self.ports.payloads),
            http: self.http.clone(),
            process_captures: Arc::clone(&self.ports.process_captures),
            tool_calls: Arc::clone(&self.ports.tool_calls),
            recovering_tool: ready.recovering_tool(scope),
            params,
            expressions,
        }))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use serde_json::{Value, json};
    use sidekicks_contracts::workflow::definition::document::WorkflowNode;
    use sidekicks_contracts::workflow::run::trigger::WorkflowRunMode;
    use sidekicks_store::database::writer::test_file::TestDatabase;
    use tokio::time::timeout;
    use tokio_util::sync::CancellationToken;

    use sidekicks_store::database::connection::read_pool::DatabaseReadPool;

    use super::super::tests::WAIT;
    use super::super::{test_dispatch_recording, test_ready_step, test_run_snapshot};
    use crate::engine::event_record::{EngineFault, EngineRecorder};
    use crate::engine::ports::{EngineRecordSink, KeptEngineRecords, refusing_engine_ports};
    use crate::engine::tick::test_run_scope;
    use crate::kinds::{NodeKind, NodeKindTable, PassThroughExecutor, StepFailure, test_kind};
    use crate::schema::schema_parts;
    use crate::secrets::resolution::STEP_SECRET_STATEMENT_CAPACITY;

    /// A kind whose inputs are a tool input, then a main one, and whose `token` param is
    /// sensitive.
    fn tool_then_main_kind() -> NodeKind {
        test_kind(
            json!({
                "kind": "test.greet", "version": 1, "category": "developer",
                "displayName": "Greet", "description": "A test kind.", "icon": "test",
                "outputsDeriveFromParams": false,
                "inputs": [
                    { "type": "tool", "id": "inputs/tool/0", "label": "Tool" },
                    { "type": "main", "id": "inputs/main/0", "label": "In" },
                ],
                "outputs": [{ "type": "main", "id": "outputs/main/0", "label": "Out" }],
                "params": [
                    { "id": "token", "label": "Token", "type": "string", "sensitive": true },
                ],
            }),
            None,
            Box::new(PassThroughExecutor),
        )
    }

    /// The node `greet` of the test kind holding `params`.
    fn greet_node(params: &Value) -> WorkflowNode {
        serde_json::from_value(json!({
            "id": "greet", "kind": "test.greet", "kindVersion": 1, "name": "Greet", "order": 0,
            "params": params,
        }))
        .expect("the test's node reads")
    }

    /// A secret whose record cannot be read fails the step, and the failure goes to the engine's
    /// record with its causes, not its top message alone, in the record the run start wrote the
    /// run's earlier line in: the same life, the run's next sequence. Mutations: skip the record;
    /// record only the top message; build the dispatch a recorder of its own.
    #[tokio::test]
    async fn a_failed_secret_read_goes_to_the_record_with_its_causes() {
        const OPEN_FAILED: &str = "a read-only connection to the database could not be opened: ";
        let database = TestDatabase::new(schema_parts());
        let node = greet_node(&json!({ "token": "secret://shared/deploy-key" }));
        let scope = test_run_scope(WorkflowRunMode::Manual, vec![node.clone()]);
        let ready = test_ready_step(&scope, &node, vec![Vec::new()]);
        let sink = Arc::new(KeptEngineRecords::default());
        let recorder = Arc::new(EngineRecorder::new(
            Arc::clone(&sink) as Arc<dyn EngineRecordSink>
        ));
        recorder
            .for_run(scope.run_id, Arc::clone(&scope.redaction))
            .fault(
                None,
                EngineFault::HeldStartLeftBehind,
                &std::io::Error::other("the start's line"),
            )
            .await;
        let (mut dispatch, _reports, _sender) = test_dispatch_recording(
            &database,
            refusing_engine_ports(),
            Arc::new(NodeKindTable::new(Vec::new()).expect("an empty table builds")),
            recorder,
        );
        dispatch.reads = Arc::new(DatabaseReadPool::new(
            database.path().with_file_name("missing.sqlite3"),
            STEP_SECRET_STATEMENT_CAPACITY,
        ));

        let launched = timeout(
            WAIT,
            dispatch.launch(
                &scope,
                &test_run_snapshot(&node),
                &ready,
                &tool_then_main_kind(),
                CancellationToken::new(),
            ),
        )
        .await
        .expect("the launch answers in time");

        assert!(matches!(launched, Err(StepFailure::Failed(_))));
        let lines = sink.lines();
        let [start_line, fault] = lines.as_slice() else {
            panic!("the start's line and one fault are recorded: {lines:?}");
        };
        assert_eq!(fault["record"], json!("secretReadFailed"));
        assert_eq!(fault["lifeId"], start_line["lifeId"]);
        assert_eq!(fault["sequence"], json!(2));
        let error = fault["error"].as_str().expect("the error is text");
        assert!(
            error.starts_with(OPEN_FAILED) && error.len() > OPEN_FAILED.len(),
            "the record lacks the failure's causes: {error}"
        );
    }
}
