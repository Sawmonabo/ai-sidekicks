//! Only the most recent delegation may speak. Any typed user item supersedes it, even
//! before the older turn has ended. Commentary and reasoning still reach ordinary delivery.

use serde_json::{Map, Value};
use sidekicks_provider::record_readers::read_non_empty_string;
use sidekicks_provider::voice::call::estimated_tokens;

use crate::app_server_protocol::{
    ITEM_COMPLETED_METHOD, ITEM_STARTED_METHOD, TURN_COMPLETED_METHOD,
};

const MAX_SPEECH_TOKENS: usize = 990;
const HANDOFF: &str = "<realtime_delegation>";
const TRANSCRIPT: &str = "<transcript_delta>";
// The native writer uses this complete instruction only for an end-of-call flush.
const TAIL_INSTRUCTION: &str = "The user just ended their realtime session. Here is the \
    remaining handoff/transcript tail. You probably do not have to do anything; acknowledge \
    the handoff unless the transcript itself asks for something.";

/// Raw diagnostics must exclude even a quoted handoff in a nested history result.
/// The service normally sends literal delimiters. Check decoded strings when a
/// JSON Unicode escape could conceal a delimiter, withholding unreadable payloads.
pub(crate) fn contains_handoff(text: &str) -> bool {
    fn marked(text: &str) -> bool {
        text.contains(HANDOFF)
            || text.contains(TRANSCRIPT)
            || text.contains("transcript_tail_flush")
    }
    fn has_marker(value: &Value) -> bool {
        match value {
            Value::String(text) => marked(text),
            Value::Array(items) => items.iter().any(has_marker),
            Value::Object(fields) => fields.values().any(has_marker),
            Value::Null | Value::Bool(_) | Value::Number(_) => false,
        }
    }
    marked(text)
        || (text.contains("\\u")
            && !serde_json::from_str::<Value>(text).is_ok_and(|value| !has_marker(&value)))
}

#[derive(Default)]
pub(super) struct SpokenTurns {
    latest_voice: Option<String>,
    typed: bool,
    current: Option<Delegation>,
    segment: Option<String>,
    number: u64,
}

struct Delegation {
    turn: String,
    input: String,
    answer: Option<String>,
}

impl SpokenTurns {
    pub(super) fn user_done(&mut self, text: &str) {
        if self
            .current
            .as_ref()
            .is_some_and(|turn| turn.input != text.trim())
        {
            self.current = None;
        }
        self.latest_voice = Some(text.trim().to_owned());
        self.typed = false;
    }

    pub(super) fn segment(&mut self, id: &str) {
        self.segment.get_or_insert_with(|| id.to_owned());
    }

    pub(super) fn answer_id(&mut self, thread: &str, call: &str) -> String {
        self.number += 1;
        self.segment
            .take()
            .unwrap_or_else(|| format!("{thread}:{call}:{}", self.number))
    }

    /// Advances the relevant generation, returning only the final words of a completed turn.
    pub(super) fn observe(&mut self, method: &str, members: &Map<String, Value>) -> Option<String> {
        if method == TURN_COMPLETED_METHOD {
            let turn = members.get("turn")?;
            let id = turn.get("id")?.as_str()?;
            let current = self.current.take_if(|turn| turn.turn == id)?;
            if turn.get("status")?.as_str()? != "completed" {
                return None;
            }
            return current.answer;
        }
        let item = members.get("item")?;
        let turn = read_non_empty_string(members, "turnId")?;
        let kind = item.get("type")?.as_str()?;
        match (method, kind) {
            (ITEM_STARTED_METHOD, "userMessage") => {
                if let Some(handoff) = delegation(item.as_object()?)
                    && !handoff.tail
                {
                    let input = handoff.input.trim().to_owned();
                    if self.typed && self.latest_voice.as_ref() == Some(&input) {
                        return None;
                    }
                    self.current = Some(Delegation {
                        turn: turn.to_owned(),
                        input,
                        answer: None,
                    });
                    self.typed = false;
                } else {
                    self.current = None;
                    self.typed = true;
                }
            }
            (ITEM_COMPLETED_METHOD, "agentMessage") => {
                let current = self.current.as_mut().filter(|active| active.turn == turn)?;
                if item
                    .get("phase")
                    .and_then(Value::as_str)
                    .is_some_and(|phase| phase != "final_answer")
                {
                    return None;
                }
                let text = item.get("text")?.as_str()?.trim();
                if text.starts_with("[ANALYSIS]") || text.starts_with("[COMMENTARY]") {
                    return None;
                }
                let text = text.strip_prefix("[FINAL]").unwrap_or(text).trim_start();
                if !text.is_empty() {
                    let end = if estimated_tokens(text) > MAX_SPEECH_TOKENS {
                        text.floor_char_boundary(4 * MAX_SPEECH_TOKENS)
                    } else {
                        text.len()
                    };
                    current.answer = Some(text[..end].to_owned());
                }
            }
            _ => {}
        }
        None
    }
}

/// A possible native handoff. History must also establish the originating call.
pub(crate) struct Handoff<'a> {
    /// Exact native input envelope for comparison with acceptance receipts.
    pub(crate) envelope: &'a str,
    /// Unescaped request, or the service's instruction on a tail flush.
    pub(crate) input: String,
    /// Escaped speaker lines. Codex caps older transcripts after escaping.
    pub(crate) transcript: Option<&'a str>,
    /// A flush is context only and must never request a spoken answer.
    pub(crate) tail: bool,
}

/// The native writer emits exactly one unannotated part, without a client id.
pub(crate) fn delegation(item: &Map<String, Value>) -> Option<Handoff<'_>> {
    if item.get("clientId").is_some_and(|id| !id.is_null()) {
        return None;
    }
    let [part] = item.get("content")?.as_array()?.as_slice() else {
        return None;
    };
    if part.get("type")?.as_str()? != "text"
        || part
            .get("text_elements")
            .or_else(|| part.get("textElements"))
            .and_then(Value::as_array)
            .is_some_and(|parts| !parts.is_empty())
    {
        return None;
    }
    let envelope = part.get("text")?.as_str()?;
    let body = envelope
        .strip_prefix(HANDOFF)?
        .strip_prefix('\n')?
        .strip_suffix("\n</realtime_delegation>")?;
    let tail = body.strip_prefix("  <source>transcript_tail_flush</source>\n");
    let (input, rest) = tail
        .unwrap_or(body)
        .strip_prefix("  <input>")?
        .split_once("</input>")?;
    let decode = |text: &str| {
        text.replace("&lt;", "<")
            .replace("&gt;", ">")
            .replace("&amp;", "&")
    };
    let transcript = if rest.is_empty() {
        None
    } else {
        Some(
            rest.strip_prefix("\n  ")?
                .strip_prefix(TRANSCRIPT)?
                .strip_suffix("</transcript_delta>")?,
        )
    };
    if tail.is_some() && (input != TAIL_INSTRUCTION || transcript.is_none_or(str::is_empty)) {
        return None;
    }
    Some(Handoff {
        envelope,
        input: decode(input),
        transcript,
        tail: tail.is_some(),
    })
}
