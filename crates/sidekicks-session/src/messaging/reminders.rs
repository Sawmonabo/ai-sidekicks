//! A session keeps its reminders through transfer and restart. The scheduler arms one timer
//! for the earliest reminder this computer can deliver.

use std::borrow::Cow;
use std::sync::{Arc, LazyLock};

use rusqlite::{Connection, OptionalExtension as _, Row, named_params};
use serde::{Deserialize, Serialize};
use sidekicks_contracts::run::queue::QueueItemId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_store::database::connection::read_pool::{DatabaseReadPool, ReadLength};
use sidekicks_store::database::statement::{StatementBindings, WriteStatement, text_binding};
use sidekicks_store::database::stored_column::text_column;
use sidekicks_store::database::writer::DatabaseWriter;
use sidekicks_store::events::session::ownership::writable_sql;

use crate::directory::lookups::write_while_session_exists;
use crate::messaging::SessionMessagingError;
use crate::messaging::paused_queue::has_message_key;

/// The earliest due, one page of scheduled reminders, and one note by ID.
pub const SESSION_REMINDER_STORE_STATEMENT_CAPACITY: usize = 3;

/// Clear a session's schedule on purge or before restoring its current owner's schedule.
pub const DELETE_SESSION_REMINDERS_SQL: &str =
    "DELETE FROM session_reminders WHERE session_id = @sessionId";

const INSERT_SQL: &str = "INSERT INTO session_reminders (id, session_id, note, set_at, due_at)
  VALUES (@id, @sessionId, @note, @setAt, @dueAt)";

static SELECT_EARLIEST_DUE_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT MIN(due_at) FROM session_reminders INDEXED BY idx_session_reminders_due
         WHERE {}",
        writable_sql("session_reminders.session_id")
    )
});

// Every stored instant has one fixed form, so text order is time order.
static SELECT_DUE_BY_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT due_at, id, session_id
         FROM session_reminders INDEXED BY idx_session_reminders_due
         WHERE (due_at, id) > (@afterTime, @afterId) AND due_at <= @at AND {}
         ORDER BY due_at, id LIMIT 64",
        writable_sql("session_reminders.session_id")
    )
});

static SELECT_REMINDER_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT id, session_id, note, set_at, due_at FROM session_reminders
         WHERE id = @id AND session_id = @sessionId AND due_at = @dueAt AND {}",
        writable_sql("@sessionId")
    )
});

static DELETE_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "DELETE FROM session_reminders WHERE id = @id AND {}",
        writable_sql("session_reminders.session_id")
    )
});

/// Identifies one reminder.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct SessionReminderId(QueueItemId);

impl SessionReminderId {
    /// Reuse the reminder id when delivery is retried after a restart.
    pub fn message_id(self) -> QueueItemId {
        self.0
    }

    fn mint() -> Self {
        Self(mint_uuid_v7().try_into().expect("a minted reminder UUID"))
    }

    fn from_column(row: &Row<'_>, index: usize) -> rusqlite::Result<Self> {
        text_column(row, index, |text| QueueItemId::new(&text)).map(Self)
    }
}

/// One scheduling index entry. The time and ID resume a scan after removal.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DueReminder {
    due_at: WireInstant,
    id: SessionReminderId,
    /// Hold this session's admission while reading and delivering the note.
    pub session_id: SessionId,
}

/// One reminder a session set.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SessionReminder {
    /// The reminder.
    pub id: SessionReminderId,
    /// The session it wakes.
    pub session_id: SessionId,
    /// The session's own words for what to do when it wakes.
    pub note: FreeFormText<{ usize::MAX }>,
    /// When the session set it.
    pub set_at: WireInstant,
    /// When it is due.
    pub due_at: WireInstant,
}

impl SessionReminder {
    /// Schedule the original note and delivery key in the caller's transaction.
    pub(crate) fn insert(&self) -> WriteStatement {
        WriteStatement {
            sql: Cow::Borrowed(INSERT_SQL),
            bindings: StatementBindings::Named(vec![
                text_binding("@id", self.id.message_id().text().as_str()),
                text_binding("@sessionId", self.session_id.text().as_str()),
                text_binding("@note", self.note.as_str()),
                text_binding("@setAt", self.set_at.as_str()),
                text_binding("@dueAt", self.due_at.as_str()),
            ]),
            expected_row_count: Some(1),
        }
    }
}

/// Visit the frozen owner's pending notes in stable order. Propagates read and visitor failures.
pub(crate) fn visit_pending<E: From<rusqlite::Error>>(
    reader: &Connection,
    session: SessionId,
    mut visit: impl FnMut(SessionReminder) -> Result<(), E>,
) -> Result<(), E> {
    let mut query = reader.prepare(
        "SELECT id, session_id, note, set_at, due_at FROM session_reminders
         WHERE session_id = ? ORDER BY rowid",
    )?;
    for entry in query.query_map([session.text().as_str()], reminder_of_row)? {
        let reminder = entry?;
        // A crash can leave the timer row after the message was durably accepted.
        if !has_message_key(reader, session, reminder.id.message_id().text().as_str())? {
            visit(reminder)?;
        }
    }
    Ok(())
}

/// Reads the reminders through the daemon's read pool and writes them through its writer.
pub struct SessionReminderStore {
    pool: Arc<DatabaseReadPool>,
    writer: Arc<DatabaseWriter>,
}

impl SessionReminderStore {
    /// The store reading through `pool` and writing through `writer`.
    pub fn new(pool: Arc<DatabaseReadPool>, writer: Arc<DatabaseWriter>) -> Self {
        Self { pool, writer }
    }

    /// Keeps `session_id`'s reminder `note`, set now and due at `due_at`, and answers it. Fails
    /// with [`SessionMessagingError::InstantOutOfRange`] for a due time before the year 0000, and
    /// with [`SessionMessagingError::Write`]: `session.notFound` for a session this daemon holds
    /// no row for, or the write not kept.
    pub async fn set(
        &self,
        session_id: &SessionId,
        note: FreeFormText<{ usize::MAX }>,
        due_at: jiff::Timestamp,
    ) -> Result<SessionReminder, SessionMessagingError> {
        let reminder = SessionReminder {
            id: SessionReminderId::mint(),
            session_id: *session_id,
            note,
            set_at: WireInstant::now(),
            due_at: stored_instant(due_at)?,
        };
        write_while_session_exists(&self.writer, session_id, reminder.insert()).await?;
        Ok(reminder)
    }

    /// When the earliest writable session's reminder is due, or `None` if all are frozen
    /// or absent. Fails with [`SessionMessagingError::Database`]
    /// or [`SessionMessagingError::Pool`] when the read does.
    pub async fn earliest_due(&self) -> Result<Option<WireInstant>, SessionMessagingError> {
        self.pool
            .read(ReadLength::Short, |connection| {
                connection
                    .prepare_cached(&SELECT_EARLIEST_DUE_SQL)?
                    .query_row([], |row| {
                        let due: Option<String> = row.get(0)?;
                        due.map(|due| {
                            WireInstant::try_from(due).map_err(|error| {
                                rusqlite::Error::FromSqlConversionFailure(
                                    0,
                                    rusqlite::types::Type::Text,
                                    Box::new(error),
                                )
                            })
                        })
                        .transpose()
                    })
                    .map_err(SessionMessagingError::from)
            })
            .await
    }

    /// Reads writable sessions' next page through `at` in time and ID order without loading
    /// notes. Fails for an out-of-range instant or as [`Self::earliest_due`] does.
    pub async fn due_by(
        &self,
        at: jiff::Timestamp,
        after: Option<DueReminder>,
    ) -> Result<Vec<DueReminder>, SessionMessagingError> {
        let at = stored_instant(at)?;
        self.pool
            .read(ReadLength::Short, move |connection| {
                let (time, id) = after.as_ref().map_or_else(
                    || ("", String::new()),
                    |key| (key.due_at.as_str(), key.id.message_id().to_string()),
                );
                connection
                    .prepare_cached(&SELECT_DUE_BY_SQL)?
                    .query_map(
                        named_params! { "@at": at.as_str(), "@afterTime": time, "@afterId": id },
                        |row| {
                            Ok(DueReminder {
                                due_at: text_column(row, 0, WireInstant::try_from)?,
                                id: SessionReminderId::from_column(row, 1)?,
                                session_id: text_column(row, 2, |id| SessionId::new(&id))?,
                            })
                        },
                    )?
                    .collect::<rusqlite::Result<Vec<_>>>()
                    .map_err(SessionMessagingError::from)
            })
            .await
    }

    /// Loads one note under the delivery hold, or `None` if ownership or the schedule
    /// changed since the page read. Fails as [`Self::earliest_due`] does.
    pub async fn read(
        &self,
        key: DueReminder,
    ) -> Result<Option<SessionReminder>, SessionMessagingError> {
        self.pool
            .read(ReadLength::Short, move |connection| {
                connection
                    .prepare_cached(&SELECT_REMINDER_SQL)?
                    .query_row(
                        named_params! {
                            "@id": key.id.message_id().text().as_str(),
                            "@sessionId": key.session_id.text().as_str(),
                            "@dueAt": key.due_at.as_str(),
                        },
                        reminder_of_row,
                    )
                    .optional()
                    .map_err(SessionMessagingError::from)
            })
            .await
    }

    /// Removes a fired reminder if still locally writable and reports removal. Fails with
    /// [`SessionMessagingError::Write`] when the write is not kept.
    pub async fn remove(&self, id: SessionReminderId) -> Result<bool, SessionMessagingError> {
        let mut results = self
            .writer
            .write(vec![WriteStatement {
                sql: Cow::Borrowed(&DELETE_SQL),
                bindings: StatementBindings::Named(vec![text_binding(
                    "@id",
                    id.message_id().text().as_str(),
                )]),
                expected_row_count: None,
            }])
            .await?;
        Ok(results
            .pop()
            .expect("a committed write answers for its one statement")
            .row_count
            == 1)
    }
}

// `timestamp` in the one stored form, which keeps text order equal to time order.
fn stored_instant(timestamp: jiff::Timestamp) -> Result<WireInstant, SessionMessagingError> {
    WireInstant::from_timestamp(timestamp).ok_or(SessionMessagingError::InstantOutOfRange)
}

fn reminder_of_row(row: &Row<'_>) -> rusqlite::Result<SessionReminder> {
    Ok(SessionReminder {
        id: SessionReminderId::from_column(row, 0)?,
        session_id: text_column(row, 1, |text| SessionId::new(&text))?,
        note: text_column(row, 2, FreeFormText::new)?,
        set_at: text_column(row, 3, WireInstant::try_from)?,
        due_at: text_column(row, 4, WireInstant::try_from)?,
    })
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use jiff::{SignedDuration, Timestamp};
    use sidekicks_contracts::wire::text::FreeFormText;
    use sidekicks_store::database::connection::read_pool::DatabaseReadPool;
    use sidekicks_store::database::schema::session_directory::insert_session_row;
    use sidekicks_store::database::writer::test_file::{TestDatabase, test_session_id};
    use sidekicks_store::database::writer::{DatabaseWriter, DatabaseWriterOptions};

    use super::{SESSION_REMINDER_STORE_STATEMENT_CAPACITY, SessionReminderStore};
    use crate::messaging::schema::schema_parts;

    async fn open_store(database: &TestDatabase) -> (SessionReminderStore, Arc<DatabaseWriter>) {
        let writer = Arc::new(
            DatabaseWriter::open(database.opener(), DatabaseWriterOptions::default())
                .await
                .expect("the writer opens its database"),
        );
        let store = SessionReminderStore::new(
            Arc::new(DatabaseReadPool::new(
                database.path(),
                SESSION_REMINDER_STORE_STATEMENT_CAPACITY,
            )),
            Arc::clone(&writer),
        );
        (store, writer)
    }

    fn note(text: &str) -> FreeFormText<{ usize::MAX }> {
        FreeFormText::new(text.to_owned()).expect("a test note")
    }

    // Killed by dropping `set_at` (the reopened row would not name when it was set), by a due
    // bound that excludes its instant (the read at T2 would miss the reminder due at T2), by one
    // that reads a millisecond early, and by an earliest due taken per session (the session whose
    // reminder was set first, due later, would arm the timer).
    #[tokio::test]
    async fn a_reminder_keeps_both_times_across_a_reopen_and_is_due_from_its_instant() {
        let database = TestDatabase::new(schema_parts());
        let (store, writer) = open_store(&database).await;
        let (later_session, session) = (test_session_id(), test_session_id());
        for session_id in [&later_session, &session] {
            insert_session_row(&database.reader(), session_id.text().as_str(), None, None);
        }
        let due: Timestamp = "2030-01-01T10:00:00.000Z".parse().expect("a test instant");
        store
            .set(
                &later_session,
                note("later"),
                due + SignedDuration::from_mins(1),
            )
            .await
            .expect("the later reminder is kept");
        let set = store
            .set(&session, note("check CI"), due)
            .await
            .expect("the reminder is kept");
        writer
            .close(None)
            .await
            .expect("the writer closes with every write committed");

        let (reopened, _writer) = open_store(&database).await;
        let at_due = reopened.due_by(due, None).await.expect("the due read runs");
        assert_eq!(
            at_due,
            vec![super::DueReminder {
                due_at: set.due_at.clone(),
                id: set.id,
                session_id: session,
            }]
        );
        let kept = reopened
            .read(at_due[0].clone())
            .await
            .expect("the reminder reads")
            .expect("the reminder was kept");
        assert_eq!(kept, set);
        assert_ne!(kept.set_at, kept.due_at);
        assert_eq!(
            reopened.earliest_due().await.expect("the earliest reads"),
            Some(set.due_at)
        );

        let before = reopened
            .due_by(due - SignedDuration::from_millis(1), None)
            .await
            .expect("the due read runs");
        assert_eq!(before, Vec::new());
    }
}
