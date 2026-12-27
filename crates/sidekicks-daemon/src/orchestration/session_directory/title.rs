//! The title in the hosted session list is independent of how a tool addresses the session.

use std::sync::LazyLock;

use sidekicks_contracts::session::methods::{
    SessionShape, UNTITLED_CHAT_NAME, UNTITLED_PROJECT_NAME,
};

use super::SessionDirectoryEntry;

/// Composer sends and directory reads use the stored first message, including attachment previews.
pub(crate) static DISPLAY_TITLE: LazyLock<String> = LazyLock::new(|| {
    format!(
        "coalesce(name, first_message_preview, CASE WHEN shape = '{}' THEN '{UNTITLED_CHAT_NAME}'
                  ELSE '{UNTITLED_PROJECT_NAME}' END)",
        <&str>::from(SessionShape::Chat)
    )
});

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
