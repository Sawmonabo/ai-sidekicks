//! A chat's own switch-offs of the person's tool servers: one row per server the person switched
//! off in the chat, deleted when they switch it back on and by the session's purge, which each
//! start of the chat's process sends again. The row is the daemon's own record, written by the
//! click, never a projection of the event log.

use std::borrow::Cow;

use rusqlite::named_params;
use sidekicks_contracts::mcp::server::McpServerName;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_store::database::connection::read_pool::{
    DatabaseReadError, DatabaseReadPool, ReadLength,
};
use sidekicks_store::database::schema::{SchemaPart, SchemaParts};
use sidekicks_store::database::statement::{StatementBindings, WriteStatement, text_binding};
use sidekicks_store::database::writer::{DatabaseWriter, WriteError};

/// The store's own list and the chats' switch-offs part.
pub fn schema_parts() -> SchemaParts {
    sidekicks_store::database::schema::schema_parts().with_part(SchemaPart::new(
        "session_tool_server_switch_offs",
        SWITCH_OFFS_SQL,
    ))
}

// No row refers to `sessions`: the purge deletes a session's rows before its directory row.
const SWITCH_OFFS_SQL: &str = "
-- One row per tool server the person switched off in a chat, by the name its provider reports.
CREATE TABLE session_tool_server_switch_offs (
  session_id   TEXT NOT NULL,
  server_name  TEXT NOT NULL,
  PRIMARY KEY (session_id, server_name)
) STRICT, WITHOUT ROWID;
";

const SELECT_SWITCH_OFFS_SQL: &str = "
  SELECT server_name FROM session_tool_server_switch_offs WHERE session_id = @sessionId
   ORDER BY server_name";

const INSERT_SWITCH_OFF_SQL: &str = "
  INSERT OR IGNORE INTO session_tool_server_switch_offs (session_id, server_name)
  VALUES (@sessionId, @serverName)";

const DELETE_SWITCH_OFF_SQL: &str = "
  DELETE FROM session_tool_server_switch_offs
   WHERE session_id = @sessionId AND server_name = @serverName";

/// Why a chat's switch-offs could not be read.
#[derive(Debug, thiserror::Error)]
pub enum SessionSwitchOffsReadError {
    /// The pool could not run the read.
    #[error(transparent)]
    Pool(#[from] DatabaseReadError),
    /// The read failed, or a stored name is no server name.
    #[error("a chat's tool server switch-offs could not be read")]
    Database(#[from] rusqlite::Error),
}

/// The servers `session_id` switched off itself, read through `pool`; none for a session that
/// switched none off. Fails as the pool or SQLite fails.
pub async fn read_session_switch_offs(
    pool: &DatabaseReadPool,
    session_id: SessionId,
) -> Result<Vec<McpServerName>, SessionSwitchOffsReadError> {
    pool.read(ReadLength::Short, move |reader| {
        let names = reader
            .prepare_cached(SELECT_SWITCH_OFFS_SQL)?
            .query_map(
                named_params! { "@sessionId": session_id.text().as_str() },
                |row| {
                    McpServerName::new(row.get::<_, String>(0)?).map_err(|error| {
                        rusqlite::Error::FromSqlConversionFailure(
                            0,
                            rusqlite::types::Type::Text,
                            error.into(),
                        )
                    })
                },
            )?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(names)
    })
    .await
}

/// Give the fork its own switch-offs as of its birth, including a nested fork.
pub(crate) fn inherit_switch_offs(parent: SessionId, fork: SessionId) -> WriteStatement {
    WriteStatement {
        sql: Cow::Borrowed(
            "INSERT INTO session_tool_server_switch_offs (session_id, server_name)
             SELECT @fork, server_name FROM session_tool_server_switch_offs
              WHERE session_id = @parent",
        ),
        bindings: StatementBindings::Named(vec![
            text_binding("@parent", parent.text().as_str()),
            text_binding("@fork", fork.text().as_str()),
        ]),
        expected_row_count: None,
    }
}

/// Keeps `server_name` switched off in `session_id` where `enabled` is false, and drops the row
/// where it is true, through `writer`. Fails as the write fails.
pub async fn keep_session_switch(
    writer: &DatabaseWriter,
    session_id: SessionId,
    server_name: &McpServerName,
    enabled: bool,
) -> Result<(), WriteError> {
    let sql = if enabled {
        DELETE_SWITCH_OFF_SQL
    } else {
        INSERT_SWITCH_OFF_SQL
    };
    writer
        .write(vec![WriteStatement {
            sql: Cow::Borrowed(sql),
            bindings: StatementBindings::Named(vec![
                text_binding("@sessionId", session_id.text().as_str()),
                text_binding("@serverName", server_name.as_str()),
            ]),
            expected_row_count: None,
        }])
        .await?;
    Ok(())
}
