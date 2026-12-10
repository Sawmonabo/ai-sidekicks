use std::collections::BTreeSet;
use std::time::Duration;

use serde_json::value::RawValue;
use sidekicks_provider::driver::reorder_buffer::{
    NormalizedEventReorderBuffer, ReorderBufferedEvent, ReorderPairingRole,
};
use tokio::time::Instant;

use super::{CodexResumedDeliveryHold, CodexResumedDeliveryHoldFailure};
use crate::DESCRIPTOR;
use crate::app_server_protocol::ITEM_STARTED_METHOD;

const DEADLINE: Duration = Duration::from_secs(30);

fn item_started(item_id: &str) -> (String, Box<RawValue>) {
    let params = format!(r#"{{"threadId":"thread-1","item":{{"id":"{item_id}"}}}}"#);
    (
        ITEM_STARTED_METHOD.to_owned(),
        RawValue::from_string(params).expect("the params are JSON"),
    )
}

fn reorder_buffer() -> NormalizedEventReorderBuffer<&'static str> {
    NormalizedEventReorderBuffer::new(DESCRIPTOR.provider_id(), 8, Duration::from_secs(5))
}

fn written(item_ids: &[&str]) -> BTreeSet<String> {
    item_ids.iter().map(|&item_id| item_id.to_owned()).collect()
}

// The compare wrote `listed`, whose start Codex also sent live while held, and `listed-later`,
// whose live start came after the release: neither start is routed, and a live completion goes out
// at once, paired. Killed by the
// drop by id deleted (a start routed) and by the seen mark deleted (the completion held).
#[test]
fn an_item_the_reading_listed_and_codex_sent_live_is_written_once_and_pairs() {
    let mut hold = CodexResumedDeliveryHold::within(8, 1024 * 1024, DEADLINE);
    let mut buffer = reorder_buffer();
    let opened_at = Instant::now();
    hold.open(opened_at);

    let (method, params) = item_started("listed");
    assert!(hold.hold_or_pass(method, params, opened_at).is_none());
    let (method, params) = item_started("new");
    assert!(hold.hold_or_pass(method, params, opened_at).is_none());

    let released = hold
        .release(written(&["listed", "listed-later"]), &mut buffer, opened_at)
        .expect("the hold stayed within its bounds");
    let released_params: Vec<&str> = released.iter().map(|(_, params)| params.get()).collect();
    assert_eq!(released_params, [item_started("new").1.get()]);

    let completion = ReorderBufferedEvent {
        tool_call_id: Some("listed".to_owned()),
        pairing_role: ReorderPairingRole::Completion,
        event: "listed completed",
    };
    assert_eq!(buffer.admit(completion, opened_at), ["listed completed"]);

    let (method, params) = item_started("listed-later");
    assert!(hold.hold_or_pass(method, params, opened_at).is_none());
    let (method, params) = item_started("later");
    assert!(hold.hold_or_pass(method, params, opened_at).is_some());
}

// A hold past its count bound, and one released past its deadline, each fail the resume. Killed by
// an unbounded hold and by a hold with no deadline.
#[test]
fn a_hold_past_its_count_bound_or_its_deadline_fails_the_resume() {
    let opened_at = Instant::now();

    let mut over_count = CodexResumedDeliveryHold::within(2, 1024 * 1024, DEADLINE);
    over_count.open(opened_at);
    for item_id in ["one", "two", "three"] {
        let (method, params) = item_started(item_id);
        assert!(over_count.hold_or_pass(method, params, opened_at).is_none());
    }
    assert_eq!(
        over_count
            .release(written(&[]), &mut reorder_buffer(), opened_at)
            .err(),
        Some(CodexResumedDeliveryHoldFailure::CountBoundPassed)
    );

    let mut over_deadline = CodexResumedDeliveryHold::within(8, 1024 * 1024, DEADLINE);
    over_deadline.open(opened_at);
    let (method, params) = item_started("one");
    assert!(
        over_deadline
            .hold_or_pass(method, params, opened_at)
            .is_none()
    );
    assert_eq!(
        over_deadline
            .release(written(&[]), &mut reorder_buffer(), opened_at + DEADLINE)
            .err(),
        Some(CodexResumedDeliveryHoldFailure::DeadlinePassed)
    );
}
