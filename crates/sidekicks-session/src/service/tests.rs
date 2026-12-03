use std::sync::Arc;

use serde_json::{Value, json};
use sidekicks_contracts::event::session::SessionEvent;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::methods::SessionReadRequest;
use sidekicks_store::database::connection::read_pool::DatabaseReadPool;
use sidekicks_store::database::schema::session_directory::insert_session_row;
use sidekicks_store::database::writer::test_file::{
    TestDatabase, insert_test_event, test_session_id,
};

use super::{SESSION_SERVICE_STATEMENT_CAPACITY, SessionService};
use crate::agents::projection::test_fixture::{
    binding, project, resolved_run_queued, session_created,
};
use crate::questions::schema::schema_parts;

/// The session's lead, on `claude` until a move in the log takes it off.
const LEAD: &str = "019a0000-0000-7000-8000-000000000002";

/// A second agent of the session, on `codex` until a move in the log takes it off.
const REVIEWER: &str = "019a0000-0000-7000-8000-000000000003";

/// A session with the lead on `claude` and the reviewer on `codex`, whose log holds `notices`,
/// each a `session.notice.posted` payload but its session, or a whole event where it names its
/// `type`, in order, a binding change also moving its agent; answers the notice payloads of its
/// read's standing events, in sequence order.
async fn standing_notices(notices: &[Value]) -> Vec<Value> {
    let database =
        TestDatabase::new(schema_parts().with_parts(crate::agents::schema::schema_parts()));
    let session_id = test_session_id();
    let writer = database.opener()().expect("the test creates its database");
    insert_session_row(&writer, session_id.text().as_str(), None, None);
    project(
        &writer,
        session_id,
        &session_created(session_id, LEAD, &binding("claude", "model-a")),
    );
    project(
        &writer,
        session_id,
        &resolved_run_queued(
            session_id,
            "019a0000-0000-7000-8000-000000000004",
            REVIEWER,
            &binding("codex", "model-a"),
        ),
    );
    for notice in notices {
        let event = if notice.get("type").is_some() {
            let mut event = notice.clone();
            event["payload"]["sessionId"] = json!(session_id);
            if event["type"] == "agent.providerBinding.changed" {
                let moved: SessionEvent =
                    serde_json::from_value(event.clone()).expect("the move reads as its event");
                project(&writer, session_id, &moved);
            }
            event
        } else {
            let mut payload = notice.clone();
            payload["sessionId"] = json!(session_id);
            json!({ "type": "session.notice.posted", "payload": payload })
        };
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
        .filter(|standing| standing.event.event_type.as_str() == "session.notice.posted")
        .map(|standing| {
            let mut payload = standing.event.payload;
            payload.remove("sessionId");
            Value::Object(payload)
        })
        .collect()
}

fn crash_loop(provider: &str) -> Value {
    json!({ "kind": "providerCrashLoop", "provider": provider, "exitCode": 1 })
}

/// A crash loop stands until the restart, the build move or the new start's reading that ends it,
/// per provider, and a later crash loop draws it again; a reading of one file ends none. Killed by
/// dropping the crash-loop arm, by keeping the newest row of either kind, by grouping across
/// providers, by a build move or a new start's reading that leaves the loop standing, and by a
/// file's clean load that ends it.
#[tokio::test]
async fn a_crash_loop_stands_until_its_restart() {
    let restarted = json!({ "kind": "providerRestarted", "provider": "codex" });
    let moved = json!({
        "kind": "providerUpdated",
        "provider": "codex",
        "fromVersion": "0.166.0",
        "toVersion": "0.167.0",
    });
    let started = json!({ "kind": "settingsLoaded", "provider": "codex" });
    let file_loaded =
        json!({ "kind": "settingsLoaded", "provider": "codex", "file": "/c/config.toml" });
    // The build move ends the loop and stands itself until a send.
    assert_eq!(
        standing_notices(&[crash_loop("codex"), moved.clone()]).await,
        [moved]
    );
    assert_eq!(
        standing_notices(&[crash_loop("codex"), started]).await,
        Vec::<Value>::new()
    );
    assert_eq!(
        standing_notices(&[crash_loop("codex"), file_loaded]).await,
        [crash_loop("codex")]
    );
    assert_eq!(
        standing_notices(&[crash_loop("codex"), crash_loop("claude"), restarted.clone(),]).await,
        [crash_loop("claude")]
    );
    assert_eq!(
        standing_notices(&[crash_loop("codex"), restarted, crash_loop("codex")]).await,
        [crash_loop("codex")]
    );
}
