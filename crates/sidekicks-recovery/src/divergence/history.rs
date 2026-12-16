//! The newest unanswered question for each run, shared by recovery and the run stream.

use std::sync::LazyLock;

use rusqlite::{Connection, named_params};
use sidekicks_contracts::event::envelope::EventEnvelope;
use sidekicks_contracts::event::registry::SessionEventType;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_store::events::session::read::{
    SELECTED_COLUMNS, SessionEventReads, SessionLogReadError, readable_event_sql,
};

/// Stored questions and answers, in the order expected by the question reader.
pub const RECOVERY_EVENT_TYPES: [&str; 2] = [
    SessionEventType::AgentRunRecoveryRequested.as_str(),
    SessionEventType::AgentRunRecoveryResolved.as_str(),
];

static OPEN_QUESTIONS: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT {SELECTED_COLUMNS}
         FROM session_events AS event
         WHERE event.session_id = @session AND event.type = @requested
           AND event.sequence > @after AND {readable}
           AND NOT EXISTS (
             SELECT 1 FROM session_events AS later
             WHERE later.session_id = event.session_id AND later.run_id = event.run_id
               AND later.type IN (@requested, @resolved) AND later.sequence > event.sequence
               AND {later_readable})
         ORDER BY event.sequence LIMIT @limit",
        readable = readable_event_sql("event"),
        later_readable = readable_event_sql("later"),
    )
});

/// Reads open questions through the given head, in order, respecting the damaged history bound.
/// A negative limit returns all open questions. A read failure leaves the caller's cursor intact.
pub fn open_questions(
    reader: &Connection,
    damaged: impl Fn(&SessionId) -> Option<i64>,
    session_id: &SessionId,
    after: i64,
    before: Option<i64>,
    limit: i64,
) -> Result<Vec<EventEnvelope>, SessionLogReadError> {
    let reads = SessionEventReads::new(reader, damaged);
    reads.read_envelopes(
        &OPEN_QUESTIONS,
        named_params! {
            "@session": session_id.text().as_str(),
            "@requested": RECOVERY_EVENT_TYPES[0],
            "@resolved": RECOVERY_EVENT_TYPES[1],
            "@after": after,
            "@read_bound": reads.read_bound(session_id, before),
            "@limit": limit,
        },
    )
}
