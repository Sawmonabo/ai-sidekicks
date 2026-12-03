use std::sync::Arc;

use rusqlite::params;
use serde_json::{Value, json};
use sidekicks_approval::projection::rebuild::ApprovalsProjection;
use sidekicks_contracts::event::session::SessionEvent;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_store::database::writer::test_file::{test_envelope, test_session_id};
use sidekicks_store::database::writer::{DatabaseWriter, DatabaseWriterOptions};
use sidekicks_store::events::session::insert::{SessionEventRow, monotonic_ns_now};

use super::{rebuild_database, rebuild_whole};

fn event_row(session_id: SessionId, event: Value) -> SessionEventRow {
    let event: SessionEvent = serde_json::from_value(event).expect("the test event reads");
    let envelope = test_envelope(session_id, &event);
    SessionEventRow {
        payload: serde_json::to_string(envelope.payload()).expect("the event payload writes"),
        envelope: Arc::new(envelope),
        monotonic_ns: monotonic_ns_now(),
        content_payload: None,
    }
}

#[tokio::test]
async fn a_rebuild_that_skips_an_approval_answer_keeps_the_workflow_gates_decision() {
    let database = rebuild_database();
    let writer = Arc::new(
        DatabaseWriter::open(database.opener(), DatabaseWriterOptions::default())
            .await
            .expect("the writer opens its database"),
    );
    let session_id = test_session_id();
    let request_id = mint_uuid_v7().to_string();
    let workflow_run_id = mint_uuid_v7().to_string();
    let resolution_id = mint_uuid_v7().to_string();
    let holder = json!({
        "kind": "wait", "workflowRunId": workflow_run_id,
        "waitId": mint_uuid_v7().to_string(), "nodeId": "approve",
    });
    let requested = event_row(
        session_id,
        json!({ "type": "approval.requested", "payload": {
            "sessionId": session_id, "approvalRequestId": request_id, "holder": holder,
            "category": "gate", "scope": session_id, "requestedBy": "Release notes",
            "resourceDescriptor": {
                "subject": "Release notes", "standingAllowOffered": false,
                "projectScopeOffered": false, "editable": false, "prompt": "Publish the notes?",
            },
        }}),
    );
    let answered = event_row(
        session_id,
        json!({ "type": "approval.rejected", "payload": {
            "sessionId": session_id, "approvalRequestId": request_id, "holder": holder,
            "category": "gate", "scope": session_id, "effectiveScope": session_id,
            "deviceId": "device-1", "clientResolutionId": resolution_id,
            "declineReason": "Keep the notes private",
        }}),
    );
    let answered_at = answered.envelope.occurred_at.as_str().to_owned();
    let sequences = writer
        .append_events(vec![requested, answered], Vec::new())
        .await
        .expect("the request and answer are stored");
    let answer_sequence = i64::from(sequences[1]);
    rebuild_whole(
        &database,
        Arc::clone(&writer),
        Box::new(ApprovalsProjection),
        session_id,
    )
    .await;

    let reader = database.reader();
    // The workflow history is outside this replay. Only its durable gate decision is needed.
    reader
        .execute_batch("PRAGMA foreign_keys = OFF")
        .expect("the fixture can seed the gate decision alone");
    reader
        .execute(
            "INSERT INTO workflow_gate_resolutions (id, workflow_run_id, sequence, node_id,
           gate_kind, approval_category, approval_request_id, outcome, device_id, resolved_at)
         VALUES (?1, ?2, 1, 'approve', 'human.approval', 'gate', ?3, 'rejected', 'device-1', ?4)",
            params![
                mint_uuid_v7().to_string(),
                workflow_run_id,
                request_id,
                answered_at
            ],
        )
        .expect("the workflow gate's decision is stored");
    drop(reader);
    let skipped = event_row(
        session_id,
        json!({ "type": "session.damagedEvents.skipped", "payload": {
            "sessionId": session_id, "fromSequence": answer_sequence, "toSequence": answer_sequence,
        }}),
    );
    writer
        .append_events(vec![skipped], Vec::new())
        .await
        .expect("the skip is stored");

    database
        .reader()
        .execute(
            "UPDATE session_events SET payload = '{}' WHERE session_id = ?1 AND sequence = ?2",
            params![session_id.to_string(), answer_sequence],
        )
        .expect("the range contains an unreadable answer");

    rebuild_whole(&database, writer, Box::new(ApprovalsProjection), session_id).await;

    let (state, updated_at, decision, kept_resolution_id, reason): (
        String,
        String,
        String,
        String,
        String,
    ) = database
        .reader()
        .query_row(
            "SELECT request.state, request.updated_at, answer.decision,
                    answer.client_resolution_id, answer.decline_reason
               FROM approval_requests AS request
               JOIN approval_resolutions AS answer ON answer.request_id = request.id
              WHERE request.id = ?1",
            [&request_id],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                ))
            },
        )
        .expect("the request and its original answer survive the rebuild");
    assert_eq!(state, "rejected");
    assert_eq!(updated_at, answered_at);
    assert_eq!(decision, "rejected");
    assert_eq!(kept_resolution_id, resolution_id);
    assert_eq!(reason, "Keep the notes private");
}
