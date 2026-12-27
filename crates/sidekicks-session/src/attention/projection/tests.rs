use crate::attention::test_log::AttentionTestLog;
use serde_json::json;
use sidekicks_contracts::wire::id::mint_uuid_v7;

#[tokio::test]
async fn a_chain_counts_its_shared_card_once_until_the_card_closes() {
    let log = AttentionTestLog::new().await;
    let session = log.session_id;
    let root = mint_uuid_v7().to_string();
    let run = json!({
        "sessionId": session, "workflowRunId": root, "definitionId": mint_uuid_v7().to_string(),
        "workflowVersionId": mint_uuid_v7().to_string(),
    });
    let question = json!({
        "sessionId": session, "category": "gate", "scope": session,
        "approvalRequestId": mint_uuid_v7().to_string(),
        "holder": { "kind": "wait", "workflowRunId": root, "waitId": root },
    });
    let open = || {
        log.database
            .reader()
            .query_row(
                "SELECT count(*), count(*) FILTER (WHERE workflow_run_id = ?1)
             FROM attention_entries WHERE severity = 'actionable' AND resolved_at IS NULL",
                [&root],
                |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)),
            )
            .expect("the open questions read")
    };
    log.append(json!({"type": "workflow.phase.suspended", "payload": {
        "sessionId": session, "workflowRunId": mint_uuid_v7().to_string(), "nodeId": "child",
        "attempt": 1, "executionIndex": 1, "waitCause": "chain",
    }}))
    .await;
    let mut requested = question.clone();
    requested["requestedBy"] = json!("Release");
    requested["resourceDescriptor"] = json!({ "subject": "Keep going?" });
    log.append(json!({"type": "approval.requested", "payload": requested}))
        .await;
    assert_eq!(open(), (1, 1));

    log.append(json!({"type": "workflow.phase.suspended", "payload": {
        "sessionId": session, "workflowRunId": root, "nodeId": "publish",
        "attempt": 1, "executionIndex": 2, "waitCause": "approval",
        "waitId": mint_uuid_v7().to_string(), "prompt": "Publish?", "approvalPurpose": "publish",
        "logRef": { "kind": "inline", "items": [] },
    }}))
    .await;
    let mut resumed = run.clone();
    resumed["epoch"] = json!(1);
    resumed["resumptionPoint"] = json!({ "activeSteps": [], "pendingGates": ["publish"] });
    resumed["readied"] = json!([]);
    log.append(json!({"type": "workflow.run.resumed", "payload": resumed}))
        .await;
    assert_eq!(open(), (2, 2));
    log.append(json!({"type": "workflow.run.completed", "payload": run}))
        .await;
    assert_eq!(open(), (1, 1));
    log.append(json!({"type": "approval.canceled", "payload": question}))
        .await;
    assert_eq!(open(), (0, 0));
}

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
