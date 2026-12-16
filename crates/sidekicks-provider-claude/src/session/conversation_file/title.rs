//! The title Claude Code keeps for a conversation, read from its file.

use std::io;
use std::ops::ControlFlow;
use std::path::Path;

use super::{ConversationEntry, read_entries};

// The type of the entry Claude Code writes each time a conversation is titled.
const CUSTOM_TITLE_ENTRY_TYPE: &str = "custom-title";

impl ConversationEntry {
    /// The provider's latest title, including a cleared name.
    pub(super) fn take_title(&mut self) -> Option<String> {
        if self.entry_type.as_deref() == Some(CUSTOM_TITLE_ENTRY_TYPE) {
            return self.custom_title.take();
        }
        None
    }
}

/// Reads the newest custom title, empty if unset. When a fork requires a message, returns
/// `None` if it disappeared while waiting for the SDK. Fails on an open or read error.
pub(crate) async fn read_claude_title(
    file: &Path,
    message_uuid: Option<&str>,
) -> io::Result<Option<String>> {
    let mut title = String::new();
    let mut holds_message = message_uuid.is_none();
    read_entries(file, |mut entry| {
        holds_message |= entry.uuid.as_deref() == message_uuid;
        if let Some(custom_title) = entry.take_title() {
            title = custom_title;
        }
        ControlFlow::Continue(())
    })
    .await?;
    Ok(holds_message.then_some(title))
}
