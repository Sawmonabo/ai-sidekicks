//! The exchange table: one row per pair of sessions trading messages, counting the messages since
//! the person last wrote in either, which each session's line shows and an interrupt follows to
//! reach the other end.

use std::borrow::Cow;

use rusqlite::{Connection, Row, named_params};
use sidekicks_contracts::event::registry::SessionEventType;
use sidekicks_contracts::event::version::EVENT_FIELD_MAX_LEN;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::name::SESSION_NAME_MAX_LEN;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_store::database::statement::{
    StatementBindings, WriteStatement, named_bindings, text_binding,
};
use sidekicks_store::database::stored_column::text_column;

use crate::attention::read::SessionName;
use crate::links::recorded::{RecordedSessionLink, recorded_session_link_statement};

/// The statements the store's reads run: a session's line and a transcript's exchange lookup.
pub const SESSION_EXCHANGE_STORE_STATEMENT_CAPACITY: usize = 2;

/// Whether an exchange message replaces the ordinary interruption of the same turn.
/// The session, run and turn are SQL columns or parameters, and the caller sets the read bound.
pub(crate) fn ended_exchange_sql(session: &str, run: &str, turn: &str, readable: &str) -> String {
    format!(
        "EXISTS (SELECT 1 FROM session_events AS exchange
          WHERE exchange.session_id = {session} AND exchange.run_id = {run}
            AND exchange.type = '{ended}' AND {readable}
            AND CASE WHEN json_valid(exchange.payload)
                     THEN json_extract(exchange.payload, '$.turnNumber') END = {turn})",
        ended = SessionEventType::SessionExchangeEnded.as_str(),
    )
}

/// Deletes every exchange the session the `@sessionId` parameter names is on, at either end: the
/// person writing in it, and the purge of it.
pub const DELETE_SESSION_EXCHANGES_SQL: &str =
    "DELETE FROM session_exchanges WHERE session_id = @sessionId OR peer_session_id = @sessionId";

const RECORD_MESSAGE_SQL: &str = "INSERT INTO session_exchanges
    (session_id, peer_session_id, messages_since_user_wrote,
     latest_event_id, started_at, updated_at)
  VALUES (@sessionId, @peerSessionId, 1, @eventId, @now, @now)
  ON CONFLICT (session_id, peer_session_id) DO UPDATE
    SET messages_since_user_wrote = messages_since_user_wrote + 1, updated_at = excluded.updated_at,
        latest_event_id = excluded.latest_event_id,
        rowid = (SELECT MAX(rowid) + 1 FROM session_exchanges)";

// Use the same order as the session list, including arrivals within the same millisecond.
const SELECT_EXCHANGES_SQL: &str = "SELECT peer.id, peer.name, peer.shape,
        origin.name, origin.shape, pair.latest_event_id
    FROM session_exchanges pair JOIN sessions origin ON origin.id = @sessionId
    JOIN sessions peer ON peer.id = CASE WHEN pair.session_id = @sessionId
        THEN pair.peer_session_id ELSE pair.session_id END
    WHERE pair.session_id = @sessionId OR pair.peer_session_id = @sessionId
    ORDER BY pair.updated_at DESC, pair.rowid DESC LIMIT @limit";

/// The peer's public name, using its shape's untitled label without exposing conversation text.
pub(crate) fn exchange_name(
    row: &Row<'_>,
    first: usize,
) -> rusqlite::Result<FreeFormText<SESSION_NAME_MAX_LEN>> {
    let name = SessionName::of_row(row, first)?.display_name();
    FreeFormText::new(name.as_str().to_owned()).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(
            first,
            rusqlite::types::Type::Text,
            Box::new(error),
        )
    })
}

/// The names and message boundary seen when the exchange was selected for interruption.
#[derive(Clone)]
pub struct ExchangePeer {
    /// The other session.
    pub peer_session_id: SessionId,
    /// The other session's name.
    pub peer_name: String,
    /// The name on this side.
    pub session_name: String,
    /// The sender event for the most recently counted message, also shown in the list.
    pub latest_event_id: FreeFormText<EVENT_FIELD_MAX_LEN>,
}

impl ExchangePeer {
    fn bindings(&self, session: SessionId) -> Vec<(Cow<'static, str>, rusqlite::types::Value)> {
        let mut bindings = pair_bindings(session, self.peer_session_id);
        bindings.push(text_binding("@eventId", self.latest_event_id.as_str()));
        bindings
    }

    /// A person writing on either side clears the pair. Even a new exchange with the same
    /// peer must not inherit the interruption of the previous one.
    pub fn is_current(&self, reader: &Connection, session: SessionId) -> rusqlite::Result<bool> {
        let bindings = self.bindings(session);
        reader.query_row(
            "SELECT EXISTS(SELECT 1 FROM session_exchanges
                WHERE session_id = @sessionId AND peer_session_id = @peerSessionId
                    AND latest_event_id = @eventId)",
            named_bindings(&bindings).as_slice(),
            |row| row.get(0),
        )
    }

    /// End this pair only if it is still current when the events commit.
    pub fn end_statement(&self, session: SessionId) -> WriteStatement {
        WriteStatement {
            sql: Cow::Borrowed(
                "DELETE FROM session_exchanges
                 WHERE session_id = @sessionId AND peer_session_id = @peerSessionId
                    AND latest_event_id = @eventId",
            ),
            bindings: StatementBindings::Named(self.bindings(session)),
            expected_row_count: Some(1),
        }
    }
}

/// Deletes every exchange `session_id` is on, for the write that records the person writing in it,
/// so the next message between the pair starts a new count at one.
pub fn person_wrote_statement(session_id: &SessionId) -> WriteStatement {
    WriteStatement {
        sql: Cow::Borrowed(DELETE_SESSION_EXCHANGES_SQL),
        bindings: StatementBindings::Named(vec![text_binding(
            "@sessionId",
            session_id.text().as_str(),
        )]),
        expected_row_count: None,
    }
}

/// The pair shown on this session, or every direct exchange for Interrupt everything.
pub fn exchanges_of(
    reader: &Connection,
    session_id: SessionId,
    all: bool,
) -> rusqlite::Result<Vec<ExchangePeer>> {
    reader
        .prepare_cached(SELECT_EXCHANGES_SQL)?
        .query_map(
            named_params! {
                "@sessionId": session_id.text().as_str(),
                "@limit": if all { -1 } else { 1 },
            },
            |row| {
                Ok(ExchangePeer {
                    peer_session_id: text_column(row, 0, |text| SessionId::new(&text))?,
                    peer_name: exchange_name(row, 1)?.into_string(),
                    session_name: exchange_name(row, 3)?.into_string(),
                    latest_event_id: text_column(row, 5, FreeFormText::new)?,
                })
            },
        )?
        .collect()
}

/// Counts a send or a delivered answer in the same write as the event on the two sessions.
pub fn count_message_statement(
    sender: SessionId,
    target: SessionId,
    event_id: &str,
) -> WriteStatement {
    let mut bindings = pair_bindings(sender, target);
    bindings.push(text_binding("@eventId", event_id));
    bindings.push(text_binding("@now", WireInstant::now().as_str()));
    WriteStatement {
        sql: Cow::Borrowed(RECORD_MESSAGE_SQL),
        bindings: StatementBindings::Named(bindings),
        expected_row_count: Some(1),
    }
}

fn pair_bindings(
    sender: SessionId,
    target: SessionId,
) -> Vec<(Cow<'static, str>, rusqlite::types::Value)> {
    let (first, second) = if sender.text().as_str() < target.text().as_str() {
        (sender, target)
    } else {
        (target, sender)
    };
    vec![
        text_binding("@sessionId", first.text().as_str()),
        text_binding("@peerSessionId", second.text().as_str()),
    ]
}

/// Reset the person's exchange and record each other session named in their message once.
/// These statements belong in the same write as the message.
pub fn composer_statements(
    session_id: SessionId,
    mut mentions: Vec<SessionId>,
    occurred_at: &str,
) -> Vec<WriteStatement> {
    mentions.sort_unstable();
    mentions.dedup();
    let mut statements = vec![person_wrote_statement(&session_id)];
    for target_session_id in mentions {
        if target_session_id != session_id {
            statements.push(recorded_session_link_statement(&RecordedSessionLink {
                source_session_id: session_id,
                target_session_id,
                kind: sidekicks_contracts::session::links::SessionLinkKind::Mentioned,
                occurred_at: occurred_at.to_owned(),
            }));
        }
    }
    statements
}
