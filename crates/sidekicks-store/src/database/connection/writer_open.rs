//! The writer's connection: the daemon's database opened or created with the pragmas that make a
//! commit durable, and its schema created once on a file that has none.

use std::path::Path;
use std::time::{Duration, Instant};

use rusqlite::{Connection, ErrorCode, Transaction, TransactionBehavior};
use sidekicks_std::cleanup_failures::CleanupFailures;

use crate::database::connection::setup::{apply_connection_pragmas, prepare_or_close};
use crate::database::schema::{DatabaseSchema, SESSION_EVENTS_TABLE};

// How long an open waits for another connection's lock, as the busy wait and as the switch to
// WAL's own retries.
const BUSY_WAIT: Duration = Duration::from_secs(5);

// How long the switch to WAL waits between its retries.
const WAL_SWITCH_RETRY_WAIT: Duration = Duration::from_millis(10);

/// The optimize the writer runs at open and daily after: its mask has SQLite weigh every table,
/// not only those this connection's own statements planned, since the reads plan on the read
/// pool's connections, and analyze each under SQLite's temporary limit of 2000 rows, so no run
/// scans a whole table while the writer waits on it.
pub(crate) const OPTIMIZE_SQL: &str = "PRAGMA optimize = 0x10012";

// The event log marks an initialized store. Skip SQLite's own objects when checking for a schema.
const SCHEMA_PRESENCE_SQL: &str = "
    SELECT EXISTS (SELECT 1 FROM sqlite_schema WHERE type = 'table' AND name = ?1),
           EXISTS (SELECT 1 FROM sqlite_schema WHERE name NOT GLOB 'sqlite_*')";

/// The service's store's file name in its data folder.
pub const DAEMON_DATABASE_FILE_NAME: &str = "daemon.db";

/// The search index's folder name in the data folder, beside the store whose rows it indexes.
pub const SEARCH_INDEX_FOLDER_NAME: &str = "search-index";

/// Why the writer's database did not open.
#[derive(Debug, thiserror::Error)]
pub enum DatabaseOpenError {
    /// SQLite refused a step of the open.
    #[error("SQLite could not open or initialize the database")]
    Sqlite(#[from] rusqlite::Error),
    /// A durability pragma read back other than it was set, as a build flag can make it.
    #[error("the database's {pragma} reads back other than the writer set it")]
    PragmaNotTaken {
        /// The pragma.
        pragma: &'static str,
    },
    /// The file contains user schema objects but has no Sidekicks event log.
    #[error("the database contains schema objects but has no Sidekicks session event log")]
    UnrelatedSchema,
}

/// Opens the database at `database_path` for its one writer, creating the file and `schema` when
/// the user schema is empty. Refuses a nonempty schema with no session event log. A failed open
/// closes the connection and reports any close failure beside the original error.
pub fn open_database(
    database_path: &Path,
    schema: &DatabaseSchema,
) -> Result<Connection, CleanupFailures<DatabaseOpenError, rusqlite::Error>> {
    let connection = Connection::open(database_path).map_err(|open_failure| {
        CleanupFailures::new(open_failure.into(), Vec::new(), "opening the database")
    })?;
    prepare_or_close(connection, |connection| {
        connection.busy_timeout(BUSY_WAIT)?;
        apply_connection_pragmas(connection)?;
        // Check existing files before switching their journal mode.
        let initialized = has_schema(connection)?;
        apply_writer_pragmas(connection)?;
        if !initialized {
            create_schema_once(connection, schema)?;
        }
        // Once at open, as SQLite advises for a long-lived connection; the daily run is the
        // scheduler's.
        connection.execute_batch(OPTIMIZE_SQL)?;
        Ok(())
    })
}

// The writer's pragmas, set before schema creation since journal mode and foreign keys do not
// change inside a transaction. A commit syncs the log, and a checkpoint syncs with the drive's
// full flush on macOS, so a power loss cannot damage the file.
// Foreign keys hold at every write, and a deleted row is overwritten with zeros, so a purge leaves
// nothing readable. Each is read back, since SQLite keeps its mode when it cannot take one and a
// build flag can change a default.
fn apply_writer_pragmas(connection: &Connection) -> Result<(), DatabaseOpenError> {
    set_writer_pragmas(connection)?;
    read_writer_pragmas_back(connection)
}

// The switch to WAL upgrades the read transaction it opens into a write one, and SQLite never
// runs the busy handler on that upgrade, so two daemons opening one fresh file race it and the
// loser is told busy at once; it tries again until the busy wait is spent.
fn switch_to_wal(connection: &Connection) -> Result<(), DatabaseOpenError> {
    let started = Instant::now();
    loop {
        match connection.pragma_update(None, "journal_mode", "WAL") {
            Ok(()) => return Ok(()),
            Err(rusqlite::Error::SqliteFailure(failure, _))
                if failure.code == ErrorCode::DatabaseBusy && started.elapsed() < BUSY_WAIT =>
            {
                std::thread::sleep(WAL_SWITCH_RETRY_WAIT);
            }
            Err(error) => return Err(error.into()),
        }
    }
}

fn set_writer_pragmas(connection: &Connection) -> Result<(), DatabaseOpenError> {
    switch_to_wal(connection)?;
    connection.pragma_update(None, "synchronous", "FULL")?;
    connection.pragma_update(None, "checkpoint_fullfsync", "ON")?;
    connection.pragma_update(None, "foreign_keys", "ON")?;
    connection.pragma_update(None, "secure_delete", "ON")?;
    Ok(())
}

fn read_writer_pragmas_back(connection: &Connection) -> Result<(), DatabaseOpenError> {
    let journal_mode: String =
        connection.pragma_query_value(None, "journal_mode", |row| row.get(0))?;
    if journal_mode != "wal" {
        return Err(DatabaseOpenError::PragmaNotTaken {
            pragma: "journal_mode",
        });
    }
    for (pragma, expected) in [
        (
            "busy_timeout",
            i64::try_from(BUSY_WAIT.as_millis()).expect("the busy wait fits SQLite's integer"),
        ),
        ("synchronous", 2),
        ("checkpoint_fullfsync", 1),
        ("foreign_keys", 1),
        ("secure_delete", 1),
    ] {
        let value: i64 = connection.pragma_query_value(None, pragma, |row| row.get(0))?;
        if value != expected {
            return Err(DatabaseOpenError::PragmaNotTaken { pragma });
        }
    }
    Ok(())
}

// Creates the schema in one transaction, so the event log and the rest of the schema appear
// together. `BEGIN IMMEDIATE` locks out other writers before checking again, so only the first
// open creates it and only an empty user schema receives it.
fn create_schema_once(
    connection: &Connection,
    schema: &DatabaseSchema,
) -> Result<(), DatabaseOpenError> {
    let transaction = Transaction::new_unchecked(connection, TransactionBehavior::Immediate)?;
    if !has_schema(&transaction)? {
        transaction.execute_batch(schema.sql())?;
    }
    Ok(transaction.commit()?)
}

/// Distinguish a new database from the service's store. Reject unrelated user tables.
pub fn has_schema(connection: &Connection) -> Result<bool, DatabaseOpenError> {
    let (has_event_log, has_user_objects): (bool, bool) =
        connection.query_row(SCHEMA_PRESENCE_SQL, [SESSION_EVENTS_TABLE], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })?;
    if !has_event_log && has_user_objects {
        return Err(DatabaseOpenError::UnrelatedSchema);
    }
    Ok(has_event_log)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use rusqlite::Connection;
    use rusqlite::types::Value;

    use super::{DatabaseOpenError, open_database};
    use crate::database::schema::{
        DatabaseSchema, SESSION_EVENTS_TABLE, SchemaPart, SchemaParts, schema_parts,
    };

    fn store_schema() -> DatabaseSchema {
        schema_parts().into_schema()
    }

    fn table_names(connection: &Connection) -> BTreeSet<String> {
        connection
            .prepare("SELECT name FROM sqlite_master WHERE type = 'table'")
            .expect("the table list prepares")
            .query_map([], |row| row.get(0))
            .expect("the table list reads")
            .collect::<rusqlite::Result<_>>()
            .expect("each table name reads")
    }

    fn pragma_value(connection: &Connection, pragma: &str) -> Value {
        connection
            .pragma_query_value(None, pragma, |row| row.get(0))
            .expect("the pragma reads")
    }

    #[test]
    fn a_writer_opens_durable_and_reopens_without_changing_the_store() {
        let folder = tempfile::tempdir().expect("the test makes a temporary folder");
        let database_path = folder.path().join("daemon.db");
        let schema = store_schema();
        let connection = open_database(&database_path, &schema).expect("the fresh file opens");

        assert_eq!(
            pragma_value(&connection, "journal_mode"),
            Value::Text("wal".to_owned())
        );
        for (pragma, expected) in [
            ("synchronous", 2),
            ("checkpoint_fullfsync", 1),
            ("trusted_schema", 0),
            ("foreign_keys", 1),
            ("secure_delete", 1),
        ] {
            assert_eq!(
                pragma_value(&connection, pragma),
                Value::Integer(expected),
                "{pragma}"
            );
        }

        connection
            .execute(
                "INSERT INTO session_drafts (session_id, text, revision, updated_at)
                 VALUES ('session', 'half typed', 1, '2026-10-18T09:00:00.000Z')",
                [],
            )
            .expect("a row is written");
        drop(connection);

        let reformatted = SchemaParts::default()
            .with_part(SchemaPart::new("store", format!("\n{}", schema.sql())))
            .into_schema();
        let connection =
            open_database(&database_path, &reformatted).expect("the existing file opens again");

        let text: String = connection
            .query_row("SELECT text FROM session_drafts", [], |row| row.get(0))
            .expect("the row is kept");
        assert_eq!(text, "half typed");
    }

    // Creating the same table twice fails after its first creation, which must roll back. An
    // unrelated view added to the resulting empty file then blocks initialization.
    #[test]
    fn a_failed_schema_leaves_no_table_behind() {
        let folder = tempfile::tempdir().expect("the test makes a temporary folder");
        let database_path = folder.path().join("daemon.db");
        let schema = SchemaParts::default()
            .with_part(SchemaPart::new(
                "duplicate_table",
                "CREATE TABLE example (id TEXT); CREATE TABLE example (id TEXT);",
            ))
            .into_schema();

        let failure =
            open_database(&database_path, &schema).expect_err("the second creation fails");
        assert!(matches!(failure.original(), DatabaseOpenError::Sqlite(_)));

        let connection = Connection::open(&database_path).expect("the test opens the file");
        assert!(table_names(&connection).is_empty());
        connection
            .pragma_update(None, "journal_mode", "DELETE")
            .expect("the test resets the journal mode");
        connection
            .execute_batch("CREATE VIEW notes AS SELECT 'keep me' AS message")
            .expect("the unrelated view is created");
        let journal_mode = Value::Text("delete".to_owned());
        assert_eq!(pragma_value(&connection, "journal_mode"), journal_mode);
        drop(connection);

        let failure = open_database(&database_path, &store_schema())
            .expect_err("a file with a user schema is refused");
        assert!(matches!(
            failure.original(),
            DatabaseOpenError::UnrelatedSchema
        ));

        let connection = Connection::open(&database_path).expect("the file still opens");
        assert_eq!(pragma_value(&connection, "journal_mode"), journal_mode);
        assert!(table_names(&connection).is_empty());
        let message: String = connection
            .query_row("SELECT message FROM notes", [], |row| row.get(0))
            .expect("the view still reads");
        assert_eq!(message, "keep me");
    }

    /// Two daemons opening one fresh file at once both open it, over one schema. Mutations: open
    /// a deferred transaction, or drop the check inside it.
    #[test]
    fn two_opens_racing_on_a_fresh_file_both_succeed_over_one_schema() {
        let folder = tempfile::tempdir().expect("the test makes a temporary folder");
        let database_path = folder.path().join("daemon.db");
        let barrier = std::sync::Barrier::new(2);
        let schema = store_schema();

        let outcomes: Vec<_> = std::thread::scope(|scope| {
            let opens: Vec<_> = (0..2)
                .map(|_| {
                    scope.spawn(|| {
                        barrier.wait();
                        open_database(&database_path, &schema).map(drop)
                    })
                })
                .collect();
            opens
                .into_iter()
                .map(|open| open.join().expect("the opening thread ends"))
                .collect()
        });

        for outcome in outcomes {
            outcome.expect("each racing open succeeds");
        }
        let connection = Connection::open(&database_path).expect("the test opens the file");
        let event_logs: i64 = connection
            .query_row(
                "SELECT count(*) FROM sqlite_master WHERE name = ?1",
                [SESSION_EVENTS_TABLE],
                |row| row.get(0),
            )
            .expect("the schema reads");
        assert_eq!(event_logs, 1);
    }
}
