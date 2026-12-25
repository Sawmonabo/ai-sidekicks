use std::io;

use rusqlite::params;
use sidekicks_contracts::event::envelope::{
    HydratedContentUnavailableReason, HydratedSessionEventContent,
};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_contracts::wire::integer::SafeInt;
use zstd::zstd_safe;

use super::{
    HYDRATED_PAGE_TEXT_BYTES, MalformedStoredEventFault, SessionEventReads, SessionLogReadError,
    body_read_error,
};
use crate::database::schema::schema_parts;
use crate::database::writer::test_file::{TestDatabase, test_session_id};
use crate::events::content::codec::{
    BodyDecodeError, BodyStreamError, ZSTD_OUT_OF_MEMORY, stream_read_failure,
};
use crate::events::test_log::SessionTestLog;

const WELL_FORMED_INSTANT: &str = "2026-10-14T09:00:00.000Z";

#[test]
fn a_malformed_stored_row_is_refused_naming_its_event_and_session() {
    let database = TestDatabase::new(schema_parts());
    let writer = database.opener()().expect("the test creates its database");
    let reader = database.reader();
    let reads = SessionEventReads::new(&reader, |_: &SessionId| None);
    for (occurred_at, category, payload, faulty_member) in [
        (WELL_FORMED_INSTANT, "sessionLifecycle", "[]", "payload"),
        (
            WELL_FORMED_INSTANT,
            "sessionLifecycle",
            r#"{"__proto__":{}}"#,
            "__proto__",
        ),
        (
            "2026-10-14T09:00:00.0001Z",
            "sessionLifecycle",
            "{}",
            "occurred_at",
        ),
        (WELL_FORMED_INSTANT, "lifecycle", "{}", "category"),
    ] {
        let (session_id, event_id) = (test_session_id(), mint_uuid_v7().to_string());
        writer
            .execute(
                "INSERT INTO session_events
                   (id, session_id, sequence, occurred_at, monotonic_ns, category, type, payload)
                 VALUES (?1, ?2, 0, ?3, 0, ?4, 'session.pinned', ?5)",
                params![
                    event_id,
                    session_id.text().as_str(),
                    occurred_at,
                    category,
                    payload
                ],
            )
            .expect("the test writes its row");

        let Err(SessionLogReadError::Malformed(malformed)) = reads.read_window(&session_id, 0, 0)
        else {
            panic!("a malformed {faulty_member} must refuse the row");
        };
        let found_member = match &malformed.fault {
            MalformedStoredEventFault::PayloadNotObject(_) => "payload",
            MalformedStoredEventFault::PrototypeMember => "__proto__",
            MalformedStoredEventFault::Column { column, .. } => column,
            MalformedStoredEventFault::Check(_) => "check",
        };
        assert_eq!(found_member, faulty_member);
        assert_eq!(malformed.event_id, event_id);
        assert_eq!(malformed.session_id, session_id.text().as_str());
    }
}

// A hydrated read decodes each stored piece of a row, a compressed one among them, and joins
// them after the row's own with the joined body's length, leaves the event's payload as stored,
// and reads a row with no body as absent. Killed by joining the stored bytes undecoded, by
// dropping a piece, by the row's own length taken for the whole, and by reading a missing body as
// an empty one.
#[test]
fn a_hydrated_read_joins_each_rows_decoded_bodies() {
    let log = SessionTestLog::new(schema_parts());
    let opening = "\u{e9}".repeat(1_500);
    let (row, _) = log.reply("m1", Some((0, 1)), &opening);
    log.reply("m1", Some((0, 1)), " and the rest.");
    let (bare, _) = log.tool_completion(log.run_id, "call-1", None, None);
    let reader = log.reader();
    let stored_payload: String = reader
        .query_row(
            "SELECT payload FROM session_events WHERE sequence = ?1",
            [row],
            |row| row.get(0),
        )
        .expect("the row reads");

    let reads = SessionEventReads::new(&reader, |_: &SessionId| None);
    let page = reads
        .read_run_page_hydrated(
            &log.session_id,
            &log.run_id,
            -1,
            &["agent.message.sent", "agent.toolCall.completed"],
            None,
            None,
        )
        .expect("the run reads");
    assert!(page.oversized.is_none());
    let events = page.events;
    let sequences: Vec<i64> = events
        .iter()
        .map(|event| i64::from(event.event.sequence))
        .collect();
    assert_eq!(sequences, [row, bare]);
    assert_eq!(
        serde_json::to_string(&events[0].event.payload).expect("a payload serializes"),
        stored_payload
    );
    let joined = format!("{opening} and the rest.");
    assert_eq!(
        events[0].content,
        HydratedSessionEventContent::Available {
            content_length: SafeInt::new(joined.len() as u64),
            body: joined,
        }
    );
    assert_eq!(
        events[1].content,
        HydratedSessionEventContent::Unavailable {
            reason: HydratedContentUnavailableReason::Absent,
        }
    );
}

// A hydrated page loads rows while their bodies stay within the page's text, stops before the
// row that passes it, and hands back a row whose body alone passes it unloaded, by itself.
// Killed by a page that loads past its text, and by a long row loaded with the others.
#[test]
fn a_hydrated_page_stays_within_its_text() {
    let budget = usize::try_from(HYDRATED_PAGE_TEXT_BYTES).expect("the test can hold a page");
    let log = SessionTestLog::new(schema_parts());
    let (first, _) = log.reply("m1", None, &"a".repeat(budget / 2));
    let (second, _) = log.reply("m2", None, &"b".repeat(budget / 2 + 1));
    let (long, _) = log.reply("m3", None, &"c".repeat(budget + 1));
    let (last, _) = log.reply("m4", None, "the last reply");
    let reader = log.reader();
    let reads = SessionEventReads::new(&reader, |_: &SessionId| None);
    let sequences = |page: &super::HydratedPage| -> Vec<i64> {
        page.events
            .iter()
            .map(|event| i64::from(event.event.sequence))
            .collect()
    };

    let page = reads
        .read_page_hydrated(&log.session_id, -1, None)
        .expect("the first page reads");
    assert_eq!(sequences(&page), [first]);
    assert!(page.oversized.is_none());

    let page = reads
        .read_page_hydrated(&log.session_id, first, None)
        .expect("the second page reads");
    assert_eq!(sequences(&page), [second]);
    assert!(page.oversized.is_none());

    let page = reads
        .read_page_hydrated(&log.session_id, second, None)
        .expect("the long row's page reads");
    assert_eq!(sequences(&page), Vec::<i64>::new());
    let unloaded = page.oversized.expect("the long row comes back unloaded");
    assert_eq!(i64::from(unloaded.event.sequence), long);
    assert_eq!(unloaded.pieces.len(), 1);

    let page = reads
        .read_page_hydrated(&log.session_id, long, None)
        .expect("the last page reads");
    assert_eq!(sequences(&page), [last]);
}

// A body zstd had no memory to decode is a failed read, whether its context could not be made, a
// whole-body decode ran out or zstd's stream ran out midway, so a projection rebuild never marks a
// healthy session unreadable over it; a body that does not read back as stated is the malformed
// row it is. Killed by reading any of the three as a damaged row.
#[test]
fn a_body_that_cannot_be_read_is_a_failed_read_or_a_malformed_row() {
    let log = SessionTestLog::new(schema_parts());
    log.reply("m1", None, "a reply");
    let reader = log.reader();
    let page = SessionEventReads::new(&reader, |_: &SessionId| None)
        .read_page_hydrated(&log.session_id, -1, None)
        .expect("the page reads");

    for failure in [
        BodyStreamError::OutOfMemory,
        BodyStreamError::from(BodyDecodeError::OutOfMemory),
        stream_read_failure(io::Error::other(zstd_safe::get_error_name(
            ZSTD_OUT_OF_MEMORY,
        ))),
    ] {
        let read_error = body_read_error(&page.events[0].event, failure);
        assert!(
            matches!(read_error, SessionLogReadError::Database(_)),
            "{read_error:?}"
        );
    }
    let damaged = body_read_error(
        &page.events[0].event,
        BodyStreamError::from(BodyDecodeError::NoLength),
    );
    assert!(
        matches!(damaged, SessionLogReadError::Malformed(_)),
        "{damaged:?}"
    );
}
