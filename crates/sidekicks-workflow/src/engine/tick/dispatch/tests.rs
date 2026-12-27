use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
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
use sidekicks_store::database::writer::test_file::TestDatabase;
use tokio::sync::{Notify, mpsc};
use tokio::time::timeout;

use super::{test_dispatch, test_ready_step, test_run_snapshot};
use crate::engine::ports::AgentStepRequest;
use crate::engine::tick::{StepReport, StepReportKind, StepSettlement, test_run_scope};
use crate::kinds::step_context::StepContext;
use crate::kinds::{
    NodeExecutor, NodeKind, StepAdmissionNeed, StepFailure, StepOutcome, test_kind,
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
    /// Waits for the test's release, marks progress, then waits for its cancel and flags it.
    AwaitCancel,
    /// Gives one item holding the run's secret in its data, a member name and its failure.
    OutputSecret,
    /// Asks for an agent run carrying the params of its item 0.
    AskAgentRun,
}

/// What a test executor saw, and the signals between it and the test.
#[derive(Default)]
pub(super) struct ExecutorProbe {
    /// Lets a waiting executor go on.
    release: Notify,
    /// Whether the executor saw its cancel.
    is_canceled: AtomicBool,
    /// Woken once the executor saw its cancel.
    canceled: Notify,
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

/// Each call's output reaches the tick paired with its input and masked, including member names,
/// nested data and errors.
#[tokio::test]
async fn a_steps_outputs_reach_the_tick_masked() {
    let probe = Arc::new(ExecutorProbe::default());
    let node = test_node(&json!({ "params": { "mode": "perItem" } }));
    let mut scope = test_run_scope(WorkflowRunMode::Manual, vec![node.clone()]);
    scope.redaction = Arc::new(RunRedaction::new(&[SecretString::from(SECRET)]));

    let database = TestDatabase::new(schema_parts());
    let (dispatch, mut received) = test_dispatch(
        &database,
        vec![scripted_kind(
            Script::OutputSecret,
            StepAdmissionNeed::Unweighed,
            &probe,
            true,
        )],
    );
    let scope = Arc::new(scope);
    let ready = test_ready_step(&scope, &node, vec![vec![json!({}), json!({})]]);
    let step = ready.step.clone();
    let _dispatched = dispatch.dispatch(&scope, &test_run_snapshot(&node), vec![ready]);
    drop(dispatch);
    let mut settlement = None;
    while let Some(report) = next_report(&mut received, &step).await {
        settlement = Some(report);
    }
    let settlement = settlement.expect("the step settled");
    let items = &settlement["completed"]["outputs"][0];
    assert_eq!(items[0]["pairedItem"]["item"], 0);
    assert_eq!(items[1]["pairedItem"]["item"], 1);
    assert_masked(&settlement);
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
                Script::AwaitCancel => {
                    probe.release.notified().await;
                    context.mark_progress();
                    context.cancel.cancelled().await;
                    probe.is_canceled.store(true, Ordering::SeqCst);
                    probe.canceled.notify_one();
                    Ok(StepOutcome::Outputs(inputs))
                }
                Script::OutputSecret => Ok(StepOutcome::Outputs(vec![vec![secret_item()]])),
                Script::AskAgentRun => {
                    let params = context
                        .item_params(0)
                        .await
                        .expect("the item's params evaluate");
                    Ok(StepOutcome::AgentRun(AgentStepRequest {
                        session_id: context.session_id,
                        step: context.step.clone(),
                        node_key: context.node_key.clone(),
                        working_folder: context.working_folder.clone(),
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
/// supporting a Runs selector when `has_item_mode`, its executor following `script` and needing
/// `need` from the memory gate.
pub(super) fn scripted_kind(
    script: Script,
    need: StepAdmissionNeed,
    probe: &Arc<ExecutorProbe>,
    has_item_mode: bool,
) -> NodeKind {
    let mut spec = json!({
        "kind": "test.step", "version": 1, "category": "developer",
        "displayName": "Step", "description": "A test kind.", "icon": "test",
        "outputsDeriveFromParams": false,
        "inputs": [{ "type": "main", "id": "inputs/main/0", "label": "In" }],
        "outputs": [{ "type": "main", "id": "outputs/main/0", "label": "Out" }],
        "params": [{ "id": "token", "label": "Token", "type": "string", "sensitive": true }],
    });
    if has_item_mode {
        spec["perItem"] = json!({ "mode": ["perItem"] });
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
            admission: _,
            outputs,
            cost,
            publication,
            records:
                crate::kinds::records::StepRecords {
                    log_lines,
                    run_variables,
                    ..
                },
        } => {
            assert!(
                publication.is_none(),
                "these steps publish no workflow results"
            );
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
                StepFailure::Process { error, exit } => {
                    json!({"error": error, "processExit": exit})
                }
                StepFailure::OutcomeUnknown(error) => json!({ "outcomeUnknown": error }),
                StepFailure::EndsRun(error) => {
                    let error = serde_json::to_value(error).expect("a step failure writes");
                    json!({ "endsRun": error })
                }
                StepFailure::Declined { words, at } => json!({ "words": words, "at": at }),
            };
            json!({ "failed": { "failure": failure, "logLines": log_lines } })
        }
        StepSettlement::ChainHeld => json!("chainHeld"),
        StepSettlement::Timer(resume_at) => json!({"timer":resume_at}),
        StepSettlement::Stopped => json!("stopped"),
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

/// The `Started` every test step sends.
fn started() -> Value {
    json!({ "started": { "inputRef": { "kind": "inline", "items": [] }, "permissionLevel": null } })
}
