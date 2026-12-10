use std::sync::Arc;

use serde_json::{Value, json};
use sidekicks_contracts::event::registry::SessionEventType;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::methods::SessionReadRequest;
use sidekicks_provider::driver::stand_in_providers::STAND_IN_PROVIDERS;
use sidekicks_store::database::connection::read_pool::DatabaseReadPool;
use sidekicks_store::database::schema::session_directory::insert_session_row;
use sidekicks_store::database::writer::test_file::{
    TestDatabase, insert_test_event, test_session_id,
};

use super::{SESSION_SERVICE_STATEMENT_CAPACITY, SessionService};
use crate::agents::projection::test_fixture::{binding, project, session_created};
use crate::questions::schema::schema_parts;

/// The session's lead, on the first stand-in provider.
const LEAD: &str = "019a0000-0000-7000-8000-000000000002";

/// The session's newest compaction no run held, such as one asked at rest, stands, so a window
/// that reads the session again folds it as the session's newest boundary; an older one and a
/// compaction a run held that is not live do not. Killed by dropping the session's compaction arm,
/// by taking its oldest, and by reading a run's compaction as the session's.
#[tokio::test]
async fn a_compaction_no_run_held_stands_in_a_session_read() {
    let older = compacted(None, 64_000);
    let newest = compacted(None, 12_000);
    let run_held = compacted(Some("019a0000-0000-7000-8000-000000000005"), 9_000);
    assert_eq!(
        standing_payloads(
            &[older, newest.clone(), run_held],
            SessionEventType::SessionContextCompacted
        )
        .await,
        [newest["payload"].clone()]
    );
}

/// A session with the lead on the first stand-in provider, whose log holds `events`, each a whole
/// event but its session, in order; answers the payloads of its read's standing events of
/// `event_type`, in sequence order, each without its session.
async fn standing_payloads(events: &[Value], event_type: SessionEventType) -> Vec<Value> {
    let database =
        TestDatabase::new(schema_parts().with_parts(crate::agents::schema::schema_parts()));
    let session_id = test_session_id();
    let writer = database.opener()().expect("the test creates its database");
    insert_session_row(&writer, session_id.text().as_str(), None, None);
    project(
        &writer,
        session_id,
        &session_created(
            session_id,
            LEAD,
            &binding(STAND_IN_PROVIDERS[0].id, "model-a"),
        ),
    );
    for written in events {
        let mut event = written.clone();
        event["payload"]["sessionId"] = json!(session_id);
        insert_test_event(&writer, session_id, event, None, "2026-11-09T09:00:00.000Z");
    }
    let read = SessionService::new(
        Arc::new(DatabaseReadPool::new(
            database.path(),
            SESSION_SERVICE_STATEMENT_CAPACITY,
        )),
        Arc::new(|_: &SessionId| None),
        Arc::new(|_: &ProviderId| None),
    )
    .read_session(SessionReadRequest { session_id })
    .await
    .expect("the session reads");
    read.standing_events
        .into_iter()
        .filter(|standing| standing.event.event_type.as_str() == event_type.as_str())
        .map(|standing| {
            let mut payload = standing.event.payload;
            payload.remove("sessionId");
            Value::Object(payload)
        })
        .collect()
}

// A compaction on the lead's provider that left `post_compaction_tokens`, held by `run_id` or by
// no run.
fn compacted(run_id: Option<&str>, post_compaction_tokens: u64) -> Value {
    let mut payload = json!({
        "provider": STAND_IN_PROVIDERS[0].id,
        "postCompactionTokens": post_compaction_tokens,
    });
    if let Some(run_id) = run_id {
        payload["runId"] = json!(run_id);
    }
    json!({ "type": "session.context.compacted", "payload": payload })
}
