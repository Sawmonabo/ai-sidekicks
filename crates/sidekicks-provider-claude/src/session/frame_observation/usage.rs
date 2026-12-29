//! One model request's identity and pricing facts, and the model totals of a result.

use serde_json::value::RawValue;
use sidekicks_contracts::agent::definition::binding::ProviderToken;
use sidekicks_contracts::wire::text::{BoundedText, FreeFormText};
use sidekicks_provider::record_readers::filter_non_empty;
use sidekicks_provider::usage_delta_accountant::UsageAxisCounts;

use super::{ClaudeModelUsageEntry, ClaudeStreamFrameRead, ClaudeTokenUsage};
use crate::session::transport::declarations::{
    ClaudeMessageRequestFacts, ClaudeMessageUsageObservation, ClaudeModelCost,
};

// The `inference_geo` words that name no region: `global`, and `not_available`, which Claude Code
// sends on most requests and prices at the base rate.
const CLAUDE_NO_REGION_WORDS: [&str; 2] = ["global", "not_available"];

impl ClaudeStreamFrameRead {
    /// The native response identity is independent of whether usage has arrived.
    pub(crate) fn request_id(&self) -> Option<blake3::Hash> {
        if self.frame_type() != "assistant"
            || self.subtype.is_some()
            || self.is_api_error == Some(true)
            || self.is_synthetic == Some(true)
            || self.error.as_ref().is_some_and(|error| !error.is_empty())
        {
            return None;
        }
        let message = self.message.as_ref()?;
        let id = message.id.as_deref()?;
        (message.model.as_deref() != Some("<synthetic>") && !id.trim().is_empty())
            .then(|| blake3::hash(id.as_bytes()))
    }

    /// Only a transcript entry's own effort describes execution of this request.
    pub(crate) fn reported_effort(&self) -> Option<ProviderToken> {
        ProviderToken::new(self.effort.as_ref()?.trim().to_owned()).ok()
    }

    /// One assistant message's reported figures, shared by live delivery and history.
    pub(crate) fn message_usage(&self) -> Option<ClaudeMessageUsageObservation> {
        if self.frame_type() != "assistant" || self.subtype.is_some() {
            return None;
        }
        let message = self.message.as_ref()?;
        let usage = message.usage.as_ref()?;
        Some(ClaudeMessageUsageObservation {
            message_id: filter_non_empty(message.id.clone())?,
            counts: read_token_counts(usage)?,
            request: read_request_facts(message.model.as_deref(), usage),
        })
    }
}

// The counts a message's or a turn's `usage` carries; `None` where it carries none.
pub(super) fn read_token_counts(usage: &ClaudeTokenUsage) -> Option<UsageAxisCounts> {
    let counts = UsageAxisCounts {
        input: read_count(usage.input_tokens.as_deref()),
        cached_input: read_count(usage.cache_read_input_tokens.as_deref()),
        cache_write_input: read_count(usage.cache_creation_input_tokens.as_deref()),
        output: read_count(usage.output_tokens.as_deref()),
        reasoning_output: None,
        total: None,
    };
    (counts != UsageAxisCounts::default()).then_some(counts)
}

// What prices a message's request: its exact model and speed,
// its region where it names one other than `global` or `not_available`, and its longer-lifetime
// cache write and web searches so far. A text that does not fit its type reads as absent.
fn read_request_facts(model: Option<&str>, usage: &ClaudeTokenUsage) -> ClaudeMessageRequestFacts {
    ClaudeMessageRequestFacts {
        model_id: model.and_then(|model| FreeFormText::new(model.to_owned()).ok()),
        speed: usage.speed.clone().and_then(BoundedText::new),
        processing_region: usage
            .inference_geo
            .clone()
            .filter(|region| !CLAUDE_NO_REGION_WORDS.contains(&region.as_str()))
            .and_then(BoundedText::new),
        cache_write_extended_tokens: usage.cache_creation.as_ref().and_then(|cache_creation| {
            read_count(cache_creation.ephemeral_1h_input_tokens.as_deref())
        }),
        web_search_requests: usage
            .server_tool_use
            .as_ref()
            .and_then(|server_tool_use| read_count(server_tool_use.web_search_requests.as_deref())),
    }
}

// Use the exact model key to match streamed usage, even when two keys share one price.
pub(super) fn read_model_cost(
    model: &str,
    entry: ClaudeModelUsageEntry,
    canonical: Option<&str>,
) -> Option<ClaudeModelCost> {
    let pricing_model_id = entry
        .canonical_model
        .as_deref()
        .into_iter()
        .chain(canonical)
        .filter(|id| !id.trim().is_empty())
        .find_map(|id| FreeFormText::new(id.to_owned()).ok());
    Some(ClaudeModelCost {
        model_id: FreeFormText::new(model.to_owned()).ok()?,
        pricing_model_id,
        counts: UsageAxisCounts {
            input: read_count(entry.input_tokens.as_deref()),
            cached_input: read_count(entry.cache_read_input_tokens.as_deref()),
            cache_write_input: read_count(entry.cache_creation_input_tokens.as_deref()),
            output: read_count(entry.output_tokens.as_deref()),
            reasoning_output: None,
            total: None,
        },
        web_search_requests: read_count(entry.web_search_requests.as_deref()),
        cost_usd: entry.cost_usd,
        cost_basis: entry.cost_basis,
    })
}

// One member's count; a member that is no whole count reads as absent.
pub(super) fn read_count(member: Option<&RawValue>) -> Option<u64> {
    member.and_then(|member| serde_json::from_str::<u64>(member.get()).ok())
}
