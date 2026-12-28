//! The links the daemon records from events: written inside the producing event's own write, so a
//! link exists exactly when its event does, and named by session id, so a rename changes none.

use std::borrow::Cow;

use sidekicks_contracts::event::envelope::DAEMON_SCOPE_SENTINEL_SESSION_ID;
use sidekicks_contracts::event::registry::SessionEventType;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::links::SessionLinkKind;
use sidekicks_store::database::statement::{
    DATABASE_NOW_SQL, StatementBindings, WriteStatement, text_binding,
};
use sidekicks_store::events::session::ownership::local_owner_sql;
use sidekicks_store::events::session::skipped_ranges::outside_skipped_ranges_sql;

// A repeat of the same pair and kind is one more use: `messaged` counts the messages traded.
const RECORD_LINK_SQL: &str = "INSERT INTO session_links
    (source_session_id, target_session_id, kind, use_count, first_at, last_at)
  VALUES (@sourceSessionId, @targetSessionId, @kind, 1, @occurredAt, @occurredAt)
  ON CONFLICT (source_session_id, target_session_id, kind)
  DO UPDATE SET use_count = use_count + 1, last_at = excluded.last_at";

/// One link an event records, from the session that acted to the one it acted on.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecordedSessionLink {
    /// The session that acted.
    pub source_session_id: SessionId,
    /// The session it acted on.
    pub target_session_id: SessionId,
    /// What it did: any kind but `related`, which is added on purpose, by a person or by an agent
    /// asked to; none is ever removed.
    pub kind: SessionLinkKind,
    /// When the event occurred, in the stored form.
    pub occurred_at: String,
}

/// The statement an event's producer puts in that event's write to record its link, or count one
/// more use of it. Once the write commits, the producer asks the related ranking to re-score
/// around the two sessions.
pub fn recorded_session_link_statement(link: &RecordedSessionLink) -> WriteStatement {
    WriteStatement {
        sql: Cow::Borrowed(RECORD_LINK_SQL),
        bindings: StatementBindings::Named(vec![
            text_binding("@sourceSessionId", link.source_session_id.text().as_str()),
            text_binding("@targetSessionId", link.target_session_id.text().as_str()),
            text_binding("@kind", <&'static str>::from(link.kind)),
            text_binding("@occurredAt", &link.occurred_at),
        ]),
        expected_row_count: None,
    }
}

/// Confirm a remote copy on its original computer. The parent can be purged after
/// capture, and the child may already have moved here before the receipt arrived.
pub fn acknowledge_copy_statement(child: SessionId, parent: SessionId) -> WriteStatement {
    WriteStatement {
        sql: format!(
            "INSERT INTO session_links
              (source_session_id,target_session_id,kind,use_count,first_at,last_at)
             SELECT ?,id,?,1,{DATABASE_NOW_SQL},{DATABASE_NOW_SQL}
               FROM sessions WHERE id=?
             ON CONFLICT(source_session_id,target_session_id,kind) DO NOTHING"
        )
        .into(),
        bindings: StatementBindings::Positional(vec![
            child.to_string().into(),
            <&str>::from(SessionLinkKind::CopiedFrom).to_owned().into(),
            parent.to_string().into(),
        ]),
        expected_row_count: None,
    }
}

/// Run after restoring links or acknowledging a copy, in the same write. A missing peer
/// may live on another computer. Only a local purge receipt can retire its link here.
pub fn discard_purged_peers_statement(session: SessionId) -> WriteStatement {
    WriteStatement {
        sql: format!(
            "WITH peers(id) AS (
               SELECT target_session_id FROM session_links WHERE source_session_id=?1
               UNION
               SELECT source_session_id FROM session_links WHERE target_session_id=?1
             ), missing AS MATERIALIZED (
               SELECT id FROM peers
                WHERE NOT EXISTS (SELECT 1 FROM sessions WHERE id=peers.id)
                  AND {}
             ), purged(id) AS MATERIALIZED (
               SELECT DISTINCT json_extract(removed.value, '$.sessionId')
                 FROM session_events AS receipt,
                      json_each(receipt.payload, '$.removedSessions') AS removed
                WHERE EXISTS (SELECT 1 FROM missing)
                  AND receipt.session_id=?2 AND receipt.type=?3 AND receipt.historical=0
                  AND {}
                  AND json_valid(receipt.payload) AND removed.type='object'
                  AND json_extract(removed.value, '$.sessionId') IN (SELECT id FROM missing)
             )
             DELETE FROM session_links
              WHERE (source_session_id=?1 AND target_session_id IN (SELECT id FROM purged))
                 OR (target_session_id=?1 AND source_session_id IN (SELECT id FROM purged))",
            local_owner_sql("peers.id"),
            outside_skipped_ranges_sql("receipt"),
        )
        .into(),
        bindings: StatementBindings::Positional(vec![
            session.to_string().into(),
            DAEMON_SCOPE_SENTINEL_SESSION_ID.to_string().into(),
            SessionEventType::SessionEventCompacted
                .as_str()
                .to_owned()
                .into(),
        ]),
        expected_row_count: None,
    }
}
