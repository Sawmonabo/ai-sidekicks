//! The links the daemon records from events: written inside the producing event's own write, so a
//! link exists exactly when its event does, and named by session id, so a rename changes none.

use std::borrow::Cow;

use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::links::SessionLinkKind;
use sidekicks_store::database::statement::{
    DATABASE_NOW_SQL, StatementBindings, WriteStatement, text_binding,
};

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
