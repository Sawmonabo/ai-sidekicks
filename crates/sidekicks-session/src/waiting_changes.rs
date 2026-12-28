//! The changes to a session's level and rules its provider process has not taken, a column of its
//! `sessions` row: each list its driver reports is stored in the write of its
//! `session.waitingChanges.changed`, and the daemon's start clears each writable list with its
//! event, since no process outlives the daemon.

use std::borrow::Cow;
use std::sync::LazyLock;

use sidekicks_contracts::event::session::SessionEvent;
use sidekicks_contracts::session::controls::events::{
    SessionWaitingChange, SessionWaitingChangesChangedPayload,
};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_store::database::connection::read_pool::{
    DatabaseReadError, DatabaseReadPool, ReadLength,
};
use sidekicks_store::database::statement::{StatementBindings, WriteStatement, text_binding};
use sidekicks_store::database::stored_column::text_column;
use sidekicks_store::events::session::appender::{
    SessionEventAppender, SessionEventDraft, SessionEventEmitError, SessionEventLinkage,
};
use sidekicks_store::events::session::ownership::writable_sql;

const STORE_WAITING_CHANGES_SQL: &str =
    "UPDATE sessions SET waiting_changes = @waitingChanges WHERE id = @sessionId";

static SELECT_WAITING_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT id FROM sessions WHERE waiting_changes <> '[]' AND {}",
        writable_sql("sessions.id")
    )
});

/// Why the start could not clear the lists the last processes left.
#[derive(Debug, thiserror::Error)]
pub enum WaitingChangesClearError {
    /// The sessions holding a list could not be read.
    #[error("the sessions with changes waiting could not be read")]
    Read(#[from] DatabaseReadError),
    /// The sessions holding a list could not be listed.
    #[error("the sessions with changes waiting could not be listed")]
    Query(#[from] rusqlite::Error),
    /// A session's list could not be cleared with its event.
    #[error("a session's waiting changes could not be cleared")]
    Clear(#[from] SessionEventEmitError),
}

/// The statement storing `waiting_changes` as the session's list, committed in its event's own
/// write; the write refuses a session with no row.
pub(crate) fn waiting_changes_change_statement(
    session_id: &SessionId,
    waiting_changes: &[SessionWaitingChange],
) -> WriteStatement {
    let stored = serde_json::to_string(waiting_changes).expect("a wire list serializes");
    WriteStatement {
        sql: Cow::Borrowed(STORE_WAITING_CHANGES_SQL),
        bindings: StatementBindings::Named(vec![
            text_binding("@sessionId", session_id.text().as_str()),
            text_binding("@waitingChanges", &stored),
        ]),
        expected_row_count: Some(1),
    }
}

/// Clears each writable session's list in one write with the `session.waitingChanges.changed` that
/// says none waits; run at the start before the socket serves or any process starts. Answers how
/// many it cleared. Fails as the listing or a session's write fails, the sessions before it
/// cleared.
pub async fn clear_waiting_changes(
    reads: &DatabaseReadPool,
    appender: &SessionEventAppender,
) -> Result<usize, WaitingChangesClearError> {
    let waiting = reads
        .read(ReadLength::Short, |reader| {
            Ok::<_, WaitingChangesClearError>(
                reader
                    .prepare_cached(&SELECT_WAITING_SQL)?
                    .query_map([], |row| text_column(row, 0, |text| SessionId::new(&text)))?
                    .collect::<rusqlite::Result<Vec<_>>>()?,
            )
        })
        .await?;
    for session_id in &waiting {
        let payload = SessionWaitingChangesChangedPayload {
            session_id: *session_id,
            waiting_changes: Vec::new(),
        };
        let event = SessionEventDraft::of_session(
            *session_id,
            &SessionEvent::SessionWaitingChangesChanged(payload),
        )
        .map_err(SessionEventEmitError::from)?;
        let linkage = SessionEventLinkage {
            transactional_prelude: vec![waiting_changes_change_statement(session_id, &[])],
            ..SessionEventLinkage::default()
        };
        appender
            .append(event, linkage)
            .await
            .map_err(SessionEventEmitError::from)?;
    }
    Ok(waiting.len())
}
