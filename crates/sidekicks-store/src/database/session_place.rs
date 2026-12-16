//! Which filesystem and provider process own a session, even without an open workspace.

use rusqlite::{Connection, OptionalExtension as _, named_params};
use sidekicks_contracts::place::Place;
use sidekicks_contracts::session::id::SessionId;

use super::stored_column::place_column;

// The place the session the `@sessionId` parameter names runs in.
const SESSION_PLACE_SQL: &str = "SELECT place FROM sessions WHERE id = @sessionId";

/// Where the session runs, read on `reader`: `None` on macOS and Linux, and for a session with no
/// directory row. Fails when SQLite refuses the read or the stored place reads as no place.
pub fn read_session_place(
    reader: &Connection,
    session_id: &SessionId,
) -> rusqlite::Result<Option<Place>> {
    Ok(reader
        .prepare_cached(SESSION_PLACE_SQL)?
        .query_row(
            named_params! { "@sessionId": session_id.text().as_str() },
            |row| place_column(row, 0),
        )
        .optional()?
        .flatten())
}
