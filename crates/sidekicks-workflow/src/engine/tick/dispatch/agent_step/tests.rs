use std::sync::Arc;

use rstest::rstest;
use secrecy::SecretString;
use serde_json::{Value, json};
use sidekicks_contracts::session::controls::methods::PermissionLevel;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::workflow::definition::document::WorkflowNode;
use sidekicks_contracts::workflow::run::step::record::WorkflowCost;
use sidekicks_contracts::workflow::run::trigger::WorkflowRunMode;
use sidekicks_store::database::writer::test_file::TestDatabase;
use tokio::sync::mpsc;
use tokio::time::timeout;

use super::super::tests::{
    ExecutorProbe, QUIET, SECRET, Script, WAIT, assert_masked, next_report, scripted_kind,
    secret_item, test_node,
};
use super::super::{StepDispatch, test_dispatch, test_ready_step, test_run_snapshot};
use super::WITHDRAWN_RUN_COMPLETED;
use crate::engine::ports::scripted_agent_runs::ScriptedAgentRunner;
use crate::engine::ports::{AgentStepOutcome, AgentStepRunner, StepAdmissionOutcome};
use crate::engine::tick::{StepReport, test_run_scope};
use crate::kinds::{NodeKind, StepAdmissionNeed, StepAdmissionShape, uncoded_step_error};
use crate::schema::schema_parts;
use crate::secrets::redaction::RunRedaction;

/// A dispatch over `database` of the agent kind, `test.step`, whose agent runs `runner` makes,
/// with the receiving end of its report channel.
fn agent_dispatch(
    database: &TestDatabase,
    runner: &Arc<ScriptedAgentRunner>,
) -> (StepDispatch, mpsc::Receiver<StepReport>) {
    let probe = Arc::new(ExecutorProbe::default());
    let kinds = vec![scripted_kind(
        Script::AskAgentRun,
        StepAdmissionNeed::OwnRun,
        &probe,
        false,
    )];
    let (mut dispatch, received) = test_dispatch(database, kinds);
    dispatch.ports.agent_steps = Arc::clone(runner) as Arc<dyn AgentStepRunner>;
    (dispatch, received)
}

/// The agent step's node, whose `prompt` is its item's name.
fn agent_node() -> WorkflowNode {
    test_node(&json!({ "params": { "prompt": "={{ $json.name }}" } }))
}

/// The account every test run is billed to.
const ACCOUNT: &str = "account-a";

/// What a test run cost.
fn test_cost() -> WorkflowCost {
    serde_json::from_value(json!({ "usdMicros": 1500, "providerAccountId": ACCOUNT }))
        .expect("the test's cost reads")
}

/// A run that completed with one item, `{ answer: 1 }`, and the test's cost.
fn completed_run() -> AgentStepOutcome {
    AgentStepOutcome::Completed {
        items: vec![
            serde_json::from_value(json!({ "json": { "answer": 1 } }))
                .expect("the test's item reads"),
        ],
        cost: Some(test_cost()),
    }
}

/// A run whose account is spent until the test's reset instant.
fn spent_run() -> AgentStepOutcome {
    AgentStepOutcome::AccountSpent {
        provider_account_id: serde_json::from_value(json!(ACCOUNT))
            .expect("the test's account id reads"),
        resets_at: Some(
            WireInstant::try_from(RESETS_AT.to_owned()).expect("the test's instant reads"),
        ),
    }
}

/// When the test's spent account resets.
const RESETS_AT: &str = "2026-10-02T05:00:00.000Z";

/// The `Started` an agent step sends, carrying `permission_level`.
fn started_at(permission_level: &Value) -> Value {
    json!({ "started": {
        "inputRef": { "kind": "inline", "items": [] }, "permissionLevel": permission_level,
    } })
}

/// An agent step whose run left the gate's line unadmitted reports no admission and fails
/// when the run's end reads completed, since the run never ran; a spent account still waits.
/// Mutations: settle the withdrawn run's items as completed; fail a withdrawn spent account.
#[rstest]
#[case::completed(completed_run(), true)]
#[case::spent(spent_run(), false)]
#[tokio::test]
async fn a_withdrawn_agent_run_never_settles_completed(
    #[case] outcome: AgentStepOutcome,
    #[case] is_failed: bool,
) {
    let database = TestDatabase::new(schema_parts());
    let runner = Arc::new(ScriptedAgentRunner::new(Some(
        StepAdmissionOutcome::Withdrawn,
    )));
    let (dispatch, mut received) = agent_dispatch(&database, &runner);
    let node = agent_node();
    let scope = Arc::new(test_run_scope(WorkflowRunMode::Manual, vec![node.clone()]));
    let ready = test_ready_step(&scope, &node, vec![vec![json!({ "name": "Ada" })]]);
    let step = ready.step.clone();
    dispatch.dispatch(&scope, &test_run_snapshot(&node), vec![ready]);
    drop(dispatch);
    timeout(WAIT, runner.wait_for_request())
        .await
        .expect("the step asks for its run");

    runner.end(outcome);
    let settled = next_report(&mut received, &step)
        .await
        .expect("the step settles");
    let expected = if is_failed {
        json!({ "failed": {
            "failure": { "message": WITHDRAWN_RUN_COMPLETED, "nodeId": "step" },
            "logLines": [],
        } })
    } else {
        json!({ "accountSpent": {
            "providerAccountId": ACCOUNT, "resetsAt": RESETS_AT, "logLines": [],
        } })
    };
    assert_eq!(settled, expected);
    assert_eq!(next_report(&mut received, &step).await, None);
}

/// An agent run's items reach the tick with the run's secret masked wherever they carry it.
/// Mutation: settle the run's items unscrubbed.
#[tokio::test]
async fn an_agent_runs_items_reach_the_tick_masked() {
    let database = TestDatabase::new(schema_parts());
    let runner = Arc::new(ScriptedAgentRunner::new(Some(
        StepAdmissionOutcome::Admitted,
    )));
    let (dispatch, mut received) = agent_dispatch(&database, &runner);
    let node = agent_node();
    let mut scope = test_run_scope(WorkflowRunMode::Manual, vec![node.clone()]);
    scope.redaction = Arc::new(RunRedaction::new(&[SecretString::from(SECRET)]));
    let scope = Arc::new(scope);
    let ready = test_ready_step(&scope, &node, vec![vec![json!({ "name": "Ada" })]]);
    let step = ready.step.clone();
    dispatch.dispatch(&scope, &test_run_snapshot(&node), vec![ready]);
    drop(dispatch);
    assert_eq!(
        next_report(&mut received, &step).await,
        Some(json!({ "admitted": null }))
    );

    runner.start(PermissionLevel::Ask);
    runner.end(AgentStepOutcome::Completed {
        items: vec![secret_item()],
        cost: None,
    });

    assert_eq!(
        next_report(&mut received, &step).await,
        Some(started_at(&Value::Null))
    );
    let settlement = next_report(&mut received, &step)
        .await
        .expect("the step settles");
    assert!(settlement.get("completed").is_some(), "{settlement}");
    assert_masked(&settlement);
}

/// Where an agent step is when its cancel comes.
#[derive(Clone, Copy, PartialEq, Eq)]
enum CancelPoint {
    /// Waiting for its turn in the entry line, its run not yet created.
    InLine,
    /// Its run held at the gate.
    AtGate,
    /// Its run started.
    Running,
}

/// A canceled agent step creates no run while it waits in the line, and once its run exists
/// it stops the run and settles canceled only once the run has ended, whatever the run
/// answered, carrying the run's hold where the gate held it. Mutations: never pass the cancel
/// to the run; send the settlement before the run ends; settle as completed a run that
/// completed after the cancel; drop the hold's instant; create a run after a cancel in the
/// line.
#[rstest]
#[case::in_line(CancelPoint::InLine)]
#[case::at_gate(CancelPoint::AtGate)]
#[case::running(CancelPoint::Running)]
#[tokio::test]
async fn a_canceled_agent_step_stops_its_run_and_settles_once_the_run_has_ended(
    #[case] point: CancelPoint,
) {
    let database = TestDatabase::new(schema_parts());
    let admission = (point != CancelPoint::AtGate).then_some(StepAdmissionOutcome::Admitted);
    let runner = Arc::new(ScriptedAgentRunner::new(admission));
    let (dispatch, mut received) = agent_dispatch(&database, &runner);
    let node = agent_node();
    let scope = Arc::new(test_run_scope(WorkflowRunMode::Manual, vec![node.clone()]));
    let ready = test_ready_step(&scope, &node, vec![vec![json!({ "name": "Ada" })]]);
    let step = ready.step.clone();
    let earlier_turn = (point == CancelPoint::InLine).then(|| dispatch.gate_entries.take_turn());
    let dispatched = dispatch
        .dispatch(&scope, &test_run_snapshot(&node), vec![ready])
        .remove(0);
    drop(dispatch);

    let hold = match point {
        CancelPoint::InLine => {
            tokio::time::sleep(QUIET).await;
            assert!(
                received.try_recv().is_err(),
                "the step reported before its turn"
            );
            dispatched.cancel.cancel();
            Value::Null
        }
        CancelPoint::AtGate => {
            let held = next_report(&mut received, &step)
                .await
                .expect("the hold is reported");
            let hold = held["waitingOnMemory"].clone();
            assert!(hold.is_string(), "the first report is not a hold: {held}");
            hold
        }
        CancelPoint::Running => {
            assert_eq!(
                next_report(&mut received, &step).await,
                Some(json!({ "admitted": null }))
            );
            runner.start(PermissionLevel::Ask);
            assert_eq!(
                next_report(&mut received, &step).await,
                Some(started_at(&Value::Null))
            );
            Value::Null
        }
    };
    if point != CancelPoint::InLine {
        dispatched.cancel.cancel();
        timeout(WAIT, runner.wait_for_cancel())
            .await
            .expect("the step's cancel stops its run");
        tokio::time::sleep(QUIET).await;
        assert!(
            received.try_recv().is_err(),
            "the step settled before its run ended"
        );
        runner.end(if point == CancelPoint::AtGate {
            AgentStepOutcome::Failed {
                error: uncoded_step_error("the run was stopped".to_owned()),
            }
        } else {
            completed_run()
        });
    }

    assert_eq!(
        next_report(&mut received, &step).await,
        Some(json!({ "canceled": { "holdStartedAt": hold, "cancellationReason": null } }))
    );
    assert_eq!(next_report(&mut received, &step).await, None);
    let request_count = usize::from(point != CancelPoint::InLine);
    assert_eq!(runner.requests().len(), request_count);
    drop(earlier_turn);
}

/// A quick Code kind, `test.quick`, whose steps the memory gate weighs.
fn quick_kind(probe: &Arc<ExecutorProbe>) -> NodeKind {
    let need = StepAdmissionNeed::Gate(StepAdmissionShape::QuickCode {
        budget_bytes: 1024,
        output_max_bytes: 2048,
    });
    let mut quick_kind = scripted_kind(Script::Progress, need, probe, false);
    let mut spec = serde_json::to_value(&quick_kind.spec).expect("a kind's spec writes");
    spec["kind"] = json!("test.quick");
    quick_kind.spec = serde_json::from_value(spec).expect("the renamed spec reads");
    quick_kind
}
