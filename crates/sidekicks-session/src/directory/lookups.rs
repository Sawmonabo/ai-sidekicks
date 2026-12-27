//! The lookups the session verbs and the sessions list share: whether a session has a directory
//! row, whether its create never finished, where it runs, the states of a session that has ended,
//! closed or being purged, and a write kept only while its session has a row.

use std::borrow::Cow;
use std::sync::LazyLock;

use rusqlite::{Connection, named_params};
use sidekicks_contracts::event::registry::SessionEventType;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::methods::SessionState;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_ipc::not_found::session::session_not_found;
use sidekicks_ipc::registry::HandlerError;
pub use sidekicks_store::database::session_place::read_session_place;
use sidekicks_store::database::sql_list::sql_list_of;
use sidekicks_store::database::statement::{
    StatementBindings, StatementResult, WriteStatement, text_binding,
};
use sidekicks_store::database::writer::{CommitHook, DatabaseWriter, WriteError};

/// The states of a session that has ended, closed or being purged, as a SQL list of quoted words
/// for a `state IN (…)` condition: such a session takes no message, ask or rule.
pub static ENDED_SESSION_STATES_SQL: LazyLock<String> = LazyLock::new(|| {
    sql_list_of([SessionState::Closed, SessionState::PurgeRequested].map(<&'static str>::from))
});

// Reads a row only while the session the `@sessionId` parameter names has a directory row.
const SESSION_EXISTS_SQL: &str = "SELECT 1 FROM sessions WHERE id = @sessionId";

/// Whether the session has a directory row, read on `reader`. Fails when SQLite refuses the read.
pub fn session_exists(reader: &Connection, session_id: &SessionId) -> rusqlite::Result<bool> {
    reader
        .prepare_cached(SESSION_EXISTS_SQL)?
        .exists(named_params! { "@sessionId": session_id.text().as_str() })
}

/// A SQL condition that holds while the session `session_id_sql` names was never activated:
/// `session.activated` is written once, by its create's finish, so its create never finished.
pub fn never_activated_sql(session_id_sql: &str) -> String {
    format!(
        "NOT EXISTS (SELECT 1 FROM session_events \
         WHERE session_id = {session_id_sql} AND type = '{}')",
        SessionEventType::SessionActivated.as_str()
    )
}

// A session left `provisioning`, or archived, closed or marked by a failed purge since, whose
// create never finished.
static UNFINISHED_CREATE_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT 1 FROM sessions WHERE id = @sessionId AND {}",
        unfinished_create_sql("@sessionId", "state")
    )
});

/// The condition shared by the list's delete action and the recovery service's admission check.
pub(super) fn unfinished_create_sql(session_id_sql: &str, state_sql: &str) -> String {
    format!(
        "CASE WHEN {state_sql} IN ({}) THEN {} ELSE 0 END",
        sql_list_of(
            [
                SessionState::Provisioning,
                SessionState::Archived,
                SessionState::Closed,
                SessionState::PurgeRequested
            ]
            .map(<&'static str>::from)
        ),
        never_activated_sql(session_id_sql)
    )
}

/// Whether the session's create never finished, read on `reader`: it is `provisioning`, or was
/// archived, closed or left marked by a failed purge since, and was never activated. Fails when
/// SQLite refuses the read.
pub fn is_unfinished_create(reader: &Connection, session_id: &SessionId) -> rusqlite::Result<bool> {
    reader
        .prepare_cached(&UNFINISHED_CREATE_SQL)?
        .exists(named_params! { "@sessionId": session_id.text().as_str() })
}

/// Holds only while the session has a directory row: the write refuses and rolls back otherwise.
pub fn session_exists_statement(session_id: &SessionId) -> WriteStatement {
    WriteStatement {
        sql: Cow::Borrowed(SESSION_EXISTS_SQL),
        bindings: StatementBindings::Named(vec![text_binding(
            "@sessionId",
            session_id.text().as_str(),
        )]),
        expected_row_count: Some(1),
    }
}

/// Why a write kept only while its session has a row was not kept.
#[derive(Debug, thiserror::Error)]
pub enum SessionWriteError {
    /// The session is not one this daemon holds (`session.notFound`), or a part of it the write
    /// names is not, such as a workflow run (`workflow.run.notFound`).
    #[error(transparent)]
    Refused(#[from] DomainError),
    /// The write was not kept.
    #[error(transparent)]
    Write(#[from] WriteError),
}

impl From<SessionWriteError> for HandlerError {
    /// A session the daemon does not hold answers `session.notFound`; a write not kept is a fault
    /// in the daemon.
    fn from(error: SessionWriteError) -> Self {
        match error {
            SessionWriteError::Refused(refusal) => Self::Refused(refusal),
            SessionWriteError::Write(fault) => Self::Internal(Box::new(fault)),
        }
    }
}

// Where `write_while_session_exists` puts the session's check, the position a write refused for
// a session with no row names.
const SESSION_CHECK_STATEMENT_INDEX: usize = 0;

/// Where [`write_while_session_exists`] puts the change, the position a write refused by the
/// change's own row count names.
pub const SESSION_CHANGE_STATEMENT_INDEX: usize = 1;

/// Writes `change` only while `session_id` has a directory row, the check at the write's start and
/// the change at [`SESSION_CHANGE_STATEMENT_INDEX`] in one write, so a purge cannot land between
/// them, and returns what `change` did. Fails with [`SessionWriteError::Refused`]
/// (`session.notFound`) for a session with no row, and with [`SessionWriteError::Write`] when the
/// write is not kept, a refusal of the change at [`SESSION_CHANGE_STATEMENT_INDEX`] among it.
pub async fn write_while_session_exists(
    writer: &DatabaseWriter,
    session_id: &SessionId,
    change: WriteStatement,
) -> Result<StatementResult, SessionWriteError> {
    write_session_change(writer, session_id, change, None).await
}

/// Checks the session and writes as [`write_while_session_exists`] does. The optional hook
/// runs on commit even if the caller has stopped waiting. Returns the same write errors.
pub(crate) async fn write_session_change(
    writer: &DatabaseWriter,
    session_id: &SessionId,
    change: WriteStatement,
    on_commit: Option<CommitHook>,
) -> Result<StatementResult, SessionWriteError> {
    let statements = vec![session_exists_statement(session_id), change];
    let result = match on_commit {
        Some(hook) => writer.write_then(statements, hook).await,
        None => writer.write(statements).await,
    };
    match result {
        Ok(mut results) => Ok(results.swap_remove(SESSION_CHANGE_STATEMENT_INDEX)),
        Err(WriteError::Refused {
            statement_index: SESSION_CHECK_STATEMENT_INDEX,
            ..
        }) => Err(session_not_found(session_id).into()),
        Err(error) => Err(error.into()),
    }
}
