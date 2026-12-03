use std::time::SystemTime;

use jiff::{SignedDuration, Timestamp};
use rusqlite::params;
use serde_json::{Map, Value, json};
use sidekicks_contracts::wire::instant::WireInstant;
use tokio::time::timeout;

use crate::engine::ports::AgentStepOutcome;
use crate::engine::tick::turns::tests::harness::{
    Harness, QUIET, WAIT, edge, item, node, step_column,
};
use crate::test_rows::assert_rebuild_rewrites_session_rows;

/// The record lines of each wave on `node_id`, as its reason and count.
fn waves_recorded(harness: &Harness, node_id: &str) -> Vec<(Value, Value)> {
    harness
        .records
        .lines()
        .into_iter()
        .filter(|line| {
            line.get("report") == Some(&json!("branchesCanceled"))
                && line.get("nodeId") == Some(&json!(node_id))
        })
        .map(|line| (line["reason"].clone(), line["count"].clone()))
        .collect()
}

/// M takes A's items first while B still runs: A settles only once B runs, so the cancel lands on
/// a running step; a rebuild from the log writes the run's rows byte-identical. Mutations: the
/// wave written before B settles; B's own completion written; a `siblingFailure` on a merge loser;
/// the wave's event dropped because M settled first; the fold's `workflow.step.canceled` arm
/// adding no row move for B (the rebuilt rows differ).
#[tokio::test]
async fn a_won_merge_cancels_its_running_loser_in_one_wave() {
    let mut harness = Harness::new(None).await;
    harness
        .start(
            vec![
                node("trigger", "test.trigger", 0, None),
                node("A", "test.gated", 1, None),
                node("B", "test.linger", 2, None),
                node("M", "test.first", 3, None),
            ],
            &[
                edge("trigger", "A", 0),
                edge("trigger", "B", 0),
                edge("A", "M", 0),
                edge("B", "M", 1),
            ],
            vec![item(json!({}))],
            |_| {},
        )
        .await;
    timeout(WAIT, harness.signal.running.notified())
        .await
        .expect("B runs");
    harness.signal.go.notify_one();
    harness
        .wait_until(|rows| step_column(rows, "M", "status").as_deref() == Some("succeeded"))
        .await;
    timeout(WAIT, harness.signal.reached.notified())
        .await
        .expect("B's cancel reaches it");
    tokio::time::sleep(QUIET).await;

    let (completed, ..) = harness.event("workflow.step.completed", "A");
    let (canceling, ..) = harness.event("workflow.phase.canceling", "B");
    assert_eq!(
        canceling,
        completed + 1,
        "M's readying write holds B's cancel"
    );
    assert_eq!(harness.status("B").as_deref(), Some("running"));
    assert!(
        waves_recorded(&harness, "M").is_empty(),
        "the wave waits for B"
    );

    harness.signal.release.notify_one();
    harness
        .wait_until(|rows| step_column(rows, "B", "status").as_deref() == Some("canceled"))
        .await;

    let (wave, ..) = harness.event("workflow.parallelJoin.branchesCanceled", "M");
    let (canceled, ..) = harness.event("workflow.step.canceled", "B");
    assert_eq!(
        canceled,
        wave + 1,
        "one write holds the wave, then B's cancel"
    );
    assert_eq!(
        waves_recorded(&harness, "M"),
        [(json!("mergeFirstToArrive"), json!(1))]
    );
    let b_events: Vec<String> = harness
        .events()
        .into_iter()
        .filter(|(_, _, _, payload)| payload["nodeId"] == json!("B"))
        .map(|(_, event_type, _, _)| event_type)
        .collect();
    assert!(
        !b_events
            .iter()
            .any(|event_type| event_type == "workflow.phase.failed")
    );
    assert!(
        !b_events
            .iter()
            .any(|event_type| event_type == "workflow.step.completed")
    );
    harness.wait_for_earlier_turns().await;
    assert_rebuild_rewrites_session_rows(&harness.rows, harness.scope.session_id.text().as_str());
}

/// Y is readied in the walk turn that X's completion wins M on, on M's losing input. Mutations: Y
/// dispatched; Y with no row; Y kept live, so the run never goes quiet and leaves the live set.
#[tokio::test]
async fn a_step_on_a_losing_branch_readied_with_the_win_never_runs() {
    let mut harness = Harness::new(None).await;
    harness
        .start(
            vec![
                node("trigger", "test.trigger", 0, None),
                node("X", "test.step", 1, None),
                node("Y", "test.step", 2, None),
                node("M", "test.first", 3, None),
            ],
            &[
                edge("trigger", "X", 0),
                edge("X", "M", 0),
                edge("X", "Y", 0),
                edge("Y", "M", 1),
            ],
            vec![item(json!({}))],
            |_| {},
        )
        .await;
    harness
        .wait_until(|rows| step_column(rows, "M", "status").as_deref() == Some("succeeded"))
        .await;
    tokio::time::sleep(QUIET).await;

    assert_eq!(harness.status("Y").as_deref(), Some("canceled"));
    let (completed, _, _, completed_payload) = harness.event("workflow.step.completed", "X");
    let readied: Vec<Value> = completed_payload["readied"]
        .as_array()
        .expect("the completion names what it readied")
        .iter()
        .map(|readied| readied["nodeId"].clone())
        .collect();
    assert!(readied.contains(&json!("M")) && readied.contains(&json!("Y")));
    let (canceled, _, _, canceled_payload) = harness.event("workflow.step.canceled", "Y");
    assert_eq!(
        canceled,
        completed + 1,
        "Y is canceled in the write that readied M"
    );
    assert_eq!(canceled_payload["readied"], json!([]));
    assert!(
        harness
            .events()
            .iter()
            .all(
                |(_, event_type, _, payload)| event_type != "workflow.phase.admitted"
                    || payload["nodeId"] != json!("Y")
            )
    );
    assert!(
        !harness.recorder.has_sequence(harness.scope.run_id),
        "the run goes quiet and leaves the live set"
    );
}

/// `at` moved on by `milliseconds`, as a stored instant.
fn instant_after(at: Timestamp, milliseconds: i64) -> WireInstant {
    let later = at
        .checked_add(SignedDuration::from_millis(milliseconds))
        .expect("the test's instant is in range");
    WireInstant::from_timestamp(later).expect("the test's instant is after year 0000")
}

/// The scope's run, its trigger feeding the agent step `A`, started and its run asked for.
async fn start_agent_run(harness: &Harness) {
    harness
        .start(
            vec![
                node("trigger", "test.trigger", 0, None),
                node("A", "test.agent", 1, None),
            ],
            &[edge("trigger", "A", 0)],
            vec![item(json!({}))],
            |_| {},
        )
        .await;
    timeout(WAIT, harness.agents.wait_for_request())
        .await
        .expect("A asks for its run");
}

/// An agent run's end on a spent account, resetting at `resets_at` where the provider stated it.
fn spent(resets_at: Option<WireInstant>) -> AgentStepOutcome {
    AgentStepOutcome::AccountSpent {
        provider_account_id: serde_json::from_value(json!("account-a"))
            .expect("the test's account id reads"),
        resets_at,
    }
}

/// The record lines of `record` on an armed resume.
fn resume_lines(harness: &Harness, record: &str) -> Vec<Map<String, Value>> {
    harness
        .record_lines(record)
        .into_iter()
        .filter(|line| line.get("deadline") == Some(&json!("resumeAt")))
        .collect()
}

/// When the scope's run started, as its row stores it.
fn run_started_at(harness: &Harness) -> Timestamp {
    let started_at: String = harness
        .rows
        .query_row(
            "SELECT started_at FROM workflow_runs WHERE id = ?1",
            params![harness.scope.run_id.text().as_str()],
            |row| row.get(0),
        )
        .expect("the run's row reads");
    started_at.parse().expect("a stored instant reads")
}

/// `at` on the wall clock.
fn wall_instant(at: &WireInstant) -> SystemTime {
    SystemTime::from(at.timestamp().expect("a stored instant reads"))
}

/// A, parked on its spent account until a reset a minute away, its resume armed.
async fn park_until_a_minute_from_now(harness: &mut Harness) -> WireInstant {
    start_agent_run(harness).await;
    let resets_at = instant_after(Timestamp::now(), 60_000);
    harness.agents.end(spent(Some(resets_at.clone())));
    harness
        .wait_until(|rows| step_column(rows, "A", "status").as_deref() == Some("waiting"))
        .await;
    harness.wait_for_earlier_turns().await;
    assert_eq!(harness.armed(), Some(wall_instant(&resets_at)));
    resets_at
}

/// A person's cancel of the run while A's resume is armed cancels A, stops its kept run, empties
/// its resume and disarms the clock. Kills: the account wait's clear skipped when A leaves it.
#[tokio::test]
async fn a_cancel_while_the_resume_is_armed_disarms_it() {
    let mut harness = Harness::new(None).await;
    let resets_at = park_until_a_minute_from_now(&mut harness).await;

    let replied = harness.cancel("not now").await;
    timeout(WAIT, replied)
        .await
        .expect("the loop replies in time")
        .expect("the reply is sent")
        .expect("the cancel is taken");
    timeout(WAIT, harness.agents.wait_for_cancel())
        .await
        .expect("A's kept run is stopped");
    harness.wait_for_earlier_turns().await;

    assert_eq!(harness.status("A").as_deref(), Some("canceled"));
    assert_eq!(step_column(&harness.rows, "A", "resume_at"), None);
    let cleared = resume_lines(&harness, "deadlineCleared");
    assert_eq!(cleared.len(), 1, "the cancel clears the resume");
    assert_eq!(cleared[0]["at"], json!(resets_at));
    assert_eq!(harness.armed(), None, "the clock is disarmed");
    assert_eq!(harness.agents.resumes(), 0);
}
