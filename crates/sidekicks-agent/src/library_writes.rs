//! The host journals a library's file disposition before publication and commits it
//! with the corresponding records. Each library reads only its own typed operations.

use rusqlite::types::Value;
use serde::{Serialize, de::DeserializeOwned};
use sidekicks_contracts::place::WslPlace;
use sidekicks_ipc::registry::HandlerError;
use sidekicks_store::database::connection::read_pool::{DatabaseReadPool, ReadLength};
use sidekicks_store::database::statement::{StatementBindings, WriteStatement};
use sidekicks_store::database::stored_column::text_column;
use sidekicks_store::database::writer::DatabaseWriter;

/// A single-row statement that cannot silently miss its record.
pub(crate) fn statement(sql: &'static str, values: Vec<Value>) -> WriteStatement {
    WriteStatement {
        sql: sql.into(),
        bindings: StatementBindings::Positional(values),
        expected_row_count: Some(1),
    }
}

/// A file operation whose durable journal records how to recover after a restart.
pub(crate) trait Operation: Serialize + DeserializeOwned + Send + 'static {
    /// The library that owns these journal rows.
    const KIND: &'static str;

    /// Read each operation id, journal and commit flag for this disk.
    /// Fail if the database or a saved journal cannot be read.
    async fn pending(
        pool: &DatabaseReadPool,
        place: Option<&WslPlace>,
    ) -> Result<Vec<(String, Self, bool)>, HandlerError> {
        let distro = place.map(|p| p.distro.as_str().to_owned());
        pool.read(ReadLength::Short, move |connection| {
            let mut read = connection.prepare_cached(
                "SELECT id, operation, committed FROM library_writes
                 WHERE kind = ?1 AND place IS ?2",
            )?;
            let rows = read
                .query_map(rusqlite::params![Self::KIND, distro], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        text_column(row, 1, |text| serde_json::from_str::<Self>(&text))?,
                        row.get::<_, bool>(2)?,
                    ))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok::<_, Box<dyn std::error::Error + Send + Sync>>(rows)
        })
        .await
        .map_err(HandlerError::Internal)
    }

    /// Reserve this id before changing files. Fail if encoding or insertion fails.
    async fn prepare(
        &self,
        writer: &DatabaseWriter,
        id: &str,
        place: Option<&WslPlace>,
    ) -> Result<(), HandlerError> {
        let data =
            serde_json::to_string(self).map_err(|error| HandlerError::Internal(error.into()))?;
        writer
            .write(vec![statement(
                "INSERT INTO library_writes(id,kind,operation,place) VALUES (?,?,?,?)",
                vec![
                    id.to_owned().into(),
                    Self::KIND.to_owned().into(),
                    data.into(),
                    place.map(|p| p.distro.as_str().to_owned()).into(),
                ],
            )])
            .await
            .map_err(|error| HandlerError::Internal(error.into()))?;
        Ok(())
    }

    /// Replace only this exact outstanding reservation. A late guest check
    /// cannot reopen an operation that the host already settled.
    async fn advance(
        &self,
        writer: &DatabaseWriter,
        id: &str,
        next: &Self,
    ) -> Result<(), HandlerError> {
        let encode = |operation: &Self| {
            serde_json::to_string(operation).map_err(|error| HandlerError::Internal(error.into()))
        };
        writer.write(vec![statement(
            "UPDATE library_writes SET operation=? WHERE kind=? AND id=? AND committed=0 AND operation=?",
            vec![encode(next)?.into(), Self::KIND.to_owned().into(), id.to_owned().into(), encode(self)?.into()],
        )]).await.map_err(|error| HandlerError::Internal(error.into()))?;
        Ok(())
    }

    /// Mark this operation committed in the transaction that writes its library record.
    fn commit(id: &str) -> WriteStatement {
        statement(
            "UPDATE library_writes SET committed=1 WHERE kind=? AND id=?",
            vec![Self::KIND.to_owned().into(), id.to_owned().into()],
        )
    }

    /// Remove an operation that no longer needs recovery.
    fn forget(id: &str) -> WriteStatement {
        statement(
            "DELETE FROM library_writes WHERE kind=? AND id=?",
            vec![Self::KIND.to_owned().into(), id.to_owned().into()],
        )
    }
}
