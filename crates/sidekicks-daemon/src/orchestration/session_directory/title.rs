//! The title in the hosted session list is independent of how a tool addresses the session.

use sidekicks_contracts::session::methods::UNTITLED_PROJECT_NAME;

use super::SessionDirectoryEntry;

impl SessionDirectoryEntry {
    /// An unnamed hosted row keeps its preview even if a live terminal supplies a
    /// routing alias. Terminal-only entries may lack both fields.
    pub(crate) fn label(&self) -> &str {
        self.preview
            .as_deref()
            .or(self.name.as_deref())
            .unwrap_or(UNTITLED_PROJECT_NAME)
    }
}
