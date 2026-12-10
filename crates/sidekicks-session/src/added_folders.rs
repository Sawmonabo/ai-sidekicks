//! The folders outside a session's worktree that the person's own provider settings let it write,
//! a column of its `sessions` row: each list its driver reports is stored in the write of its
//! `session.addedFolders.changed`.

use std::borrow::Cow;

use sidekicks_contracts::session::controls::events::SessionAddedFolder;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_store::database::statement::{StatementBindings, WriteStatement, text_binding};

const STORE_ADDED_FOLDERS_SQL: &str =
    "UPDATE sessions SET added_folders = @addedFolders WHERE id = @sessionId";

/// The statement storing `added_folders` as the session's list, committed in its event's own
/// write; the write refuses a session with no row.
pub(crate) fn added_folders_change_statement(
    session_id: &SessionId,
    added_folders: &[SessionAddedFolder],
) -> WriteStatement {
    let stored = serde_json::to_string(added_folders).expect("a wire list serializes");
    WriteStatement {
        sql: Cow::Borrowed(STORE_ADDED_FOLDERS_SQL),
        bindings: StatementBindings::Named(vec![
            text_binding("@sessionId", session_id.text().as_str()),
            text_binding("@addedFolders", &stored),
        ]),
        expected_row_count: Some(1),
    }
}
