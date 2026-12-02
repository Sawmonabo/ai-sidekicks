use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures::future::BoxFuture;
use rstest::rstest;
use secrecy::SecretString;
use serde_json::{Map, Value, json};
use sidekicks_contracts::workflow::definition::document::WorkflowNode;
use sidekicks_contracts::workflow::definition::item::WorkflowItem;
use sidekicks_contracts::workflow::run::step::record::WorkflowStepKey;
use sidekicks_contracts::workflow::run::trigger::WorkflowRunMode;
use sidekicks_ipc::redaction::CREDENTIAL_REDACTION;
use sidekicks_std::mutex_lock::lock;
use sidekicks_store::database::writer::test_file::TestDatabase;
use tokio::sync::{Notify, mpsc};
use tokio::time::timeout;

use super::{test_dispatch, test_ready_step, test_run_snapshot};
use crate::engine::ports::{AgentStepRequest, ScriptedGate, StepAdmission};
use crate::engine::tick::{RunScope, StepReport, StepReportKind, StepSettlement, test_run_scope};
use crate::kinds::step_context::StepContext;
use crate::kinds::{
    NodeExecutor, NodeKind, StepAdmissionNeed, StepFailure, StepOutcome, test_kind,
    uncoded_step_error,
};
use crate::schema::schema_parts;
use crate::secrets::redaction::RunRedaction;

/// The longest a test waits on a report or a signal.
pub(super) const WAIT: Duration = Duration::from_secs(10);

/// How long a test waits to see that nothing happens.
pub(super) const QUIET: Duration = Duration::from_millis(50);

/// The run's secret, which a failure and an output must never carry.
pub(super) const SECRET: &str = "hunter2secretXYZ";

/// What a test executor does.
#[derive(Clone, Copy)]
pub(super) enum Script {
    /// Records how many items each input holds and whether it holds a gate ticket, marks progress,
    /// sets the run variable `answer`, waits for the test's release, then passes its inputs on.
    Progress,
    /// Records the `name` param of its item 0 and gives one item holding it; fails on `fails_on`.
    EchoName {
        /// The name the call fails on.
        fails_on: Option<&'static str>,
    },
    /// Waits for the test's release, marks progress, then waits for its cancel and flags it.
    AwaitCancel,
    /// Fails with a coded failure whose message and details hold the run's secret.
    FailWithSecret,
    /// Gives one item holding the run's secret in its data, a member name and its failure.
    OutputSecret,
    /// Asks for an agent run carrying the params of its item 0.
    AskAgentRun,
    /// Waits for the test's release, then asks as [`Script::AskAgentRun`] does.
    AwaitReleaseThenAskAgentRun,
}

/// What a test executor saw, and the signals between it and the test.
#[derive(Default)]
pub(super) struct ExecutorProbe {
    /// Lets a waiting executor go on.
    release: Notify,
    /// What each call saw, in call order.
    seen: Mutex<Vec<Value>>,
    /// Whether the executor saw its cancel.
    is_canceled: AtomicBool,
    /// Woken once the executor saw its cancel.
    canceled: Notify,
    /// Whether the executor's step held its place at the memory gate.
    is_admitted: AtomicBool,
}

impl ExecutorProbe {
    /// Lets one waiting executor go on; a release with no waiter is kept for the next.
    pub(super) fn release(&self) {
        self.release.notify_one();
    }
}

/// A test executor following its script.
struct ScriptedExecutor {
    /// What it does.
    script: Script,
    /// What its step needs from the memory gate.
    need: StepAdmissionNeed,
    /// What it reports to the test.
    probe: Arc<ExecutorProbe>,
}

impl NodeExecutor for ScriptedExecutor {
    fn execute<'step>(
        &'step self,
        context: &'step StepContext,
        inputs: Vec<Vec<WorkflowItem>>,
    ) -> BoxFuture<'step, Result<StepOutcome, StepFailure>> {
        Box::pin(async move {
            let probe = &self.probe;
            match self.script {
                Script::Progress => {
                    let lengths: Vec<usize> = inputs.iter().map(Vec::len).collect();
                    lock(&probe.seen).push(json!(lengths));
                    probe
                        .is_admitted
                        .store(context.admission.is_some(), Ordering::SeqCst);
                    context.mark_progress();
                    let mut variables = Map::new();
                    variables.insert("answer".to_owned(), json!(42));
                    context.set_run_variables(variables, false);
                    probe.release.notified().await;
                    Ok(StepOutcome::Outputs(inputs))
                }
                Script::EchoName { fails_on } => {
                    let params = context
                        .item_params(0)
                        .await
                        .expect("the call's params evaluate");
                    let name = params["name"]
                        .as_str()
                        .expect("the name is text")
                        .to_owned();
                    lock(&probe.seen).push(json!(name));
                    if fails_on == Some(name.as_str()) {
                        let error = uncoded_step_error(format!("no {name}"));
                        return Err(StepFailure::Failed(Box::new(error)));
                    }
                    Ok(StepOutcome::Outputs(vec![vec![
                        serde_json::from_value(json!({ "json": { "seen": name } }))
                            .expect("the test's item reads"),
                    ]]))
                }
                Script::AwaitCancel => {
                    probe.release.notified().await;
                    context.mark_progress();
                    context.cancel.cancelled().await;
                    probe.is_canceled.store(true, Ordering::SeqCst);
                    probe.canceled.notify_one();
                    Ok(StepOutcome::Outputs(inputs))
                }
                Script::FailWithSecret => Err(StepFailure::Failed(Box::new(
                    serde_json::from_value(json!({
                        "message": format!("token {SECRET} refused"),
                        "code": "workflow.test.refused",
                        "details": {
                            "token": SECRET, "tried": [format!("Bearer {SECRET}")], SECRET: 1,
                        },
                    }))
                    .expect("the test's failure reads"),
                ))),
                Script::OutputSecret => Ok(StepOutcome::Outputs(vec![vec![secret_item()]])),
                Script::AskAgentRun | Script::AwaitReleaseThenAskAgentRun => {
                    if matches!(self.script, Script::AwaitReleaseThenAskAgentRun) {
                        probe.release.notified().await;
                    }
                    let params = context
                        .item_params(0)
                        .await
                        .expect("the item's params evaluate");
                    Ok(StepOutcome::AgentRun(AgentStepRequest {
                        session_id: context.session_id,
                        step: context.step.clone(),
                        node_key: context.node_key.clone(),
                        permission_level: context.permission_level,
                        params: Map::clone(&params),
                    }))
                }
            }
        })
    }

    fn admission_need(&self, _node: &WorkflowNode) -> StepAdmissionNeed {
        self.need
    }
}

/// An item holding the run's secret in its data, nested and as a member name, and in its coded
/// failure's message and details.
pub(super) fn secret_item() -> WorkflowItem {
    serde_json::from_value(json!({
        "json": { "token": SECRET, "headers": [{ "auth": format!("Bearer {SECRET}") }], SECRET: 1 },
        "error": {
            "message": format!("{SECRET} expired"),
            "code": "workflow.test.refused",
            "details": { "token": SECRET },
        },
    }))
    .expect("the test's item reads")
}

/// Asserts that `settlement`, as JSON, carries the mask and nowhere the run's secret.
pub(super) fn assert_masked(settlement: &Value) {
    let text = settlement.to_string();
    assert!(
        !text.contains(SECRET),
        "the secret reached the tick: {text}"
    );
    assert!(
        text.contains(CREDENTIAL_REDACTION),
        "nothing was masked: {text}"
    );
}

/// The kind `test.step` at version 1, one main input and output and a sensitive `token` param,
/// run once per item when `is_per_item`, its executor following `script` and its steps needing
/// `need` from the memory gate.
pub(super) fn scripted_kind(
    script: Script,
    need: StepAdmissionNeed,
    probe: &Arc<ExecutorProbe>,
    is_per_item: bool,
) -> NodeKind {
    let mut spec = json!({
        "kind": "test.step", "version": 1, "category": "developer",
        "displayName": "Step", "description": "A test kind.", "icon": "test",
        "outputsDeriveFromParams": false,
        "inputs": [{ "type": "main", "id": "inputs/main/0", "label": "In" }],
        "outputs": [{ "type": "main", "id": "outputs/main/0", "label": "Out" }],
        "params": [{ "id": "token", "label": "Token", "type": "string", "sensitive": true }],
    });
    if is_per_item {
        spec["perItem"] = json!(true);
    }
    test_kind(
        spec,
        None,
        Box::new(ScriptedExecutor {
            script,
            need,
            probe: Arc::clone(probe),
        }),
    )
}

/// The node `step` of `test.step` at version 1 with no params, each member of `settings` laid
/// over it.
pub(super) fn test_node(settings: &Value) -> WorkflowNode {
    let mut node = json!({
        "id": "step", "kind": "test.step", "kindVersion": 1, "name": "Step", "order": 0,
        "params": {},
    });
    for (member, value) in settings.as_object().expect("the settings are an object") {
        node[member] = value.clone();
    }
    serde_json::from_value(node).expect("the test's node reads")
}

/// `report` of step `step` as JSON, reading every member it carries.
pub(super) fn report_json(report: &StepReport, step: &WorkflowStepKey) -> Value {
    assert_eq!(&report.step, step);
    match &report.kind {
        StepReportKind::WaitingOnMemory { hold_started_at } => {
            json!({ "waitingOnMemory": hold_started_at })
        }
        StepReportKind::Admitted { hold_started_at } => json!({ "admitted": hold_started_at }),
        StepReportKind::Started {
            input_ref,
            permission_level,
            pin_hash,
        } => {
            let mut started = json!({ "inputRef": input_ref, "permissionLevel": permission_level });
            if let Some(pin_hash) = pin_hash {
                started["pinHash"] = json!(pin_hash);
            }
            json!({ "started": started })
        }
        StepReportKind::Progressed => json!("progressed"),
        StepReportKind::Canceling { .. }
        | StepReportKind::BranchesCanceled { .. }
        | StepReportKind::ResumeDue { .. }
        | StepReportKind::RunCapped { .. } => {
            panic!("no dispatched step winds a branch down or comes due")
        }
        StepReportKind::Settled(settlement) => settlement_json(settlement),
    }
}

/// `settlement` as JSON, reading every member it carries.
fn settlement_json(settlement: &StepSettlement) -> Value {
    match settlement {
        StepSettlement::Completed {
            outputs,
            cost,
            log_lines,
            run_variables,
        } => {
            let run_variables: Map<String, Value> = run_variables
                .iter()
                .map(|(name, variable)| {
                    let value = json!({ "value": variable.value, "isKept": variable.is_kept });
                    (name.clone(), value)
                })
                .collect();
            json!({ "completed": {
                "outputs": outputs, "cost": cost, "logLines": log_lines,
                "runVariables": run_variables,
            } })
        }
        StepSettlement::Failed { failure, log_lines } => {
            let failure = match failure {
                StepFailure::Failed(error) => {
                    serde_json::to_value(error).expect("a step failure writes")
                }
                StepFailure::EndsRun(error) => {
                    let error = serde_json::to_value(error).expect("a step failure writes");
                    json!({ "endsRun": error })
                }
                StepFailure::Crashed(error) => {
                    let error = serde_json::to_value(error).expect("a step failure writes");
                    json!({ "crashed": error })
                }
                StepFailure::Declined { words, at } => json!({ "words": words, "at": at }),
            };
            json!({ "failed": { "failure": failure, "logLines": log_lines } })
        }
        StepSettlement::PersonWait {
            wait,
            admission,
            log_lines,
        } => json!({ "personWait": {
            "wait": format!("{wait:?}"), "isAdmitted": admission.is_some(), "logLines": log_lines,
        } }),
        StepSettlement::AccountSpent {
            provider_account_id,
            resets_at,
            run: _,
            records,
        } => json!({ "accountSpent": {
            "providerAccountId": provider_account_id, "resetsAt": resets_at,
            "logLines": records.log_lines,
        } }),
        StepSettlement::Canceled {
            hold_started_at,
            cancellation_reason,
        } => json!({ "canceled": {
            "holdStartedAt": hold_started_at, "cancellationReason": cancellation_reason,
        } }),
    }
}

/// The next report on `received` as JSON, `None` once every driver ended.
pub(super) async fn next_report(
    received: &mut mpsc::Receiver<StepReport>,
    step: &WorkflowStepKey,
) -> Option<Value> {
    timeout(WAIT, received.recv())
        .await
        .expect("the driver reports in time")
        .map(|report| report_json(&report, step))
}

/// Dispatches the first execution of `node`, the only node of `scope`'s run, of `kind`, over an
/// item holding each value of `inputs` on its one input, its steps entering `gate` where one is
/// given, else ports refusing every call. Admits the gate each time the step reports a hold and
/// releases the executor each time it reports progress. Answers the reports `dispatch` answered,
/// then every report its driver sent until it ended.
async fn run_step(
    scope: RunScope,
    node: &WorkflowNode,
    kind: NodeKind,
    inputs: Vec<Value>,
    probe: &ExecutorProbe,
    gate: Option<&Arc<ScriptedGate>>,
) -> (Vec<Value>, Vec<Value>) {
    let database = TestDatabase::new(schema_parts());
    let (mut dispatch, mut received) = test_dispatch(&database, vec![kind]);
    if let Some(gate) = gate {
        dispatch.ports.admission = Arc::clone(gate) as Arc<dyn StepAdmission>;
    }
    let scope = Arc::new(scope);
    let ready = test_ready_step(&scope, node, vec![inputs]);
    let step = ready.step.clone();
    let dispatched = dispatch
        .dispatch(&scope, &test_run_snapshot(node), vec![ready])
        .remove(0);
    drop(dispatch);
    let answered = dispatched
        .reports
        .iter()
        .map(|report| report_json(report, &step))
        .collect();
    let mut sent = Vec::new();
    while let Some(report) = next_report(&mut received, &step).await {
        if report == json!("progressed") {
            probe.release.notify_one();
        }
        if let Some(gate) = gate.filter(|_gate| report.get("waitingOnMemory").is_some()) {
            gate.admit();
        }
        sent.push(report);
    }
    (answered, sent)
}

/// The `Started` every test step sends.
fn started() -> Value {
    json!({ "started": { "inputRef": { "kind": "inline", "items": [] }, "permissionLevel": null } })
}

/// A `Completed` settlement with `outputs` and `run_variables`, no cost and no log line.
fn completed(outputs: &Value, run_variables: &Value) -> Value {
    json!({ "completed": {
        "outputs": outputs, "cost": null, "logLines": [], "runVariables": run_variables,
    } })
}

/// The items pinned onto every pinned test node.
fn pinned_items() -> Value {
    json!([{ "json": { "pinned": true } }])
}

/// The stored pins of the test's workflow: the test node's pinned items.
fn pin_data_json() -> String {
    json!({ "step": pinned_items() }).to_string()
}

/// A `Failed` settlement with `failure` and no log line.
fn failed(failure: &Value) -> Value {
    json!({ "failed": { "failure": failure, "logLines": [] } })
}

/// A canceled step settles `Canceled` only once its executor returns, and a step whose reports the
/// tick stopped taking is canceled and reports nothing more. Mutations: drop the executor's future
/// at the cancel; ignore a closed report channel.
#[rstest]
#[case::canceled(false)]
#[case::reports_closed(true)]
#[tokio::test]
async fn a_canceled_step_settles_once_its_executor_returns(#[case] is_receiver_dropped: bool) {
    let probe = Arc::new(ExecutorProbe::default());
    let node = test_node(&json!({}));
    let database = TestDatabase::new(schema_parts());
    let (dispatch, mut received) = test_dispatch(
        &database,
        vec![scripted_kind(
            Script::AwaitCancel,
            StepAdmissionNeed::Unweighed,
            &probe,
            false,
        )],
    );
    let scope = Arc::new(test_run_scope(WorkflowRunMode::Manual, vec![node.clone()]));
    let ready = test_ready_step(&scope, &node, vec![vec![json!({})]]);
    let step = ready.step.clone();
    let dispatched = dispatch
        .dispatch(&scope, &test_run_snapshot(&node), vec![ready])
        .remove(0);
    drop(dispatch);
    assert_eq!(next_report(&mut received, &step).await, Some(started()));

    if is_receiver_dropped {
        drop(received);
        probe.release.notify_one();
        timeout(WAIT, probe.canceled.notified())
            .await
            .expect("the closed report channel cancels the step");
        assert!(dispatched.cancel.is_cancelled());
        return;
    }
    probe.release.notify_one();
    assert_eq!(
        next_report(&mut received, &step).await,
        Some(json!("progressed"))
    );
    dispatched.cancel.cancel();
    let settled = next_report(&mut received, &step).await;
    assert!(probe.is_canceled.load(Ordering::SeqCst));
    assert_eq!(
        settled,
        Some(json!({ "canceled": { "holdStartedAt": null, "cancellationReason": null } }))
    );
    assert_eq!(next_report(&mut received, &step).await, None);
}

/// A step's output items reach the tick with the run's secret masked wherever they carry it: in
/// their data at any depth, in a member name and in an item's failure. Mutation: settle the
/// executor's outputs unscrubbed.
#[tokio::test]
async fn a_steps_outputs_reach_the_tick_masked() {
    let probe = Arc::new(ExecutorProbe::default());
    let node = test_node(&json!({}));
    let mut scope = test_run_scope(WorkflowRunMode::Manual, vec![node.clone()]);
    scope.redaction = Arc::new(RunRedaction::new(&[SecretString::from(SECRET)]));

    let (_answered, sent) = run_step(
        scope,
        &node,
        scripted_kind(
            Script::OutputSecret,
            StepAdmissionNeed::Unweighed,
            &probe,
            false,
        ),
        vec![json!({})],
        &probe,
        None,
    )
    .await;

    let settlement = sent.last().expect("the step settled");
    assert!(settlement.get("completed").is_some(), "{settlement}");
    assert_masked(settlement);
}
