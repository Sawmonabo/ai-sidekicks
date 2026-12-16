//! Only the most recent delegation may speak. Any typed user item supersedes it, even
//! before the older turn has ended. Commentary and reasoning still reach ordinary delivery.

use serde_json::{Map, Value};
use sidekicks_provider::record_readers::read_non_empty_string;
use sidekicks_provider::voice::call::estimated_tokens;

use crate::app_server_protocol::{
    ITEM_COMPLETED_METHOD, ITEM_STARTED_METHOD, TURN_COMPLETED_METHOD,
};

const MAX_SPEECH_TOKENS: usize = 990;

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
                if let Some(input) = delegation(item) {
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

fn delegation(item: &Value) -> Option<String> {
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
    let body = part
        .get("text")?
        .as_str()?
        .trim()
        .strip_prefix("<realtime_delegation>")?
        .strip_suffix("</realtime_delegation>")?;
    if body.contains("<source>transcript_tail_flush</source>") {
        return None;
    }
    let (_, input) = body.split_once("<input>")?;
    let (input, _) = input.split_once("</input>")?;
    Some(
        input
            .trim()
            .replace("&lt;", "<")
            .replace("&gt;", ">")
            .replace("&amp;", "&"),
    )
}
