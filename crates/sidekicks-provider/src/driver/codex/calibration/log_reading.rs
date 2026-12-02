//! The compaction limit Codex resolved for one turn, read from the trace line it logs after each
//! model request when its log is JSON: `post sampling token usage`, whose
//! `auto_compact_scope_limit` member is the limit's debug text, `Some(<tokens>)`.

use serde::Deserialize;

/// The message of the trace line that carries the resolved limit.
const POST_SAMPLING_MESSAGE: &str = "post sampling token usage";

// The members of one JSON log line the reading uses.
#[derive(Deserialize)]
struct LogLine {
    fields: Option<LogFields>,
}

#[derive(Deserialize)]
struct LogFields {
    message: Option<String>,
    turn_id: Option<String>,
    auto_compact_scope_limit: Option<String>,
}

/// The limit one turn's trace line reports: the turn, and its limit in tokens.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct CodexTurnLimit {
    /// The turn the line is for.
    pub(super) turn_id: String,
    /// The compaction limit Codex resolved for it, in tokens.
    pub(super) limit_tokens: u64,
}

/// The limit one stderr line reports; `None` for any other line or a turn whose limit Codex left
/// unset.
pub(super) fn read_codex_turn_limit(line: &str) -> Option<CodexTurnLimit> {
    let fields = serde_json::from_str::<LogLine>(line).ok()?.fields?;
    if fields.message.as_deref() != Some(POST_SAMPLING_MESSAGE) {
        return None;
    }
    let limit_tokens = fields
        .auto_compact_scope_limit?
        .strip_prefix("Some(")?
        .strip_suffix(')')?
        .parse()
        .ok()?;
    Some(CodexTurnLimit {
        turn_id: fields.turn_id?,
        limit_tokens,
    })
}
