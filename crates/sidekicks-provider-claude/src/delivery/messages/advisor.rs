//! An advisor answers inside the assistant message. Only a readable result carries advice.

use std::collections::HashMap;

use jiff::Timestamp;
use serde::Deserialize;
use serde::de::value::{Error, StrDeserializer};
use sidekicks_contracts::event::declared_variants::{AdvisorOutcome, AdvisorUnavailableReason};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::text::is_blank;
use sidekicks_provider::lenient_json::read_lenient;

use super::{
    CallOrigin, ClaudeContentBlock, ClaudeMessageBody, ClaudeMessageRow, ClaudeOpenToolCall,
    ClaudeToolCallClose, EventText, close_claude_tool_call,
};
use crate::run::routes::ClaudeBoundRun;

#[derive(Deserialize)]
#[serde(tag = "type")]
enum AdvisorContent {
    #[serde(rename = "advisor_result")]
    Readable {
        #[serde(default, deserialize_with = "read_lenient")]
        text: Option<String>,
        #[serde(default, deserialize_with = "read_lenient")]
        stop_reason: Option<String>,
    },
    #[serde(rename = "advisor_redacted_result")]
    Redacted {
        #[serde(default, deserialize_with = "read_lenient")]
        stop_reason: Option<String>,
    },
    #[serde(rename = "advisor_tool_result_error")]
    Error {
        #[serde(default, deserialize_with = "read_lenient")]
        error_code: Option<String>,
    },
}

/// Close only the native advisor call on this binding, never a similarly named ordinary tool.
pub(super) fn close(
    block: &ClaudeContentBlock,
    session_id: SessionId,
    run: &ClaudeBoundRun,
    open: &mut HashMap<String, ClaudeOpenToolCall>,
    model: Option<&EventText>,
    now: Option<Timestamp>,
) -> Option<ClaudeMessageRow> {
    let id = block.tool_use_id.as_deref()?;
    let opened = open
        .get_mut(id)
        .filter(|opened| opened.run() == run && opened.origin == CallOrigin::Server)?;
    let advisor = opened.heading.advisor.as_mut()?;
    let content = block.content.as_deref()?;
    let (outcome, text) = match serde_json::from_str::<AdvisorContent>(content.get()).ok()? {
        AdvisorContent::Readable { text, stop_reason }
            if stop_reason.as_deref() == Some("refusal") =>
        {
            (
                AdvisorOutcome::Declined { reason: None },
                text.filter(|text| !is_blank(text)),
            )
        }
        AdvisorContent::Readable { text, .. } => (
            AdvisorOutcome::Advice { reason: None },
            Some(text.filter(|text| !is_blank(text))?),
        ),
        AdvisorContent::Redacted { stop_reason } if stop_reason.as_deref() == Some("refusal") => {
            (AdvisorOutcome::Declined { reason: None }, None)
        }
        AdvisorContent::Redacted { .. } => (AdvisorOutcome::Sealed { reason: None }, None),
        AdvisorContent::Error { error_code } => {
            let reason = error_code
                .as_deref()
                .and_then(|code| {
                    AdvisorUnavailableReason::deserialize(StrDeserializer::<Error>::new(code)).ok()
                })
                .unwrap_or(AdvisorUnavailableReason::Unknown);
            (AdvisorOutcome::Unavailable { reason }, None)
        }
    };
    if advisor.model.is_none() {
        advisor.model = model.cloned();
    }
    advisor.outcome = Some(outcome);
    let closed = ClaudeToolCallClose {
        session_id,
        is_error: false,
        body: text.map_or(ClaudeMessageBody::Absent, ClaudeMessageBody::Text),
    };
    close_claude_tool_call(open.remove(id)?, id, closed, now)
}
