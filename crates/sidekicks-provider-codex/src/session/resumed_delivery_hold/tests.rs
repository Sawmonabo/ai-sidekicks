use std::collections::BTreeSet;
use std::time::Duration;

use serde_json::value::RawValue;
use sidekicks_contracts::event::registry::SessionEventType;
use sidekicks_provider::driver::record_reading::{ReorderItemId, WrittenItems};
use tokio::time::Instant;

use super::{CodexResumedDeliveryHold, CodexResumedDeliveryHoldFailure};
use crate::app_server_protocol::{
    ITEM_COMPLETED_METHOD, ITEM_STARTED_METHOD, MCP_TOOL_CALL_ITEM_TYPE,
};
use crate::delivery::memory::CodexDeliveryMemory;
use crate::delivery::rows::{read_codex_item_completed_row, test_row_run};
use crate::session::inbound::CodexNotification;

const DEADLINE: Duration = Duration::from_secs(30);

fn item_started(item_id: &str) -> CodexNotification {
    let params = format!(r#"{{"threadId":"thread-1","item":{{"id":"{item_id}"}}}}"#);
    CodexNotification::without_limit(
        ITEM_STARTED_METHOD.to_owned(),
        RawValue::from_string(params).expect("the params are JSON"),
    )
}

// The compare wrote `listed`, whose start Codex also sent live while held, and `listed-later`,
// whose live start came after the release. After routing, both starts are consumed on the
// resumed run. Without the seen mark the live completion would still be held.
#[test]
fn an_item_the_reading_listed_and_codex_sent_live_is_written_once_and_pairs() {
    let mut hold = CodexResumedDeliveryHold::within(8, 1024 * 1024, DEADLINE);
    let mut delivery = CodexDeliveryMemory::new();
    let run = test_row_run();
    let opened_at = Instant::now();
    hold.open(opened_at);

    let frame = item_started("listed");
    assert!(hold.hold_or_pass(frame, opened_at).is_none());
    let frame = item_started("new");
    assert!(hold.hold_or_pass(frame, opened_at).is_none());

    let written = ["listed", "listed-later"].map(|id| {
        (
            ReorderItemId::new(run.run_id, id),
            BTreeSet::from([SessionEventType::AgentToolCallInvoked]),
        )
    });
    let released = hold
        .release(
            WrittenItems {
                rows: written.into(),
                ..WrittenItems::default()
            },
            &mut delivery,
            opened_at,
        )
        .expect("the hold stayed within its bounds");
    let released_params: Vec<&str> = released
        .iter()
        .filter_map(|frame| {
            let params = &frame.params;
            let frame: serde_json::Value =
                serde_json::from_str(params.get()).expect("a live start");
            let id = frame["item"]["id"].as_str().expect("an item id");
            (!delivery.take_written_row(
                &ReorderItemId::new(run.run_id, id),
                SessionEventType::AgentToolCallInvoked,
            ))
            .then(|| params.get())
        })
        .collect();
    assert_eq!(released_params, [item_started("new").params.get()]);

    let item = serde_json::json!({
        "type": MCP_TOOL_CALL_ITEM_TYPE, "id": "listed", "tool": "read",
        "result": "listed completed"
    });
    let completion = read_codex_item_completed_row(
        item.as_object().expect("an item"),
        &run,
        ITEM_COMPLETED_METHOD,
        None,
        None,
        &[],
    )
    .expect("a completion");
    let paired = delivery.reorder_buffer.admit(completion, opened_at);
    assert_eq!(paired.len(), 1);
    assert_eq!(paired[0].body.as_deref(), Some("listed completed"));

    let frame = item_started("listed-later");
    assert!(hold.hold_or_pass(frame, opened_at).is_some());
    assert!(delivery.take_written_row(
        &ReorderItemId::new(run.run_id, "listed-later"),
        SessionEventType::AgentToolCallInvoked
    ));
    let frame = item_started("later");
    assert!(hold.hold_or_pass(frame, opened_at).is_some());
    assert!(!delivery.take_written_row(
        &ReorderItemId::new(run.run_id, "later"),
        SessionEventType::AgentToolCallInvoked
    ));
}

// A hold past its count bound, and one released past its deadline, each fail the resume. Killed by
// an unbounded hold and by a hold with no deadline.
#[test]
fn a_hold_past_its_count_bound_or_its_deadline_fails_the_resume() {
    let opened_at = Instant::now();

    let mut over_count = CodexResumedDeliveryHold::within(2, 1024 * 1024, DEADLINE);
    over_count.open(opened_at);
    for item_id in ["one", "two", "three"] {
        let frame = item_started(item_id);
        assert!(over_count.hold_or_pass(frame, opened_at).is_none());
    }
    assert_eq!(
        over_count
            .release(
                WrittenItems::default(),
                &mut CodexDeliveryMemory::new(),
                opened_at
            )
            .err(),
        Some(CodexResumedDeliveryHoldFailure::TooManyFrames)
    );

    let mut over_deadline = CodexResumedDeliveryHold::within(8, 1024 * 1024, DEADLINE);
    over_deadline.open(opened_at);
    let frame = item_started("one");
    assert!(over_deadline.hold_or_pass(frame, opened_at).is_none());
    assert_eq!(
        over_deadline
            .release(
                WrittenItems::default(),
                &mut CodexDeliveryMemory::new(),
                opened_at + DEADLINE
            )
            .err(),
        Some(CodexResumedDeliveryHoldFailure::DeadlineExpired)
    );
}
