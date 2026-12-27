use std::sync::Arc;

use rstest::rstest;
use rusqlite::params;
use serde_json::{Value, json};
use sidekicks_contracts::approval::ApprovalDecision;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::trust_statement::DeviceId;
use sidekicks_contracts::wire::AnyValue;
use sidekicks_contracts::wire::id::UuidTextForm;
use sidekicks_contracts::wire::instant::instant;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::workflow::definition::document::{
    WorkflowDefinitionId, WorkflowVersionId,
};
use sidekicks_contracts::workflow::definition::item::WorkflowItem;
use sidekicks_contracts::workflow::run::gate_resolution::WorkflowGateKind;
use sidekicks_contracts::workflow::run::id::WorkflowRunId;
use sidekicks_contracts::workflow::run::snapshot::WorkflowRunEpoch;
use sidekicks_contracts::workflow::run::status::{WorkflowStepStatus, WorkflowWaitCause};
use tokio::sync::oneshot;

use super::RunLiveStep;
use crate::engine::chain::{
    KEEP_GOING_STATEMENT_INDEX, KeepGoingAnswer, keep_going_write, read_chain_held_steps,
};
use crate::engine::ports::StepPayloadArtifacts;
use crate::engine::tick::commit::RunTurnCommit;
use crate::engine::tick::commit::tests::{
    DEFINITION_ID, TurnHarness, VERSION_ID, run_id, sequence, step_key,
};
use crate::engine::tick::run_status::{RunPersonWait, RunStepCounts};
use crate::engine::tick::{StepReportKind, StepSettlement};
use crate::engine::waits::answers::{AnswerSource, PersonWaitIntake, answered_step};
use crate::engine::waits::{PersonWaitAnswer, PersonWaitRefusal, WaitingPersonStep};
use crate::runs::gate_resolution::RunEventKeys;
use crate::runs::gate_resolution::tests::{gate_answer, with_card_answer};
use crate::test_rows::{TEST_NODE_ID, TEST_SESSION_ID, TestStep, insert_chain_run, insert_step};

const T0: &str = "2026-10-02T00:10:00.000Z";
const T90: &str = "2026-10-02T00:11:30.000Z";
const RUN_ID_TEXT: &str = "0199c1a2-7b3e-7c4d-8e5f-0a1b2c3d4e82";
const OTHER_RUN_ID: &str = "0199c1a2-7b3e-7c4d-8e5f-0a1b2c3d4e90";
const OTHER_SESSION_ID: &str = "00000000-0000-7000-8000-0000000000aa";

/// What an answer case answers, and when.
#[derive(Clone, Copy, Debug)]
enum AnswerCase {
    /// An approval with its own gate answer, before the deadline.
    ApprovalOnTime,
    /// A form with no gate answer, to a form wait with no deadline.
    FormOnTime,
    /// An approval at its wait's deadline.
    AtDeadline,
    /// An approval whose gate answer rejects what it approves.
    DifferentGate,
    /// An approval on time to a step whose row already failed and left the wait.
    LeftTheWait,
}

/// An answer resumes its step in its turn, in the order an answer writes: an approval's card
/// answer, its `gate.resolved` and its row, then `phase.resumed`, then the settlement's events, its
/// input on the `approved` handle; a form's writes no `gate.resolved` and settles its question
/// after its resume. An answer at its deadline, of another kind, an approval whose gate answer is
/// missing or differs, and a form carrying one are refused `NotWaiting` with nothing written; one
/// whose row left the wait refuses the write at the resume statement, nothing stored. Mutations: an
/// answer at its deadline written; a resume not keyed on the wait id; `gate.resolved` on a form;
/// the gate answer not checked; the card's event after `gate.resolved`.
#[rstest]
#[case::approval_on_time(AnswerCase::ApprovalOnTime)]
#[case::form_on_time(AnswerCase::FormOnTime)]
#[case::at_deadline(AnswerCase::AtDeadline)]
#[case::different_gate(AnswerCase::DifferentGate)]
#[case::left_the_wait(AnswerCase::LeftTheWait)]
#[tokio::test]
async fn an_answer_resumes_its_step_only_while_its_wait_holds(#[case] case: AnswerCase) {
    let harness = TurnHarness::new().await;
    let cause = match case {
        AnswerCase::FormOnTime => WorkflowWaitCause::Form,
        AnswerCase::ApprovalOnTime
        | AnswerCase::AtDeadline
        | AnswerCase::DifferentGate
        | AnswerCase::LeftTheWait => WorkflowWaitCause::Approval,
    };
    if matches!(case, AnswerCase::LeftTheWait) {
        harness.store_step(2, WorkflowStepStatus::Failed);
    } else {
        store_waiting(&harness, RUN_ID_TEXT, 2, cause);
    }
    let waiting = WaitingPersonStep {
        step: step_key(TEST_NODE_ID, 2),
        wait_id: stored_wait_id(2),
        cause,
        deadline_at: (cause == WorkflowWaitCause::Approval).then(|| instant(T90)),
    };
    let gate = |outcome| {
        let gate = gate_answer(RUN_ID_TEXT, 1, WorkflowGateKind::HumanApproval, outcome);
        Some(with_card_answer(gate, test_session_id()))
    };
    let form = || PersonWaitAnswer::Form(serde_json::Map::from_iter([("ok".to_owned(), json!(1))]));
    let approved = PersonWaitAnswer::Approval(ApprovalDecision::Approved);
    let (answer, gate, at) = match case {
        AnswerCase::ApprovalOnTime | AnswerCase::LeftTheWait => {
            (approved, gate(ApprovalDecision::Approved), T0)
        }
        AnswerCase::FormOnTime => (form(), None, T0),
        AnswerCase::AtDeadline => (approved, gate(ApprovalDecision::Approved), T90),
        AnswerCase::DifferentGate => (approved, gate(ApprovalDecision::Rejected), T0),
    };
    let intake = PersonWaitIntake {
        wait_id: waiting.wait_id,
        answer,
        source: match gate {
            Some(pair) => AnswerSource::Gate(Box::new(pair)),
            None => {
                AnswerSource::Question(DeviceId::new("device-1".to_owned()).expect("a device id"))
            }
        },
        at: instant(at),
        reply: oneshot::channel().0,
    };
    let input = vec![item(json!({ "a": 1 })), item(json!({ "b": 2 }))];

    let answered = answered_step(&waiting, &intake, input);
    let answered = match case {
        AnswerCase::ApprovalOnTime | AnswerCase::FormOnTime | AnswerCase::LeftTheWait => {
            answered.expect("an answer to the wait it names, on time, settles it")
        }
        AnswerCase::AtDeadline | AnswerCase::DifferentGate => {
            assert_eq!(answered.err(), Some(PersonWaitRefusal::NotWaiting));
            return;
        }
    };
    let counts = RunStepCounts {
        has_admitted_step: true,
        running: 1,
        waiting: 1,
        ..RunStepCounts::default()
    };
    let mut commit = harness.commit_with(counts, RunPersonWait::default());
    let settled = answered.resume(&mut commit);
    if let StepReportKind::Settled(StepSettlement::Completed { outputs, .. }) = &settled.kind
        && matches!(case, AnswerCase::ApprovalOnTime)
    {
        assert_eq!(outputs[0].len(), 2, "the input is on the approved handle");
        assert_eq!(outputs[1].len(), 0);
    }
    commit
        .report(settled, harness.reported(sequence(0), None))
        .await
        .expect("the answer's settlement writes its payloads");
    let appended = commit
        .append(&harness.appender, &harness.pool, &harness.record, [])
        .await;

    let gate_rows = || -> i64 {
        harness
            .rows
            .query_row(
                "SELECT count(*) FROM workflow_gate_resolutions",
                [],
                |row| row.get(0),
            )
            .expect("the test counts the gate rows")
    };
    if matches!(case, AnswerCase::LeftTheWait) {
        let failure = appended.expect_err("a row that left the wait refuses the resume");
        assert_eq!(failure.error.refused_statement_index(), Some(1));
        assert_eq!(harness.events().len(), 0);
        assert_eq!(gate_rows(), 0);
        assert_eq!(harness.step_row(2).0, "failed");
        return;
    }
    appended.expect("the answer's write commits");
    let events = harness.events();
    let types: Vec<&str> = events
        .iter()
        .map(|(_, event_type, _, _)| event_type.as_str())
        .collect();
    let mut expected = vec![
        "workflow.phase.resumed",
        "workflow.phase.completed",
        "workflow.step.completed",
    ];
    if matches!(case, AnswerCase::ApprovalOnTime) {
        expected.insert(0, "workflow.gate.resolved");
        expected.insert(0, "approval.approved");
        assert_eq!(events[4].3["outputItemCounts"], json!([2, 0]));
    } else {
        expected.insert(1, "question.wait.settled");
    }
    assert_eq!(types, expected);
    assert_eq!(
        gate_rows(),
        i64::from(matches!(case, AnswerCase::ApprovalOnTime))
    );
    assert_eq!(harness.step_row(2).0, "succeeded");
}

/// Keep going over two runs of one chain, the first run's held step in its session and the
/// other's in another, is one write. It checks the question, marks it kept going and writes the
/// card's `approval.approved`, `gate.resolved` with no node, each held step's `phase.resumed` and
/// each run's `workflow.run.resumed`, each session's events at its own consecutive sequences; both
/// rows `running` with no wait column. An answer after the last start left or another answer
/// committed writes nothing in either session.
#[tokio::test]
async fn keep_going_moves_every_held_step_in_one_write() {
    let harness = TurnHarness::new().await;
    harness
        .rows
        .execute(
            "UPDATE workflow_runs SET status = 'waiting' WHERE id = ?1",
            params![RUN_ID_TEXT],
        )
        .expect("the test sets the first run waiting");
    insert_chain_run(
        &harness.rows,
        OTHER_RUN_ID,
        VERSION_ID,
        OTHER_SESSION_ID,
        "2026-10-02T00:00:01.000Z",
        Some(RUN_ID_TEXT),
    );
    store_waiting(&harness, RUN_ID_TEXT, 1, WorkflowWaitCause::Chain);
    store_waiting(&harness, OTHER_RUN_ID, 1, WorkflowWaitCause::Chain);
    let root = run_id();
    let other = WorkflowRunId::new(OTHER_RUN_ID).expect("the test's run id");
    let held = read_chain_held_steps(&harness.rows, &root).expect("the held steps read");
    assert_eq!(held.len(), 2);
    let waiting_counts = RunStepCounts {
        has_admitted_step: true,
        waiting: 1,
        ..RunStepCounts::default()
    };
    let other_keys = RunEventKeys {
        session_id: SessionId::new(OTHER_SESSION_ID).expect("the test's session id"),
        definition_id: WorkflowDefinitionId::new(DEFINITION_ID).expect("the test's definition"),
        workflow_version_id: WorkflowVersionId::new(VERSION_ID).expect("the test's version"),
    };
    let fresh_turns = || {
        // The other run's turn comes first, so the write must put the first run's ahead.
        vec![
            RunTurnCommit::new(
                other_keys,
                other,
                WorkflowRunEpoch(SafeInt::ZERO),
                waiting_counts,
                RunPersonWait::default(),
                Arc::clone(&harness.payloads) as Arc<dyn StepPayloadArtifacts>,
                Arc::clone(&harness.writer),
            ),
            harness.commit_with(waiting_counts, RunPersonWait::default()),
        ]
    };
    let writes = |turns: Vec<RunTurnCommit>| {
        turns
            .into_iter()
            .map(|turn| {
                let live_steps: Vec<RunLiveStep<'_>> = held
                    .iter()
                    .filter(|held_step| held_step.step.workflow_run_id == turn.run_id())
                    .map(|held_step| RunLiveStep {
                        step: &held_step.step,
                        status: WorkflowStepStatus::Running,
                        wait_cause: None,
                    })
                    .collect();
                (turn, live_steps, Some(&harness.record))
            })
            .collect::<Vec<_>>()
    };
    let keep_going = |id_suffix| {
        KeepGoingAnswer::new(
            &root,
            gate_answer(
                RUN_ID_TEXT,
                id_suffix,
                WorkflowGateKind::Chain,
                ApprovalDecision::Approved,
            ),
        )
        .expect("an approval of the first run's question keeps it going")
    };
    let at = instant(T0);

    let card = || {
        let gate = gate_answer(
            RUN_ID_TEXT,
            1,
            WorkflowGateKind::Chain,
            ApprovalDecision::Approved,
        );
        with_card_answer(gate, test_session_id()).1
    };

    // The last start can leave between reading the held steps and committing the decision.
    harness
        .rows
        .execute(
            "UPDATE workflow_steps SET wait_cause = 'account', wait_account_id = 'account-1'
         WHERE wait_cause = 'chain'",
            [],
        )
        .expect("both steps leave the chain wait");
    let stale = keep_going_write(&keep_going(1), card(), fresh_turns(), &held, &at);
    let failure = RunTurnCommit::append_together(writes(stale), &harness.appender, &harness.pool)
        .await
        .expect_err("an unheld question cannot take a decision");
    assert_eq!(
        failure.error.refused_statement_index(),
        Some(KEEP_GOING_STATEMENT_INDEX)
    );
    harness
        .rows
        .execute(
            "UPDATE workflow_steps SET wait_cause = 'chain', wait_account_id = NULL
         WHERE wait_cause = 'account'",
            [],
        )
        .expect("both steps wait on the chain again");
    let turns = keep_going_write(&keep_going(1), card(), fresh_turns(), &held, &at);
    RunTurnCommit::append_together(writes(turns), &harness.appender, &harness.pool)
        .await
        .expect("Keep going's write commits");

    let first_session: Vec<(i64, String)> = session_events(&harness, TEST_SESSION_ID)
        .into_iter()
        .map(|(sequence, event_type, _)| (sequence, event_type))
        .collect();
    assert_eq!(
        first_session,
        [
            (0, "approval.approved".to_owned()),
            (1, "workflow.gate.resolved".to_owned()),
            (2, "workflow.phase.resumed".to_owned()),
            (3, "workflow.run.resumed".to_owned()),
        ]
    );
    assert_eq!(
        session_events(&harness, TEST_SESSION_ID)[1].2.get("nodeId"),
        None
    );
    let other_session: Vec<(i64, String)> = session_events(&harness, OTHER_SESSION_ID)
        .into_iter()
        .map(|(sequence, event_type, _)| (sequence, event_type))
        .collect();
    assert_eq!(
        other_session,
        [
            (0, "workflow.phase.resumed".to_owned()),
            (1, "workflow.run.resumed".to_owned()),
        ]
    );
    for run in [RUN_ID_TEXT, OTHER_RUN_ID] {
        assert_eq!(wait_columns(&harness, run, 1), vec![None; 6], "{run}");
        assert_eq!(run_row(&harness, run).0, "running", "{run}");
    }
    let kept_going: i64 = harness
        .rows
        .query_row(
            "SELECT chain_kept_going FROM workflow_runs WHERE id = ?1",
            params![RUN_ID_TEXT],
            |row| row.get(0),
        )
        .expect("the first run's mark reads");
    assert_eq!(kept_going, 1);

    let again = keep_going_write(&keep_going(2), card(), fresh_turns(), &held, &at);
    let failure = RunTurnCommit::append_together(writes(again), &harness.appender, &harness.pool)
        .await
        .expect_err("a chain answered once refuses a second Keep going");
    assert_eq!(
        failure.error.refused_statement_index(),
        Some(KEEP_GOING_STATEMENT_INDEX)
    );
    assert_eq!(session_events(&harness, TEST_SESSION_ID).len(), 4);
    assert_eq!(session_events(&harness, OTHER_SESSION_ID).len(), 2);
}

/// The session the test's first run lives in.
fn test_session_id() -> SessionId {
    SessionId::new(TEST_SESSION_ID).expect("the test's session id")
}

/// The wait columns of the step at `execution_index` in `run`, each as stored text or NULL.
fn wait_columns(harness: &TurnHarness, run: &str, execution_index: u32) -> Vec<Option<String>> {
    harness
        .rows
        .query_row(
            "SELECT wait_cause, wait_started_at, wait_deadline_at, wait_account_id, resume_at, \
             wait_id FROM workflow_steps WHERE workflow_run_id = ?1 AND execution_index = ?2",
            params![run, execution_index],
            |row| (0..6).map(|column| row.get(column)).collect(),
        )
        .expect("the step's wait columns read")
}

/// The status, person-wait start and person-wait milliseconds of the run `run`.
fn run_row(harness: &TurnHarness, run: &str) -> (String, Option<String>, i64, Option<String>) {
    harness
        .rows
        .query_row(
            "SELECT status, person_wait_since, person_wait_ms, finished_at FROM workflow_runs \
             WHERE id = ?1",
            params![run],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .expect("the run's row reads")
}

/// The stored events of `session`, each its sequence, type and payload, in sequence order.
fn session_events(harness: &TurnHarness, session: &str) -> Vec<(i64, String, Value)> {
    harness
        .events()
        .into_iter()
        .filter(|(_, _, _, payload)| payload["sessionId"] == json!(session))
        .map(|(sequence, event_type, _, payload)| (sequence, event_type, payload))
        .collect()
}

/// The step of the test node at `execution_index`, waiting on `cause`, stored in `run`.
fn store_waiting(harness: &TurnHarness, run: &str, execution_index: u32, cause: WorkflowWaitCause) {
    insert_step(
        &harness.rows,
        run,
        &TestStep {
            execution_index,
            status: WorkflowStepStatus::Waiting,
            wait_cause: Some(cause),
            wait_account_id: (cause == WorkflowWaitCause::Account).then_some("account-1"),
            resume_at: None,
        },
    );
}

/// The wait id the test rows give the person wait of the step at `execution_index`.
fn stored_wait_id(execution_index: u32) -> UuidTextForm {
    UuidTextForm::new(&format!("00000000-0000-7000-8000-{execution_index:012x}"))
        .expect("the test's wait id")
}

fn item(json: Value) -> WorkflowItem {
    WorkflowItem {
        json: AnyValue(json),
        binary: None,
        paired_item: None,
        error: None,
    }
}
