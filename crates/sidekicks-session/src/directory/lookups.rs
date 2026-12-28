//! The lookups the session verbs and the sessions list share: whether a session has a directory
//! row, whether its create never finished, where it runs, the states of a session that has ended,
//! closed or being purged, and a write kept only while its session has a row.

use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;

use rusqlite::{Connection, named_params};
use sidekicks_contracts::event::registry::SessionEventType;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::methods::{
    SessionShape, SessionState, UNTITLED_CHAT_NAME, UNTITLED_PROJECT_NAME,
};
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_ipc::not_found::session::session_not_found;
use sidekicks_ipc::registry::HandlerError;
pub use sidekicks_store::database::schema::session_directory::{
    session_exists, session_exists_statement,
};
pub use sidekicks_store::database::session_place::read_session_place;
use sidekicks_store::database::sql_list::sql_list_of;
use sidekicks_store::database::statement::{StatementResult, WriteStatement, json_list_value};
use sidekicks_store::database::stored_column::{closed_word, text_column};
use sidekicks_store::database::writer::{CommitHook, DatabaseWriter, WriteError};
use sidekicks_store::events::log_service::SessionAppendRefusal;
use sidekicks_store::events::session::ownership::writable_statement;
use sidekicks_workspace::project::records::session_project_sql;

/// Composer sends and directory reads use the stored first message, including attachment previews.
pub static DISPLAY_TITLE: LazyLock<String> = LazyLock::new(|| {
    format!(
        "coalesce(name, first_message_preview, CASE WHEN shape = '{}' THEN '{UNTITLED_CHAT_NAME}'
                  ELSE '{UNTITLED_PROJECT_NAME}' END)",
        <&str>::from(SessionShape::Chat)
    )
});

/// Distinguish title collisions against the same snapshot that selected the target.
pub struct SessionLabels<'a>(HashMap<&'a str, Option<&'a str>>);

impl<'a> FromIterator<(&'a str, &'a str)> for SessionLabels<'a> {
    fn from_iter<T: IntoIterator<Item = (&'a str, &'a str)>>(entries: T) -> Self {
        let mut titles = HashMap::new();
        for (id, title) in entries {
            let only = titles.entry(title).or_insert(Some(id));
            if *only != Some(id) {
                *only = None;
            }
        }
        Self(titles)
    }
}

impl SessionLabels<'_> {
    /// A newly created session or offline destination may not be in the original listing.
    pub fn label(&self, target: (&str, &str)) -> String {
        self.label_with_id(target, target.0)
    }

    /// A peer may have a different address for the same identity.
    pub fn label_with_id(&self, (id, title): (&str, &str), display_id: &str) -> String {
        if self.0.get(title).is_some_and(|only| *only != Some(id)) {
            format!("{title} · {display_id}")
        } else {
            title.to_owned()
        }
    }
}

/// The list hides provisional workflow chats. A project must still be attached.
pub(super) fn listed_session(
    shape: SessionShape,
    has_project: bool,
    workflow: bool,
    unfinished: bool,
) -> bool {
    match shape {
        SessionShape::Chat => !(workflow && unfinished),
        SessionShape::Project => has_project,
    }
}

/// Read just the hosted senders and sessions that could disambiguate their titles,
/// under the same visibility rules as the live directory. Keep snapshots when a
/// sender is gone. Fails when the directory cannot be read.
pub(crate) fn listed_titles(
    reader: &Connection,
    senders: &HashSet<&str>,
    snapshots: &HashSet<&str>,
) -> rusqlite::Result<HashMap<String, String>> {
    static READ: LazyLock<String> = LazyLock::new(|| {
        format!(
            "SELECT s.id, {title}, s.shape, {project} IS NOT NULL,
                s.workflow_definition_id IS NOT NULL, {unfinished}
           FROM sessions AS s
          WHERE {title} IN (
            SELECT {title} FROM sessions WHERE id IN (SELECT value FROM json_each(?1))
            UNION SELECT value FROM json_each(?2))",
            title = *DISPLAY_TITLE,
            project = session_project_sql("s.id"),
            unfinished = unfinished_create_sql("s.id", "s.state"),
        )
    });
    if senders.is_empty() {
        return Ok(HashMap::new());
    }
    let mut statement = reader.prepare_cached(&READ)?;
    let mut rows = statement.query([json_list_value(senders), json_list_value(snapshots)])?;
    let mut titles = HashMap::new();
    while let Some(row) = rows.next()? {
        if listed_session(
            text_column(row, 2, closed_word)?,
            row.get(3)?,
            row.get(4)?,
            row.get(5)?,
        ) {
            titles.insert(row.get(0)?, row.get(1)?);
        }
    }
    Ok(titles)
}

/// The states of a session that has ended, closed or being purged, as a SQL list of quoted words
/// for a `state IN (…)` condition: such a session takes no message, ask or rule.
pub static ENDED_SESSION_STATES_SQL: LazyLock<String> = LazyLock::new(|| {
    sql_list_of([SessionState::Closed, SessionState::PurgeRequested].map(<&'static str>::from))
});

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

/// Index in a writer refusal for the first change after the existence and ownership guards.
pub const SESSION_CHANGE_STATEMENT_INDEX: usize = 2;

/// Writes one change while the session exists and is writable. Fails as [`write_session_changes`].
pub async fn write_while_session_exists(
    writer: &DatabaseWriter,
    session_id: &SessionId,
    change: WriteStatement,
) -> Result<StatementResult, SessionWriteError> {
    Ok(write_session_changes(writer, session_id, [change], None)
        .await?
        .pop()
        .expect("one result for the single change"))
}

/// Commits the changes together and returns only their results. The optional hook runs on
/// commit even after the caller disconnects. A missing or frozen session returns a refusal.
/// Other write errors retain the guard offset [`SESSION_CHANGE_STATEMENT_INDEX`].
pub async fn write_session_changes(
    writer: &DatabaseWriter,
    session_id: &SessionId,
    changes: impl IntoIterator<Item = WriteStatement>,
    on_commit: Option<CommitHook>,
) -> Result<Vec<StatementResult>, SessionWriteError> {
    let statements = [
        session_exists_statement(session_id),
        writable_statement(*session_id),
    ]
    .into_iter()
    .chain(changes)
    .collect();
    let result = match on_commit {
        Some(hook) => writer.write_then(statements, hook).await,
        None => writer.write(statements).await,
    };
    match result {
        Ok(mut results) => {
            results.drain(..SESSION_CHANGE_STATEMENT_INDEX);
            Ok(results)
        }
        Err(WriteError::Refused {
            statement_index: 0, ..
        }) => Err(session_not_found(session_id).into()),
        Err(WriteError::Refused {
            statement_index: 1, ..
        }) => Err(SessionWriteError::Refused(
            SessionAppendRefusal::ReadOnly.into(),
        )),
        Err(error) => Err(error.into()),
    }
}
