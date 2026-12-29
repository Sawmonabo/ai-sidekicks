//! Provider-specific timing, eligibility and bounded answers for an isolated catch-up pass.

use std::time::Duration;

use futures::future::BoxFuture;
use serde::Deserialize;
use serde_json::{Map, Value, json};
use sidekicks_contracts::run::id::RunId;

use crate::driver::contract::error::DriverError;
use crate::driver::session_inspector::InspectedSession;

const PROMPT_BYTES: usize = 32 * 1024;
const ANSWER_BYTES: usize = 8 * 1024;
const HISTORY_LABEL: &str = "\n\nConversation:\n";

/// Drivers supply the experience and verify the native setting on the selected payer.
pub trait AutoRecap {
    /// Absent when this driver does not support automatic recaps.
    fn auto_recap(&self) -> Option<AutoRecapPolicy> {
        None
    }

    /// Recheck the conversation and its latest lead. Fails on a provider read error.
    fn auto_recap_enabled(
        &self,
        _session: InspectedSession,
        _run_id: RunId,
    ) -> BoxFuture<'_, Result<bool, DriverError>> {
        Box::pin(std::future::ready(Ok(false)))
    }
}

#[cfg(any(test, feature = "test-support"))]
impl AutoRecap for super::super::MockProviderDriver {}

/// The provider's timing rules and the shape of one read-only generation pass.
#[derive(Clone, Copy)]
pub struct AutoRecapPolicy {
    /// Time since the last turn ended.
    pub delay: Duration,
    /// Whether focus must also have been away for the whole delay.
    pub delay_after_blur: bool,
    /// Number of completed turns before the first recap.
    pub completed_turns: usize,
    /// Further completed turns required between recaps.
    pub additional_turns: usize,
    /// How long to wait for a single retry, if allowed.
    pub retry_delay: Option<Duration>,
    /// Instructions before the bounded visible history.
    pub instructions: &'static str,
    /// How to request and validate the provider's text.
    pub format: RecapFormat,
}

/// Limits are measured in Unicode scalar values.
#[derive(Clone, Copy)]
pub enum RecapFormat {
    /// A single paragraph cut at the last word within the limit.
    Paragraph(usize),
    /// A strict summary and a required, nullable next action.
    SummaryWithAction {
        /// Maximum length of the summary.
        summary_chars: usize,
        /// Maximum length of the next action.
        next_action_chars: usize,
    },
}

/// Validated provider text for one recap.
pub struct RecapText {
    /// The main catch-up in the person's language.
    pub summary: String,
    /// An existing next step, when the provider separates it.
    pub next_action: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Summary {
    summary: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SummaryWithAction {
    summary: String,
    // The property must be present even when the provider returns null.
    #[serde(deserialize_with = "sidekicks_contracts::wire::nullable")]
    next_action: Option<String>,
}

impl AutoRecapPolicy {
    /// The space left for labeled exchanges after the instructions.
    pub fn history_max_bytes(&self) -> usize {
        PROMPT_BYTES.saturating_sub(self.instructions.len() + HISTORY_LABEL.len())
    }

    /// Bound the entire prompt, keeping UTF-8 intact at the history limit.
    pub fn prompt(&self, history: &str) -> String {
        let end = history.floor_char_boundary(self.history_max_bytes());
        format!("{}{HISTORY_LABEL}{}", self.instructions, &history[..end])
    }

    /// The provider receives the same closed object shape checked on return.
    pub fn output_schema(&self) -> Map<String, Value> {
        let properties = match self.format {
            RecapFormat::Paragraph(_) => {
                Map::from_iter([("summary".to_owned(), json!({"type": "string"}))])
            }
            RecapFormat::SummaryWithAction {
                summary_chars,
                next_action_chars,
            } => Map::from_iter([
                (
                    "summary".to_owned(),
                    json!({"type": "string", "minLength": 1, "maxLength": summary_chars}),
                ),
                (
                    "next_action".to_owned(),
                    json!({"type": ["string", "null"], "maxLength": next_action_chars}),
                ),
            ]),
        };
        let required = properties.keys().cloned().map(Value::String).collect();
        Map::from_iter([
            ("type".to_owned(), json!("object")),
            ("properties".to_owned(), Value::Object(properties)),
            ("required".to_owned(), Value::Array(required)),
            ("additionalProperties".to_owned(), Value::Bool(false)),
        ])
    }

    /// Reject malformed, empty or oversized answers before the session can display them.
    pub fn parse(&self, answer: &str) -> Option<RecapText> {
        if answer.len() > ANSWER_BYTES || !answer.trim_start().starts_with('{') {
            return None;
        }
        let (summary, next_action) = match self.format {
            RecapFormat::Paragraph(limit) => {
                let parsed: Summary = serde_json::from_str(answer).ok()?;
                (paragraph(parsed.summary.trim(), limit).to_owned(), None)
            }
            RecapFormat::SummaryWithAction {
                summary_chars,
                next_action_chars,
            } => {
                let parsed: SummaryWithAction = serde_json::from_str(answer).ok()?;
                let action = parsed.next_action.as_deref().unwrap_or_default().trim();
                let summary = parsed.summary.trim();
                if action.chars().count() > next_action_chars
                    || summary.chars().count() > summary_chars
                {
                    return None;
                }
                (
                    summary.to_owned(),
                    (!action.is_empty()).then(|| action.to_owned()),
                )
            }
        };
        (!summary.is_empty()).then_some(RecapText {
            summary,
            next_action,
        })
    }
}

fn paragraph(text: &str, limit: usize) -> &str {
    let Some((end, next)) = text.char_indices().nth(limit) else {
        return text;
    };
    let prefix = &text[..end];
    if next.is_whitespace() {
        return prefix.trim_end();
    }
    // A script without spaces still gets the whole character budget.
    prefix
        .rsplit_once(char::is_whitespace)
        .map_or(prefix, |(words, _)| words.trim_end())
}
