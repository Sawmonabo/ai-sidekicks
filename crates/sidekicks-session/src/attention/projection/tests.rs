use crate::attention::test_log::AttentionTestLog;
use serde_json::json;

const WORKFLOW_RUN: &str = "018f0000-0000-7000-8000-000000000004";
/// Mutations: drop the banner-state guard from the withdraw; drop the `merged_into` clause from
/// the hand-back.
#[tokio::test]
async fn a_resolve_withdraws_raised_banners_and_hands_merged_waits_back() {
    let harness = AttentionTestLog::new().await;
    let [
        posted_run,
        pending_run,
        withheld_run,
        merged_run,
        resolved_merged_run,
    ] = [(); 5].map(|()| harness.run(None));
    for run_id in [
        posted_run,
        pending_run,
        withheld_run,
        merged_run,
        resolved_merged_run,
    ] {
        harness
            .append(harness.run_state(run_id, "waitingForApproval", 2, json!({})))
            .await;
    }
    harness
        .append(harness.run_state(resolved_merged_run, "running", 3, json!({})))
        .await;
    let picked = harness.entry_of(posted_run);
    let pending = harness.entry_of(pending_run);
    let withheld = harness.entry_of(withheld_run);
    let merged = harness.entry_of(merged_run);
    let resolved_merged = harness.entry_of(resolved_merged_run);
    harness.decide(&picked, Some("posted"), None);
    harness.decide(&pending, Some("pending"), None);
    harness.decide(&withheld, Some("withheld"), None);
    harness.decide(&merged, None, Some(&picked));
    harness.decide(&resolved_merged, None, Some(&picked));

    for run_id in [posted_run, pending_run, withheld_run] {
        harness
            .append(harness.run_state(run_id, "running", 3, json!({})))
            .await;
    }

    let withdrawn = (Some("withdrawn".to_owned()), None);
    assert_eq!(harness.delivery(&picked), withdrawn);
    assert_eq!(harness.delivery(&pending), withdrawn);
    assert_eq!(
        harness.delivery(&withheld),
        (Some("withheld".to_owned()), None)
    );
    assert_eq!(harness.delivery(&merged), (None, None));
    assert_eq!(harness.delivery(&resolved_merged), (None, Some(picked)));
    assert_eq!(harness.entries_of(posted_run).1, 0);
}
