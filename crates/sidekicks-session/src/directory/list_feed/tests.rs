//! The live sessions list's tests: a change behind the paged opening read, a slow subscriber held
//! to one place per session, a purge's removal, a chat's document count, the renewal running only
//! while a session runs, and the start of a session's work.

use std::sync::Arc;
use std::time::Duration;

use rusqlite::{Connection, params};
use serde_json::json;
use sidekicks_contracts::event::envelope::EventCategory;
use sidekicks_contracts::event::registry::SessionEventType;
use sidekicks_contracts::run::state::RunState;
use sidekicks_contracts::session::directory::{SessionListChange, SessionListEntry};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_ipc::stream::feed::{CreditGate, Feed as _};
use sidekicks_store::database::schema::session_directory::insert_session_row;
use sidekicks_store::database::statement::run_statement;
use sidekicks_store::database::writer::test_file::{TestDatabase, test_envelope, test_session_id};
use sidekicks_store::events::log_service::EventLogAppendOptions;
use sidekicks_store::events::log_service::test_fixture::{TestLog, open_log};
use tokio::time::timeout;

use crate::directory::list_feed::rows::ListRowSql;
use crate::directory::list_feed::subscriber::SessionListSubscriber;
use crate::directory::list_feed::{SessionListFeed, SessionListOpening};
use crate::directory::row::{DirectoryEvent, directory_statements_for};
use crate::plan_holds::NoPlanHolds;
use crate::questions::schema::schema_parts;

// Past the renewal interval, so a paused clock reaches a renewal before the wait ends.
const WAIT: Duration = Duration::from_secs(30);

// Catches the follower attached only once the list is held, which would miss a change committed
// while the opening read ran, and a second subscription reading the rows again rather than waiting
// for the read under way: the held opening serves the session as read, then its newest entry.
#[tokio::test]
async fn a_change_behind_the_opening_read_follows_it_and_a_second_opening_waits_for_it() {
    let database = TestDatabase::new(schema_parts());
    let log = open_log(&database, None).await;
    let session_id = test_session_id();
    insert_session_row(
        &database.reader(),
        session_id.text().as_str(),
        Some("before"),
        None,
    );
    let feed = SessionListFeed::for_test(&database, &log.followers);
    let paused = feed.opening_read_pause.arm();
    let first = tokio::spawn({
        let feed = Arc::clone(&feed);
        async move { feed.open().await.expect("the list opens") }
    });
    paused.reached.await.expect("the opening read finishes");
    let mut second = tokio::spawn({
        let feed = Arc::clone(&feed);
        async move { feed.open().await.expect("the list opens") }
    });
    rename(&database.reader(), session_id, "after");
    append_event(&log, session_id).await;
    assert!(
        timeout(Duration::from_millis(200), &mut second)
            .await
            .is_err(),
        "a second opening waits for the read under way"
    );
    paused.release.send(()).expect("the opening is held");

    let SessionListOpening {
        sessions,
        mut subscriber,
        ..
    } = first.await.expect("the opening task ends");
    assert_eq!(
        sessions.iter().map(name_of).collect::<Vec<_>>(),
        [Some("before")]
    );
    let gate = CreditGate::with_credit(1);
    let newest = upsert_of(&mut subscriber, &gate, session_id).await;
    assert_eq!(name_of(&newest), Some("after"));
    drop(second.await.expect("the second opening ends"));
}

// Catches a queue of changes in place of one place per session, a change sent before the pages, and
// a purged session that never leaves: a subscriber whose gate stayed shut through three renames
// sends one upsert carrying the last, and a removed row leaves the list with the chats count less.
#[tokio::test]
async fn a_slow_subscriber_sends_the_newest_entry_once_and_a_purge_removes_it() {
    let database = TestDatabase::new(schema_parts());
    let log = open_log(&database, None).await;
    let (renamed, purged, kept) = (test_session_id(), test_session_id(), test_session_id());
    let connection = database.reader();
    for session_id in [renamed, purged, kept] {
        insert_session_row(&connection, session_id.text().as_str(), None, None);
    }
    let feed = SessionListFeed::for_test(&database, &log.followers);
    let slow = feed.open().await.expect("the list opens");
    assert_eq!(slow.chat_count.get(), 3);
    assert!(slow.is_complete, "three rows fit the acknowledgment");
    let mut slow = slow.subscriber;
    let mut watching = feed.open().await.expect("the list opens").subscriber;
    let open_gate = CreditGate::with_credit(1);

    for name in ["one", "two", "three"] {
        rename(&connection, renamed, name);
        append_event(&log, renamed).await;
    }
    // The open subscriber is told in the same pass as the slow one, so once it sees the last name
    // the slow one holds the session's place.
    while name_of(&upsert_of(&mut watching, &open_gate, renamed).await) != Some("three") {}

    let newest = upsert_of(&mut slow, &open_gate, renamed).await;
    assert_eq!(name_of(&newest), Some("three"));
    assert!(
        timeout(Duration::from_millis(300), slow.next(&open_gate))
            .await
            .is_err(),
        "one place per session: nothing more waits"
    );

    connection
        .execute(
            "DELETE FROM sessions WHERE id = ?1",
            params![purged.text().as_str()],
        )
        .expect("the test deletes the purged session's row");
    feed.refresh([purged]);
    match next_change(&mut slow, &open_gate).await {
        SessionListChange::Remove {
            session_id,
            chat_count,
        } => {
            assert_eq!(session_id, purged);
            assert_eq!(chat_count.get(), 2);
        }
        other @ (SessionListChange::Page { .. } | SessionListChange::Upsert { .. }) => {
            panic!("a purged session leaves the list, not {other:?}")
        }
    }
}

// Catches a start restamped by a wait on the person, kept past the work's end, or stamped on a
// session nothing ran in: each step writes the run's row and the change's own directory statements,
// then reads the entry from the stored rows alone, as the list does after a daemon restart.
#[test]
fn a_wait_keeps_the_works_start_an_end_clears_it_and_an_idle_session_has_none() {
    let database = TestDatabase::new(schema_parts());
    let connection = database.opener()().expect("the test creates its database");
    let (working, idle) = (test_session_id(), test_session_id());
    for session_id in [working, idle] {
        insert_session_row(&connection, session_id.text().as_str(), None, None);
    }
    let (first_run, second_run) = (mint_uuid_v7().to_string(), mint_uuid_v7().to_string());
    let steps = [
        (
            &first_run,
            RunState::Starting,
            SessionEventType::AgentRunStarting,
            "10:00",
            Some("10:00"),
        ),
        (
            &first_run,
            RunState::Running,
            SessionEventType::AgentRunRunning,
            "10:01",
            Some("10:00"),
        ),
        (
            &first_run,
            RunState::WaitingForApproval,
            SessionEventType::AgentRunWaitingForApproval,
            "10:02",
            Some("10:00"),
        ),
        (
            &first_run,
            RunState::Running,
            SessionEventType::AgentRunRunning,
            "10:03",
            Some("10:00"),
        ),
        (
            &first_run,
            RunState::Completed,
            SessionEventType::AgentRunCompleted,
            "10:04",
            None,
        ),
        (
            &second_run,
            RunState::Starting,
            SessionEventType::AgentRunStarting,
            "10:05",
            Some("10:05"),
        ),
    ];
    let row_sql = ListRowSql::new(&NoPlanHolds, |_| None);
    for (run_id, state, event_type, at, started) in steps {
        connection
            .execute(
                "INSERT INTO runs (run_id, session_id, state, run_version) VALUES (?1, ?2, ?3, 0)
                   ON CONFLICT (run_id) DO UPDATE SET state = excluded.state",
                params![run_id, working.text().as_str(), <&'static str>::from(state)],
            )
            .expect("the test writes the run's row");
        let occurred_at = format!("2026-12-10T{at}:00.000Z");
        let payload = json!({ "sessionId": working, "runId": run_id });
        let event = DirectoryEvent {
            session_id: working,
            occurred_at: &occurred_at,
            category: EventCategory::RunLifecycle,
            event_type: event_type.as_str(),
            payload: payload.as_object().expect("the payload is an object"),
        };
        for statement in directory_statements_for(&event).expect("the change reads") {
            run_statement(&connection, &statement).expect("the change's statement runs");
        }
        let rows = row_sql
            .read_list_rows(&connection, &[working, idle])
            .expect("the rows read");
        for row in rows {
            let entry = row.entry.expect("a chat has an entry");
            let expected = if row.session_id == working {
                started.map(|started| format!("2026-12-10T{started}:00.000Z"))
            } else {
                None
            };
            assert_eq!(
                work_started_at_of(&entry),
                expected.as_deref(),
                "{} at {at}",
                event_type.as_str()
            );
        }
    }
}

fn work_started_at_of(entry: &SessionListEntry) -> Option<&str> {
    let work_started_at = match entry {
        SessionListEntry::Project(project) => project.work_started_at.as_ref(),
        SessionListEntry::Chat(chat) => chat.work_started_at.as_ref(),
    };
    work_started_at.map(WireInstant::as_str)
}

fn name_of(entry: &SessionListEntry) -> Option<&str> {
    match entry {
        SessionListEntry::Project(project) => project.name.as_ref().map(FreeFormText::as_str),
        SessionListEntry::Chat(chat) => chat.name.as_ref().map(FreeFormText::as_str),
    }
}

fn rename(connection: &Connection, session_id: SessionId, name: &str) {
    connection
        .execute(
            "UPDATE sessions SET name = ?1 WHERE id = ?2",
            params![name, session_id.text().as_str()],
        )
        .expect("the test renames the session's row");
}

// An event of the session's log, so its follower names the session.
async fn append_event(log: &TestLog, session_id: SessionId) {
    let event = serde_json::from_value(json!({
        "type": "agent.toolCall.invoked",
        "payload": {
            "sessionId": session_id,
            "runId": mint_uuid_v7().to_string(),
            "toolName": "Read",
        },
    }))
    .expect("the test writes an agent.toolCall.invoked event");
    log.service
        .append(
            test_envelope(session_id, &event),
            EventLogAppendOptions::default(),
        )
        .await
        .expect("the event is appended");
}

async fn next_change(
    subscriber: &mut SessionListSubscriber,
    gate: &CreditGate,
) -> SessionListChange {
    timeout(WAIT, subscriber.next(gate))
        .await
        .expect("a change comes")
        .expect("the list reads")
        .expect("the stream goes on")
}

// The first upsert of `session_id`, passing over every other change.
async fn upsert_of(
    subscriber: &mut SessionListSubscriber,
    gate: &CreditGate,
    session_id: SessionId,
) -> SessionListEntry {
    loop {
        if let SessionListChange::Upsert { entry, .. } = next_change(subscriber, gate).await {
            let is_session = match &*entry {
                SessionListEntry::Project(project) => project.session_id == session_id,
                SessionListEntry::Chat(chat) => chat.session_id == session_id,
            };
            if is_session {
                return *entry;
            }
        }
    }
}
