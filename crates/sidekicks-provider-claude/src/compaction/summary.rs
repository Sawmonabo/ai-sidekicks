//! The summary a Claude Code compaction keeps: read off the `user` frame Claude Code writes it in,
//! and Claude Code's own framing taken off, so the compaction's row and the hand-over brief both
//! carry the summary alone.

use serde::Deserialize;
use serde_json::Value;
use sidekicks_provider::lenient_json::read_lenient;

/// How Claude Code's summary opens, saying the session is being continued.
const CLAUDE_CONTINUATION_OPENING: &str =
    "This session is being continued from a previous conversation";

/// How Claude Code's summary points at its own session file.
const CLAUDE_TRANSCRIPT_POINTER: &str = "If you need specific details from before compaction";

/// The words of Claude Code's instruction to continue without asking the person anything.
const CLAUDE_CONTINUE_WITHOUT_ASKING: &str = "without asking the user any further questions";

/// What opens the reminder block Claude Code puts ahead of the summary's body.
pub(crate) const CLAUDE_REMINDER_OPENING: &str = "<system-reminder>";

/// What closes that reminder block.
pub(crate) const CLAUDE_REMINDER_CLOSING: &str = "</system-reminder>";

/// The words that lead the summary's body in.
const CLAUDE_SUMMARY_LEAD_IN: &str = "Summary:";

// The members of a lead `user` frame a compaction summary is read from: Claude Code marks the
// summary `isReplay: false`, a person's message's echo `true`, and a tool result's not at all.
#[derive(Deserialize)]
struct UserFrame {
    #[serde(rename = "isReplay", default, deserialize_with = "read_lenient")]
    is_replay: Option<bool>,
    #[serde(default)]
    message: Option<UserFrameMessage>,
}

#[derive(Deserialize)]
struct UserFrameMessage {
    #[serde(default)]
    content: Value,
}

/// The text of the compaction summary a lead `user` frame carries, which Claude Code marks
/// `isReplay: false`: its content as one string, else its text blocks joined; `None` for any other
/// frame. Its framing is left on, for [`strip_claude_framing`].
pub(crate) fn read_compaction_summary(frame_text: &str) -> Option<String> {
    let frame = serde_json::from_str::<UserFrame>(frame_text).ok()?;
    if frame.is_replay != Some(false) {
        return None;
    }
    match frame.message?.content {
        Value::String(text) => Some(text),
        Value::Array(blocks) => Some(
            blocks
                .iter()
                .filter(|block| block.get("type").and_then(Value::as_str) == Some("text"))
                .filter_map(|block| block.get("text").and_then(Value::as_str))
                .collect::<Vec<_>>()
                .join("\n"),
        ),
        Value::Null | Value::Bool(_) | Value::Number(_) | Value::Object(_) => None,
    }
}

/// `summary` with Claude Code's own framing taken out: at its head the opening saying the session
/// is being continued, the reminder block and the `Summary:` lead-in, and at its tail the pointer
/// to its own session file and the instruction to continue without asking the person anything,
/// so a body that quotes those words keeps them; trimmed, so a summary of nothing else reads empty.
pub(crate) fn strip_claude_framing(summary: &str) -> String {
    let lines: Vec<&str> = summary.lines().collect();
    without_tail_framing(without_head_framing(&lines))
        .join("\n")
        .trim()
        .to_owned()
}

// `lines` from the body on: the opening, then a reminder block through its closing line, then the
// lead-in, each taken only where it heads what is left, the rest of the lead-in's line kept.
fn without_head_framing<'text>(lines: &[&'text str]) -> Vec<&'text str> {
    let mut rest = without_blank_head(lines);
    if rest
        .first()
        .is_some_and(|line| line.trim_start().starts_with(CLAUDE_CONTINUATION_OPENING))
    {
        rest = without_blank_head(&rest[1..]);
    }
    if rest
        .first()
        .is_some_and(|line| line.trim_start().starts_with(CLAUDE_REMINDER_OPENING))
        && let Some(closing) = rest
            .iter()
            .position(|line| line.contains(CLAUDE_REMINDER_CLOSING))
    {
        rest = without_blank_head(&rest[closing + 1..]);
    }
    let Some((first, after)) = rest.split_first() else {
        return Vec::new();
    };
    match first.trim_start().strip_prefix(CLAUDE_SUMMARY_LEAD_IN) {
        Some(body) => std::iter::once(body).chain(after.iter().copied()).collect(),
        None => rest.to_vec(),
    }
}

// `lines` without the pointer and the instruction to continue where they end them.
fn without_tail_framing(mut lines: Vec<&str>) -> Vec<&str> {
    loop {
        while lines.last().is_some_and(|line| line.trim().is_empty()) {
            lines.pop();
        }
        let is_framing = lines.last().is_some_and(|line| {
            let line = line.trim_start();
            line.starts_with(CLAUDE_TRANSCRIPT_POINTER)
                || line.contains(CLAUDE_CONTINUE_WITHOUT_ASKING)
        });
        if !is_framing {
            return lines;
        }
        lines.pop();
    }
}

fn without_blank_head<'lines, 'text>(lines: &'lines [&'text str]) -> &'lines [&'text str] {
    let start = lines
        .iter()
        .position(|line| !line.trim().is_empty())
        .unwrap_or(lines.len());
    &lines[start..]
}
