//! Whole saved prompts and live text positions from the same message blocks.

use super::{ClaudeMessageContent, ClaudeMessageFrame};

impl ClaudeMessageFrame {
    /// The message's text: its whole content where Claude Code wrote it as one string, else its
    /// first non-empty text block.
    pub(crate) fn text(&self) -> Option<&str> {
        match self.message.as_ref()?.content.as_ref()? {
            ClaudeMessageContent::Text(text) => Some(text.as_str()),
            ClaudeMessageContent::Blocks(blocks, _) => blocks
                .iter()
                .filter(|block| block.block_type.as_deref() == Some("text"))
                .find_map(|block| block.text.as_deref().filter(|text| !text.is_empty())),
        }
    }

    /// Every text block of a saved prompt, in the order the person sent it.
    pub(crate) fn prompt_text(&self) -> String {
        match self
            .message
            .as_ref()
            .and_then(|message| message.content.as_ref())
        {
            Some(ClaudeMessageContent::Text(text)) => text.clone(),
            Some(ClaudeMessageContent::Blocks(blocks, _)) => blocks
                .iter()
                .filter(|block| block.block_type.as_deref() == Some("text"))
                .filter_map(|block| block.text.as_deref())
                .collect::<Vec<_>>()
                .join("\n"),
            None => String::new(),
        }
    }

    /// How many blocks the frame's content holds, one where it is a single string.
    pub(crate) fn block_count(&self) -> u64 {
        match self
            .message
            .as_ref()
            .and_then(|message| message.content.as_ref())
        {
            Some(ClaudeMessageContent::Blocks(_, count)) => *count,
            Some(ClaudeMessageContent::Text(_)) => 1,
            None => 0,
        }
    }

    /// The index in the message's content of its last non-empty text block.
    pub(crate) fn last_text_index(&self) -> Option<u64> {
        self.blocks()
            .iter()
            .rev()
            .find(|block| {
                block.block_type.as_deref() == Some("text")
                    && block.text.as_ref().is_some_and(|text| !text.is_empty())
            })
            .map(|block| block.index)
    }
}
