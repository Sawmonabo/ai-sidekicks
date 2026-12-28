//! A watched request follows the session until the driver authorizes its first input.
//! Keep the exact destination with the attempt until the receipt is settled.

use std::borrow::Cow;
use std::sync::LazyLock;

use rusqlite::{Connection, OptionalExtension as _, params};
use sidekicks_contracts::run::queue::QueueItemId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_store::database::statement::{
    StatementBindings, WriteStatement, nullable_text_binding, text_binding,
};
use sidekicks_store::database::stored_column::text_column;
use sidekicks_store::events::session::skipped_ranges::outside_skipped_ranges_sql;

use super::{HELD, HeldMessage, MessageSource, OPEN};
use crate::messaging::webhooks::WebhookTarget;

/// Reserve before dispatch, or undo only a hand the driver explicitly left queued.
/// An answer lost between the provider and the receipt write consumes the attempt.
pub fn attempt_statement(
    held: &HeldMessage,
    reserve: bool,
    target: Option<&WebhookTarget>,
) -> WriteStatement {
    let destination = target.map(|value| serde_json::to_string(value).expect("a typed target"));
    let attempts = i64::from(held.attempts);
    let (previous, next, expected, destination) = if reserve {
        (attempts, attempts + 1, None, destination)
    } else {
        (attempts + 1, attempts, destination, None)
    };
    WriteStatement {
        sql: Cow::Owned(format!(
            "UPDATE session_paused_message_queue SET attempts = @next,
                 attempt_target = @destination
             WHERE target_session_id = @target AND source_session_id = @source
               AND source_event_id = @event AND attempts = @previous
               AND attempt_target IS @expected
               AND EXISTS (SELECT 1 FROM session_events AS event WHERE event.id = @event AND {})",
            outside_skipped_ranges_sql("event")
        )),
        bindings: StatementBindings::Named(vec![
            text_binding("@target", held.send.target_session_id.text().as_str()),
            text_binding("@source", &held.source.address()),
            text_binding("@event", &held.source_event_id),
            nullable_text_binding("@expected", expected.as_deref()),
            nullable_text_binding("@destination", destination.as_deref()),
            ("@previous".into(), previous.into()),
            ("@next".into(), next.into()),
        ]),
        expected_row_count: Some(1),
    }
}

/// Read the original authorization on either side of the atomic queue transfer.
pub fn request_attempt(
    reader: &Connection,
    session: SessionId,
    source: MessageSource,
    id: QueueItemId,
) -> rusqlite::Result<Option<WebhookTarget>> {
    static ATTEMPT: LazyLock<String> = LazyLock::new(|| {
        format!(
            "SELECT q.attempt_target {} AND q.target_session_id = ?1
              AND q.source_session_id = ?2 AND e.correlation_id = ?3 AND q.attempts > 0
             UNION ALL
             SELECT q.attempt_target {} AND q.target_session_id = ?1
              AND q.source_session_id = ?2 AND q.message_id = ?3",
            *HELD, *OPEN
        )
    });
    reader
        .prepare_cached(&ATTEMPT)?
        .query_row(
            params![session.text().as_str(), source.address(), id.to_string()],
            |row| text_column(row, 0, |text| serde_json::from_str(&text)),
        )
        .optional()
}
