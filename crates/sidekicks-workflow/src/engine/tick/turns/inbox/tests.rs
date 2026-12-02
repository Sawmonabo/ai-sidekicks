use std::borrow::Cow;
use std::time::{Duration, SystemTime};

use jiff::Timestamp;
use rstest::rstest;
use serde_json::{Map, Value, json};
use sidekicks_contracts::approval::ApprovalDecision;
use sidekicks_contracts::wire::id::UuidTextForm;
use sidekicks_contracts::workflow::run::gate_resolution::WorkflowGateKind;
use sidekicks_store::database::statement::{StatementBindings, WriteStatement, text_binding};
use tokio::time::timeout;

use crate::engine::tick::turns::tests::harness::{
    Harness, QUIET, WAIT, edge, item, node, step_column,
};
use crate::engine::waits::answers::EngineAnswers;
use crate::engine::waits::{PersonWaitAnswer, PersonWaitRefusal};
use crate::runs::gate_resolution::tests::{gate_answer, with_card_answer};
mod pause_points;

/// The deadline the step of `node_id` waits until, as its row stores it.
fn stored_deadline(harness: &Harness, node_id: &str) -> String {
    step_column(&harness.rows, node_id, "wait_deadline_at").expect("the step's wait has a deadline")
}

/// `stored`, a stored instant, on the wall clock.
fn wall_instant(stored: &str) -> SystemTime {
    SystemTime::from(stored.parse::<Timestamp>().expect("a stored instant"))
}

/// The record lines of `record` naming `wait_id`.
fn wait_lines(harness: &Harness, record: &str, wait_id: UuidTextForm) -> Vec<Map<String, Value>> {
    harness
        .record_lines(record)
        .into_iter()
        .filter(|line| line["waitId"] == json!(wait_id))
        .collect()
}

/// The words of the outcomes answering the intent `intent`, paired by its sequence.
fn outcomes_of(harness: &Harness, intent: &Map<String, Value>) -> Vec<Value> {
    harness
        .records
        .lines()
        .into_iter()
        .filter(|line| {
            line["phase"] == json!("outcome") && line["intentSequence"] == intent["sequence"]
        })
        .map(|line| line["record"].clone())
        .collect()
}

/// An approval of a step of the run of `harness`, with its gate answer, whose ids end in
/// `id_suffix`.
fn approval(
    harness: &Harness,
    id_suffix: u8,
) -> (
    PersonWaitAnswer,
    Option<crate::runs::gate_resolution::WorkflowGateAnswer>,
) {
    (
        PersonWaitAnswer::Approval(ApprovalDecision::Approved),
        Some(gate_answer(
            harness.scope.run_id.text().as_str(),
            id_suffix,
            WorkflowGateKind::HumanApproval,
            ApprovalDecision::Approved,
        )),
    )
}

/// P waits on an approval and Q on a reply, each asked once its wait is stored and each deadline
/// armed and cleared as a record line; the first of P's answer and its deadline settles P, the
/// other is refused, and the clock moves on to Q. Kills: the ask before the commit, and a second
/// ask; the reply before the write; two settlements of one wait; no read of the clock after the
/// answer or the timeout; an arm or clear line missing.
#[rstest]
#[case::answer_first(true)]
#[case::deadline_first(false)]
#[tokio::test]
async fn the_first_of_an_answer_and_the_deadline_settles_the_wait(#[case] is_answer_first: bool) {
    let mut harness = Harness::new(None).await;
    harness
        .start(
            vec![
                node("trigger", "test.trigger", 0, None),
                node("approve", "test.approve", 1, None),
                node("Q", "test.ask", 2, None),
            ],
            &[edge("trigger", "approve", 0), edge("trigger", "Q", 0)],
            vec![item(json!({ "name": "Ada" }))],
            |_| {},
        )
        .await;
    harness
        .wait_until(|rows| {
            ["approve", "Q"]
                .iter()
                .all(|node_id| step_column(rows, node_id, "status").as_deref() == Some("waiting"))
        })
        .await;
    harness.wait_for_earlier_turns().await;

    let (p_wait, q_wait) = (harness.wait_id("approve"), harness.wait_id("Q"));
    let calls = harness.asks.calls();
    assert_eq!(calls.len(), 2, "one ask per wait");
    for (node_id, kind, wait_id) in [("approve", "approval", p_wait), ("Q", "reply", q_wait)] {
        let call = calls
            .iter()
            .find(|call| call.step.node_id.as_str() == node_id)
            .expect("each wait is asked");
        assert_eq!(call.kind, kind);
        assert_eq!(call.wait_id, wait_id);
        assert_eq!(
            call.row_status.as_deref(),
            Some("waiting"),
            "{node_id} is asked once stored"
        );
        assert_eq!(call.row_wait_id, Some(wait_id.text().as_str().to_owned()));
        let armed = wait_lines(&harness, "deadlineArmed", wait_id);
        assert_eq!(armed.len(), 1, "{node_id}'s deadline is armed once");
        assert_eq!(armed[0]["at"], json!(stored_deadline(&harness, node_id)));
    }
    for (node_id, intent_word, wait_id) in [
        ("approve", "raisingCard", p_wait),
        ("Q", "openingQuestion", q_wait),
    ] {
        let intents = wait_lines(&harness, intent_word, wait_id);
        assert_eq!(intents.len(), 1, "{node_id}'s ask is recorded once");
        assert_eq!(intents[0]["nodeId"], json!(node_id));
        assert_eq!(outcomes_of(&harness, &intents[0]), [json!("done")]);
    }
    let q_deadline = wall_instant(&stored_deadline(&harness, "Q"));
    assert_eq!(
        harness.armed(),
        Some(wall_instant(&stored_deadline(&harness, "approve")))
    );

    let (answer, gate) = approval(&harness, 1);
    if is_answer_first {
        assert_eq!(
            harness.answer(p_wait, answer.clone(), gate.clone()).await,
            Ok(Ok(()))
        );
        assert_eq!(harness.status("approve").as_deref(), Some("succeeded"));
        for event_type in [
            "workflow.gate.resolved",
            "workflow.phase.resumed",
            "workflow.step.completed",
        ] {
            harness.event(event_type, "approve");
        }
    } else {
        harness
            .clock
            .set_now(SystemTime::now() + Duration::from_secs(61));
        harness
            .wait_until(|rows| step_column(rows, "approve", "status").as_deref() == Some("failed"))
            .await;
        let error: Value = serde_json::from_str(
            &step_column(&harness.rows, "approve", "error_json").expect("the failed step's error"),
        )
        .expect("the error is JSON");
        assert_eq!(error["code"], json!("workflow.step.timedOut"));
        for column in ["wait_cause", "wait_id", "wait_deadline_at"] {
            assert_eq!(
                step_column(&harness.rows, "approve", column),
                None,
                "{column}"
            );
        }
    }
    assert_eq!(wait_lines(&harness, "deadlineCleared", p_wait).len(), 1);
    harness.wait_for_earlier_turns().await;
    assert_eq!(harness.armed(), Some(q_deadline), "the clock moves on to Q");

    let events = harness.events().len();
    assert_eq!(
        harness.answer(p_wait, answer, gate).await,
        Ok(Err(PersonWaitRefusal::NotWaiting))
    );
    assert_eq!(
        harness.events().len(),
        events,
        "a refused answer writes nothing"
    );
}

/// A card's answer through the engine's door settles its step in one write at the answer's own
/// instant: the card's statements, then its `approval.approved` or `approval.rejected` just ahead
/// of `workflow.gate.resolved` and the step's resume, the items down the branch the answer chose.
/// Kills: the instant taken from the clock; the card's statements or its event left out of the
/// step's write; the card's event after the gate's.
#[rstest]
#[case::approved(ApprovalDecision::Approved)]
#[case::rejected(ApprovalDecision::Rejected)]
#[tokio::test]
async fn a_cards_answer_settles_its_step_in_one_write_at_its_instant(
    #[case] decision: ApprovalDecision,
) {
    let mut harness = Harness::new(None).await;
    harness
        .start(
            vec![
                node("trigger", "test.trigger", 0, None),
                node("approve", "test.approve", 1, None),
            ],
            &[edge("trigger", "approve", 0)],
            vec![item(json!({}))],
            |_| {},
        )
        .await;
    harness
        .wait_until(|rows| step_column(rows, "approve", "status").as_deref() == Some("waiting"))
        .await;
    harness.wait_for_earlier_turns().await;
    let card_table = "CREATE TABLE settled_cards (approval_request_id TEXT NOT NULL)";
    harness
        .rows
        .execute(card_table, [])
        .expect("the card table");
    let run_id = harness.scope.run_id.text().as_str().to_owned();
    let gate = gate_answer(&run_id, 1, WorkflowGateKind::HumanApproval, decision);
    let resolved_at = gate.resolved_at.as_str().to_owned();
    let (gate, mut card) = with_card_answer(gate, harness.scope.session_id);
    card.statements.push(WriteStatement {
        sql: Cow::Borrowed("INSERT INTO settled_cards (approval_request_id) VALUES (@id)"),
        bindings: StatementBindings::Named(vec![text_binding(
            "@id",
            gate.approval_request_id.text().as_str(),
        )]),
        expected_row_count: Some(1),
    });

    let answers = EngineAnswers::new(harness.inbox.clone());
    let answered = answers.answer_gate(harness.wait_id("approve"), gate, card);
    let answered = timeout(WAIT, answered).await;
    answered
        .expect("the loop replies in time")
        .expect("the card's answer settles the step");

    assert_eq!(harness.status("approve").as_deref(), Some("succeeded"));
    let settled: i64 = harness
        .rows
        .query_row("SELECT count(*) FROM settled_cards", [], |row| row.get(0))
        .expect("the test counts the settled cards");
    assert_eq!(settled, 1);
    let (card_event, counts) = match decision {
        ApprovalDecision::Approved => ("approval.approved", json!([1, 0])),
        ApprovalDecision::Rejected => ("approval.rejected", json!([0, 1])),
    };
    let events = harness.events();
    let first = events
        .iter()
        .position(|(_, event_type, _, _)| event_type == card_event)
        .expect("the card's answer is written");
    let written: Vec<(&str, &str)> = events[first..first + 3]
        .iter()
        .map(|(_, event_type, at, _)| (event_type.as_str(), at.as_str()))
        .collect();
    assert_eq!(
        written,
        [
            (card_event, resolved_at.as_str()),
            ("workflow.gate.resolved", resolved_at.as_str()),
            ("workflow.phase.resumed", resolved_at.as_str()),
        ]
    );
    let (_, _, _, completed) = harness.event("workflow.step.completed", "approve");
    assert_eq!(completed["outputItemCounts"], counts);
}
