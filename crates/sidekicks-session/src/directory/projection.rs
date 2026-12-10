//! The session directory row as a projection of the log, which a rebuild replaces: the row's
//! event-derived columns are folded from the session's events and written over the row, or into a
//! new one where the row was lost. The row is never deleted, so the columns services write, its
//! group among them, outlive the rebuild, and the search index keeps the rows it holds by the row's
//! rowid. Each committed page of the rebuild tells the readings whether the row now reads open, so
//! a session a rebuild opens or ends is held or let go as a create or a close would.

use std::sync::Arc;

use sidekicks_contracts::event::envelope::EventEnvelope;
use sidekicks_contracts::event::registry::SessionEventType;
use sidekicks_contracts::event::session::SessionEvent;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_std::error_description::describe_error;
use sidekicks_store::database::statement::WriteStatement;
use sidekicks_store::events::projection::{
    ProjectionContradiction, SessionProjection, SessionProjectionFold,
};

use crate::directory::row::{
    DirectoryEvent, directory_row_statement, fold_directory_row, open_directory_row,
};
use crate::readings::OpenSessions;
use crate::records::SessionDirectoryRow;

/// The `sessions` row as a rebuild replaces it, told to `open_sessions` as each page commits.
/// Almost every event moves the row's last activity, so the fold reads every registered event
/// type.
pub struct SessionDirectoryProjection {
    /// The sessions the readings hold, which follow each rebuilt row's state.
    pub open_sessions: Arc<OpenSessions>,
}

impl SessionProjection for SessionDirectoryProjection {
    fn name(&self) -> &'static str {
        "sessions"
    }

    fn event_types(&self) -> &[SessionEventType] {
        SessionEventType::ALL
    }

    // The row is written over, never deleted, so the rebuild clears nothing.
    fn clear_statements(&self, _session_id: &SessionId) -> Vec<WriteStatement> {
        Vec::new()
    }

    fn fold(&self, session_id: &SessionId) -> Box<dyn SessionProjectionFold> {
        Box::new(DirectoryFold {
            session_id: *session_id,
            row: None,
            open_sessions: Arc::clone(&self.open_sessions),
        })
    }
}

// The row as folded so far, `None` until the log's `session.created`, and the readings' sessions
// told what it reads as once written.
struct DirectoryFold {
    session_id: SessionId,
    row: Option<SessionDirectoryRow>,
    open_sessions: Arc<OpenSessions>,
}

impl SessionProjectionFold for DirectoryFold {
    // The log opens at `session.created` and names it once; a later event writes the row only
    // when it changed a column.
    fn apply(
        &mut self,
        envelope: &EventEnvelope,
        _event: &SessionEvent,
        statements: &mut Vec<WriteStatement>,
    ) -> Result<(), ProjectionContradiction> {
        let event = DirectoryEvent::from(envelope);
        let next = match &self.row {
            None => open_directory_row(&event),
            Some(row) => fold_directory_row(row, &event),
        }
        .map_err(|error| ProjectionContradiction(describe_error(&error)))?;
        if self.row.as_ref() == Some(&next) {
            return Ok(());
        }
        statements.push(directory_row_statement(&next));
        self.row = Some(next);
        Ok(())
    }

    fn committed(&self) {
        if let Some(row) = &self.row {
            self.open_sessions
                .follow_rebuilt_row(self.session_id, row.state);
        }
    }
}
