use rstest::rstest;
use serde_json::{Map, Value, json};
use sidekicks_contracts::provider::tool_call::ToolCallActionKind;

use super::complete_codex_review;
use crate::delivery::memory::CodexDeliveryMemory;
use crate::delivery::rows::{OpeningAction, test_row_run};

// A review's end as Codex sends it on `thread-1` in `turn-1`.
fn review_end(
    review_id: &str,
    target_item_id: &Value,
    review: &Value,
    action: &Value,
) -> Map<String, Value> {
    let Value::Object(params) = json!({
        "threadId": "thread-1",
        "turnId": "turn-1",
        "startedAtMs": 10,
        "completedAtMs": 20,
        "reviewId": review_id,
        "targetItemId": target_item_id,
        "decisionSource": "agent",
        "review": review,
        "action": action,
    }) else {
        unreachable!("the frame is an object")
    };
    params
}

fn command_action() -> Value {
    json!({"type": "command", "source": "unifiedExec", "command": "rm -rf build", "cwd": "/work"})
}

// Fails when a block reaches the approval service with the wrong item, reason or override, when a
// network access is not its own block naming where it reached, when anything but a denial may be
// allowed once, or when a review that did not block is handed over.
#[rstest]
#[case::a_denied_network_access(
    Value::Null,
    json!({"status": "denied", "rationale": "an unknown host"}),
    json!({"type": "networkAccess", "target": "https://x.example/a", "host": "x.example",
        "protocol": "https", "port": 443}),
    Some((None, Some("network access to https://x.example/a · an unknown host"), true)),
)]
#[case::a_network_access_with_no_target(
    Value::Null,
    json!({"status": "timedOut"}),
    json!({"type": "networkAccess", "target": "", "host": "x.example", "protocol": "http",
        "port": 80}),
    Some((None, Some("network access to x.example"), false)),
)]
#[case::an_approved_command(json!("item-1"), json!({"status": "approved"}), command_action(), None)]
fn a_codex_reviewer_block_reaches_the_approval_service_as_codex_sent_it(
    #[case] target_item_id: Value,
    #[case] review: Value,
    #[case] action: Value,
    #[case] expected: Option<(Option<&str>, Option<&str>, bool)>,
) {
    let mut memory = CodexDeliveryMemory::new();
    let run = test_row_run();

    let completion = complete_codex_review(
        &mut memory,
        &review_end("review-1", &target_item_id, &review, &action),
        Some(&run),
    );

    let denial = completion
        .denial
        .map(|denial| denial.expect("the review's record reads"));
    assert_eq!(
        denial.as_ref().map(|denial| (
            denial.tool_call_id.as_deref(),
            denial.reason.as_deref(),
            denial.is_overridable
        )),
        expected
    );
    if let Some(denial) = denial {
        assert_eq!(
            (denial.session_id, denial.run_id),
            (run.session_id, run.run_id)
        );
    }
}

// Fails when a review Codex sends again is handed over twice, or a block goes on the frame's run
// when the reviewed item's rows carry another, which for a command outlives its turn.
#[test]
fn a_codex_reviewer_block_goes_once_on_the_reviewed_item_s_run() {
    let mut memory = CodexDeliveryMemory::new();
    let item_run = test_row_run();
    memory.open_tool(
        sidekicks_provider::driver::record_reading::ReorderItemId::new(item_run.run_id, "item-1"),
        "thread-1".to_owned(),
        "turn-1".to_owned(),
        item_run.clone(),
        Some(OpeningAction {
            kind: ToolCallActionKind::Command,
            has_subject: true,
        }),
        None,
    );
    let params = review_end(
        "review-1",
        &json!("item-1"),
        &json!({"status": "denied", "rationale": "deletes the build"}),
        &command_action(),
    );

    let first = complete_codex_review(&mut memory, &params, Some(&test_row_run())).denial;
    let again = complete_codex_review(&mut memory, &params, Some(&test_row_run())).denial;

    let first = first
        .expect("the first end is a block")
        .expect("the review's record reads");
    assert_eq!(
        (first.session_id, first.run_id),
        (item_run.session_id, item_run.run_id)
    );
    assert_eq!(first.tool_call_id.as_deref(), Some("item-1"));
    assert_eq!(first.reason.as_deref(), Some("deletes the build"));
    assert!(first.is_overridable);
    assert!(again.is_none());
}
