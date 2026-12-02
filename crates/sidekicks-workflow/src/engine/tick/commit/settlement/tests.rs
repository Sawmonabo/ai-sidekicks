use std::time::Duration;

use crate::engine::ports::scripted_agent_runs::ScriptedAgentRunner;
use crate::engine::tick::commit::SettlementAnswer;
use crate::engine::tick::commit::tests::{TurnHarness, report, sequence, test_node};
use crate::engine::tick::{StepReportKind, StepSettlement};
use crate::kinds::step_context::StepRecords;
use crate::kinds::{PersonAsk, PersonWait};
use rstest::rstest;
use rusqlite::params;
use rusqlite::types::Value as SqlValue;
use serde_json::{Map, Value, json};
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::wire::AnyValue;
use sidekicks_contracts::wire::instant::instant;
use sidekicks_contracts::wire::text::ComposedText;
use sidekicks_contracts::workflow::definition::document::WorkflowNode;
use sidekicks_contracts::workflow::definition::item::WorkflowItem;
use sidekicks_contracts::workflow::run::status::WorkflowStepStatus;
const AT: &str = "2026-10-02T00:05:00.000Z";

/// A stored column of the step at `execution_index` as JSON: an integer as a number, text as the
/// JSON it holds or else as a string, and NULL as `Null`.
fn step_json(harness: &TurnHarness, column: &str, execution_index: u32) -> Value {
    let stored = harness
        .rows
        .query_row(
            &format!("SELECT {column} FROM workflow_steps WHERE execution_index = ?1"),
            params![execution_index],
            |row| row.get::<_, SqlValue>(0),
        )
        .expect("the step's column reads");
    match stored {
        SqlValue::Null => Value::Null,
        SqlValue::Integer(number) => json!(number),
        SqlValue::Text(text) => serde_json::from_str(&text).unwrap_or(Value::String(text)),
        SqlValue::Real(_) | SqlValue::Blob(_) => {
            panic!("no step column the tests read is {column}")
        }
    }
}

/// The stored events' types, in order.
fn event_types(harness: &TurnHarness) -> Vec<String> {
    harness
        .events()
        .into_iter()
        .map(|(_, event_type, _, _)| event_type)
        .collect()
}

/// The test node with `retry` as `[maxTries, waitMs]` and `on_error`.
fn node(retry: [u64; 2], on_error: &str) -> WorkflowNode {
    let mut node = serde_json::to_value(test_node()).expect("the test's node writes");
    node["retry"] = json!({ "maxTries": retry[0], "waitMs": retry[1] });
    node["onError"] = json!(on_error);
    serde_json::from_value(node).expect("the test's node reads")
}

/// An item holding `json`.
fn item(json: Value) -> WorkflowItem {
    WorkflowItem {
        json: AnyValue(json),
        binary: None,
        paired_item: None,
        error: None,
    }
}

fn account() -> ProviderAccountId {
    serde_json::from_value(json!("account-1")).expect("the test's account id")
}

/// What a wait case waits on.
#[derive(Clone, Copy, Debug)]
enum WaitCase {
    /// An approval with a 10-minute timeout.
    Approval,
    /// A form with no timeout.
    Form,
    /// A spent account.
    Account,
}

/// A wait is stored in the step's write before anyone is asked: an approval's row takes the
/// four wait columns with `phase.suspended` naming its wait id, deadline and the row's log and
/// `gate.reached`, and the answer names the opened wait; a form writes no `gate.reached`; an
/// account wait stores its account with no resume instant or log and hands the run back.
/// Mutations: the wait id missing from the row; `gate.reached` on a form; a deadline not
/// reported; the account's run dropped; the log left off the suspension.
#[rstest]
#[case::approval(WaitCase::Approval)]
#[case::form(WaitCase::Form)]
#[case::account(WaitCase::Account)]
#[tokio::test]
async fn a_wait_is_stored_before_anyone_is_asked(#[case] case: WaitCase) {
    let harness = TurnHarness::new().await;
    let step = harness.store_step(1, WorkflowStepStatus::Running);
    let prompt = || ComposedText::new("Ship it?".to_owned()).expect("the prompt is not empty");
    let runner = ScriptedAgentRunner::new(None);
    let settlement = match case {
        WaitCase::Approval => StepSettlement::PersonWait {
            wait: PersonWait {
                ask: PersonAsk::Approval { prompt: prompt() },
                timeout: Some(Duration::from_secs(600)),
            },
            admission: None,
            log_lines: vec!["asked for approval".to_owned()],
        },
        WaitCase::Form => StepSettlement::PersonWait {
            wait: PersonWait {
                ask: PersonAsk::Form {
                    prompt: prompt(),
                    input_schema: Map::new(),
                },
                timeout: None,
            },
            admission: None,
            log_lines: Vec::new(),
        },
        WaitCase::Account => StepSettlement::AccountSpent {
            provider_account_id: account(),
            resets_at: None,
            run: runner.made_run(),
            records: StepRecords {
                log_lines: vec!["asked".to_owned()],
                ..StepRecords::default()
            },
        },
    };

    let mut commit = harness.commit();
    let answer = commit
        .report(
            report(&step, AT, StepReportKind::Settled(settlement)),
            harness.reported(sequence(0), None),
        )
        .await
        .expect("the payloads write")
        .expect("a settlement answers");
    harness.append(commit).await;

    assert_eq!(harness.step_row(1).0, "waiting");
    let events = harness.events();
    let types: Vec<&str> = events
        .iter()
        .map(|(_, event_type, _, _)| event_type.as_str())
        .collect();
    let suspended = &events[0].3;
    assert_eq!(step_json(&harness, "wait_started_at", 1), json!(AT));
    match (case, answer) {
        (WaitCase::Approval | WaitCase::Form, SettlementAnswer::PersonWait { opened, .. }) => {
            let deadline =
                matches!(case, WaitCase::Approval).then(|| instant("2026-10-02T00:15:00.000Z"));
            assert_eq!(opened.deadline_at, deadline);
            let wait_id = json!(opened.wait_id);
            assert_eq!(step_json(&harness, "wait_id", 1), wait_id);
            assert_eq!(suspended["waitId"], wait_id);
            assert_eq!(suspended["logRef"], step_json(&harness, "log_ref", 1));
            let deadline_json = deadline.as_ref().map_or(Value::Null, |at| json!(at));
            assert_eq!(step_json(&harness, "wait_deadline_at", 1), deadline_json);
            if matches!(case, WaitCase::Approval) {
                assert_eq!(suspended["waitDeadlineAt"], deadline_json);
                assert_eq!(step_json(&harness, "wait_cause", 1), json!("approval"));
                assert_eq!(types, ["workflow.phase.suspended", "workflow.gate.reached"]);
            } else {
                assert_eq!(step_json(&harness, "wait_cause", 1), json!("form"));
                assert_eq!(types, ["workflow.phase.suspended"]);
            }
        }
        (WaitCase::Account, SettlementAnswer::AccountSpent { parked, resume_at }) => {
            assert_eq!(resume_at, None);
            assert_eq!(
                parked.records.log_lines,
                ["asked"],
                "the park keeps the params' lines"
            );
            let run = parked.run;
            assert_eq!(step_json(&harness, "wait_cause", 1), json!("account"));
            assert_eq!(
                step_json(&harness, "wait_account_id", 1),
                json!("account-1")
            );
            assert_eq!(step_json(&harness, "resume_at", 1), Value::Null);
            assert_eq!(suspended["waitCause"], json!("account"));
            assert!(
                suspended.get("logRef").is_some(),
                "the park's lines are stored, so a restart keeps them"
            );
            assert_eq!(types, ["workflow.phase.suspended"]);
            let progressed = run.progressed();
            runner.progress();
            assert_eq!(
                *progressed.borrow(),
                1,
                "the answered run is not the step's"
            );
        }
        (case, _) => panic!("{case:?} answered another settlement"),
    }
}
