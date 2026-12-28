//! A transfer drains admitted effects before freezing the source. The durable check also
//! covers a restart and a write that was queued before the transfer took its hold.

use std::sync::LazyLock;

use rusqlite::Connection;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_std::keyed_lock::read_write::{KeyReadHold, KeyedReadWriteLock};

use crate::database::connection::read_pool::{DatabaseReadError, DatabaseReadPool, ReadLength};
use crate::database::statement::{StatementBindings, WriteStatement};
use crate::database::writer::WriteError;
use crate::database::writer::messages::WriteJobFailure;
use crate::events::log_service::{EventAppendError, SessionAppendRefusal};
use crate::events::session::insert::SessionEventInsertError;

/// The refusal while this computer can display a conversation but cannot change it.
pub const READ_ONLY: &str = "Session is read-only on this computer";

/// Only a source entering capture takes the exclusive hold. Entry points use a nonwaiting
/// shared hold, so a provider callback can never wait behind its own caller.
pub static SESSION_WRITES: LazyLock<KeyedReadWriteLock<SessionId>> =
    LazyLock::new(KeyedReadWriteLock::new);

static WRITABLE: LazyLock<String> =
    LazyLock::new(|| format!("SELECT 1 WHERE {}", writable_sql("?1")));

/// Use the transfer check in a larger admission query. Supply a bound parameter or column.
pub fn writable_sql(session: &str) -> String {
    format!(
        "NOT EXISTS (SELECT 1 FROM session_frozen AS frozen WHERE frozen.session_id = {session})"
    )
}

/// Whether transfers allow local writes, including the first event of a new session.
/// Fails if the ownership record cannot be read.
pub fn writable(connection: &Connection, session: SessionId) -> rusqlite::Result<bool> {
    connection
        .prepare_cached(&WRITABLE)?
        .exists([session.text().as_str()])
}

/// Refuse and roll back the entire transaction once the session is frozen.
pub fn writable_statement(session: SessionId) -> WriteStatement {
    WriteStatement {
        sql: WRITABLE.as_str().into(),
        bindings: StatementBindings::Positional(vec![session.to_string().into()]),
        expected_row_count: Some(1),
    }
}

/// Hold admission through an effect that can precede its event. Returns no hold if a
/// transfer has closed admission and fails if the durable decision cannot be read.
pub async fn admit<E>(
    pool: &DatabaseReadPool,
    session: SessionId,
) -> Result<Option<KeyReadHold<'static, SessionId>>, E>
where
    E: From<DatabaseReadError> + From<rusqlite::Error> + Send + 'static,
{
    let Some(hold) = SESSION_WRITES.try_read(session) else {
        return Ok(None);
    };
    Ok(writable_through::<E>(pool, session).await?.then_some(hold))
}

/// Check durable ownership under a session hold taken synchronously at dispatch.
/// Fails if the read pool or the ownership query fails.
pub async fn writable_through<E>(pool: &DatabaseReadPool, session: SessionId) -> Result<bool, E>
where
    E: From<DatabaseReadError> + From<rusqlite::Error> + Send + 'static,
{
    pool.read(ReadLength::Short, move |db| {
        writable(db, session).map_err(E::from)
    })
    .await
}

/// A forwarded session remains readable in an open window, but only its owner answers
/// a fresh address lookup. A temporary capture alone does not change the address.
pub fn local_owner_sql(session: &str) -> String {
    format!(
        "NOT EXISTS (SELECT 1 FROM session_owners AS owner
                     WHERE owner.session_id = {session} AND owner.machine_id IS NOT NULL)"
    )
}

/// Discover local sessions and outgoing moves that can still be handed back.
/// Pending moves stay frozen, so check [`writable`] before acting.
pub fn local_or_pending_move_sql(session: &str) -> String {
    format!(
        "({} OR EXISTS (
           SELECT 1 FROM session_owners o JOIN session_transfers t ON t.id = o.transfer_id
           WHERE o.session_id = {session} AND t.session_id = {session}
             AND t.revision = o.revision AND t.machine_id = o.machine_id
             AND t.incoming = 0 AND t.mode = 'move' AND t.phase = 'opening'
         ))",
        local_owner_sql(session),
    )
}

/// A retained prefix can be extended only if this computer previously moved it away.
/// Fails if the recorded owner cannot be read.
pub fn forwarded(connection: &Connection, session: SessionId) -> rusqlite::Result<bool> {
    let sql = format!("SELECT {}", local_owner_sql("?1"));
    let local: bool = connection.query_row(&sql, [session.text().as_str()], |row| row.get(0))?;
    Ok(!local)
}

impl From<WriteError> for EventAppendError {
    fn from(error: WriteError) -> Self {
        match error {
            WriteError::Failed(WriteJobFailure::EventRow(SessionEventInsertError::ReadOnly)) => {
                Self::SessionWriteRefused(SessionAppendRefusal::ReadOnly)
            }
            WriteError::Refused { .. }
            | WriteError::Failed(_)
            | WriteError::BatchFailed(_)
            | WriteError::TooLarge { .. }
            | WriteError::HistoryTooLarge
            | WriteError::Ended(_)
            | WriteError::ClosedWhileHeld
            | WriteError::ClosedAtDrainBound
            | WriteError::Closed => Self::Write(error),
        }
    }
}
