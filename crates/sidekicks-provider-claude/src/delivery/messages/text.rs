//! Saved prompts, live text positions and readable output from tool result blocks.

use serde::Deserialize;
use serde_json::value::RawValue;
use sidekicks_provider::lenient_json::{Lenient, LenientList, read_lenient};
use sidekicks_provider::lenient_object;

use super::{ClaudeMessageContent, ClaudeMessageFrame};

// A text block of a tool result's content list.
#[derive(Deserialize)]
struct ClaudeResultTextBlock {
    #[serde(rename = "type", default, deserialize_with = "read_lenient")]
    block_type: Option<String>,
    #[serde(default, deserialize_with = "read_lenient")]
    text: Option<String>,
}

lenient_object!(ClaudeResultTextBlock);

impl ClaudeMessageFrame {
    /// Only a new lead metadata message can acknowledge an interrupted turn.
    pub(crate) fn is_resume_prompt(&self, prompt: &str) -> bool {
        self.is_meta()
            && self.is_replay != Some(true)
            && self.parent_tool_use_id.is_none()
            && self.is_sidechain != Some(true)
            && self.prompt_text() == prompt
    }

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

/// Join the text of a tool result or queue entry. A queued notification can span blocks.
pub(crate) fn read_content_text(content: Option<&RawValue>, separator: &str) -> String {
    let Some(content) = content else {
        return String::new();
    };
    if let Ok(text) = serde_json::from_str::<String>(content.get()) {
        return text;
    }
    // A list nested past the reader's depth reads as no text, as any other shape does.
    LenientList::<ClaudeResultTextBlock>::read(&mut serde_json::Deserializer::from_str(
        content.get(),
    ))
    .ok()
    .flatten()
    .map_or_default(|blocks| {
        blocks
            .0
            .into_iter()
            .filter(|block| block.block_type.as_deref() == Some("text"))
            .filter_map(|block| block.text)
            .collect::<Vec<_>>()
            .join(separator)
    })
}
