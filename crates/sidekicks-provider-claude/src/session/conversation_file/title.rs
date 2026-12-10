//! The title Claude Code keeps for a conversation, read from its file.

use std::io;
use std::ops::ControlFlow;
use std::path::Path;

use super::{find_claude_conversation_file, read_entries};

// The type of the entry Claude Code writes each time a conversation is titled.
const CUSTOM_TITLE_ENTRY_TYPE: &str = "custom-title";

/// The title of conversation `conversation_id`: the `customTitle` of its newest `custom-title`
/// entry; `None` where it has none or its file is gone. Fails as the conversation's file cannot be
/// found or read.
pub(crate) async fn read_claude_title(
    config_folder: &Path,
    conversation_id: &str,
) -> io::Result<Option<String>> {
    let Some(file) = find_claude_conversation_file(config_folder, conversation_id).await? else {
        return Ok(None);
    };
    let mut title = None;
    read_entries(&file, |entry| {
        if entry.entry_type.as_deref() == Some(CUSTOM_TITLE_ENTRY_TYPE)
            && let Some(custom_title) = entry.custom_title
        {
            title = Some(custom_title);
        }
        ControlFlow::Continue(())
    })
    .await?;
    Ok(title)
}
