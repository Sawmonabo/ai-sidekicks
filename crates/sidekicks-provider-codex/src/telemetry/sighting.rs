//! What one sighting of a Codex model request carries for the usage record, which prices the
//! request once however many of its stream frame, export record and rollout line arrive, in any
//! order. The three share no id, so their key is what each states alike: the request's thread and
//! its six counts, an absent count reading as zero. The export alone names the model and tier, so
//! neither is in the key; a rollout line also carries its `response_id`, which passes over the
//! line read a second time. A hosted web search's charge is keyed by the search's own id.

use std::collections::VecDeque;
use std::sync::Mutex;

use serde::Deserialize;
use serde_json::{Map, Value};
use sidekicks_contracts::agent::definition::binding::ProviderToken;
use sidekicks_contracts::event::usage::{UsageSighting, UsageSightingSource};
use sidekicks_contracts::event::version::EVENT_FIELD_MAX_LEN;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::wire::text::BoundedText;
use sidekicks_provider::bounded_queue::remember;
use sidekicks_provider::usage_delta_accountant::UsageAxisCounts;
use sidekicks_std::mutex_lock::lock;

use super::placement::KEPT_RESPONSES;

/// Post-hook evidence for a single admitted attempt. A hook never opens a usage row.
pub(crate) struct RequestOutcome {
    /// The status used for the first request on a handed key.
    pub(crate) status: Option<String>,
    /// The model named by the failed request, for matching a model-specific refusal.
    pub(crate) model: Option<ProviderToken>,
    response_id: Option<BoundedText<1, EVENT_FIELD_MAX_LEN>>,
    counts: Option<[u64; 6]>,
}

/// Recent request ownership on one service, also held by its draining launches.
#[derive(Default)]
pub(crate) struct RequestPayers(Mutex<VecDeque<RequestPayer>>);

struct RequestPayer {
    thread: BoundedText<1, EVENT_FIELD_MAX_LEN>,
    turn: BoundedText<1, EVENT_FIELD_MAX_LEN>,
    response_id: Option<BoundedText<1, EVENT_FIELD_MAX_LEN>>,
    // Only a metered stream interval consumes the counts. The file can still arrive later.
    pending_counts: Option<[u64; 6]>,
    account: ProviderAccountId,
}

impl RequestOutcome {
    /// Read optional evidence independently so even a malformed count releases the attempt.
    pub(crate) fn read(arguments: &mut Map<String, Value>) -> Self {
        let text = |name| {
            arguments
                .get(name)
                .and_then(Value::as_str)
                .map(str::to_owned)
        };
        let status = text("status");
        let model = if status.as_deref() == Some("failed") {
            text("model").and_then(|model| ProviderToken::new(model).ok())
        } else {
            None
        };
        let response_id = text("response_id")
            .filter(|id| !id.trim().is_empty())
            .and_then(BoundedText::new);
        let counts = arguments
            .remove("token_usage")
            .and_then(|usage| serde_json::from_value::<RecordUsage>(usage).ok())
            .map(|usage| sighting_counts(&usage.into()));
        Self {
            status,
            model,
            response_id,
            counts,
        }
    }
}

impl RequestPayers {
    /// Keep completed and incomplete responses. A replay of the same response is no new
    /// request, but two attempts with identical counts can have different payers.
    pub(crate) fn record(
        &self,
        thread: &str,
        turn: &str,
        account: ProviderAccountId,
        outcome: RequestOutcome,
    ) {
        if !matches!(outcome.status.as_deref(), Some("completed" | "failed"))
            || (outcome.response_id.is_none() && outcome.counts.is_none())
        {
            return;
        }
        let (Some(thread), Some(turn)) = (
            BoundedText::new(thread.to_owned()),
            BoundedText::new(turn.to_owned()),
        ) else {
            return;
        };
        let mut entries = lock(&self.0);
        if outcome.response_id.is_some()
            && entries
                .iter()
                .any(|entry| entry.thread == thread && entry.response_id == outcome.response_id)
        {
            return;
        }
        // A long tool wait can outlive many other requests. Retire already matched
        // intervals first, then fall back to the same bound as late responses.
        if entries.len() == KEPT_RESPONSES
            && let Some(index) = entries
                .iter()
                .position(|entry| entry.pending_counts.is_none())
        {
            entries.remove(index);
        }
        remember(
            &mut entries,
            RequestPayer {
                thread,
                turn,
                response_id: outcome.response_id,
                pending_counts: outcome.counts,
                account,
            },
            KEPT_RESPONSES,
        );
    }

    /// Match in occurrence order within the exact turn, skipping attempts with other counts.
    pub(crate) fn stream(
        &self,
        thread: &str,
        turn: &str,
        counts: &UsageAxisCounts,
    ) -> Option<ProviderAccountId> {
        let counts = sighting_counts(counts);
        let mut entries = lock(&self.0);
        let entry = entries.iter_mut().find(|entry| {
            entry.thread.as_str() == thread
                && entry.turn.as_str() == turn
                && entry.pending_counts == Some(counts)
        })?;
        entry.pending_counts = None;
        Some(entry.account.clone())
    }

    /// A file line names the response even when Codex wrote it after a sign-in change.
    pub(crate) fn rollout(
        &self,
        thread: &str,
        turn: &str,
        response_id: &str,
    ) -> Option<ProviderAccountId> {
        lock(&self.0)
            .iter()
            .find(|entry| {
                entry.thread.as_str() == thread
                    && entry.turn.as_str() == turn
                    && entry.response_id.as_ref().map(BoundedText::as_str) == Some(response_id)
            })
            .map(|entry| entry.account.clone())
    }
}

/// A response's usage as Codex writes it in both a model hook and a rollout.
#[derive(Deserialize)]
pub(crate) struct RecordUsage {
    #[serde(rename = "input_tokens")]
    input: u64,
    #[serde(rename = "cached_input_tokens")]
    cached_input: u64,
    #[serde(default, rename = "cache_write_input_tokens")]
    cache_write_input: u64,
    #[serde(rename = "output_tokens")]
    output: u64,
    #[serde(rename = "reasoning_output_tokens")]
    reasoning_output: u64,
    #[serde(rename = "total_tokens")]
    total: u64,
}

impl From<RecordUsage> for UsageAxisCounts {
    fn from(usage: RecordUsage) -> Self {
        Self {
            input: Some(usage.input),
            cached_input: Some(usage.cached_input),
            cache_write_input: Some(usage.cache_write_input),
            output: Some(usage.output),
            reasoning_output: Some(usage.reasoning_output),
            total: Some(usage.total),
        }
    }
}

/// Within one selected thread the six counts alone identify a request occurrence.
pub(crate) fn sighting_counts(counts: &UsageAxisCounts) -> [u64; 6] {
    [
        counts.input,
        counts.cached_input,
        counts.cache_write_input,
        counts.output,
        counts.reasoning_output,
        counts.total,
    ]
    .map(|count| count.unwrap_or(0))
}

/// The sighting by `source` of the request on `thread_id` with `counts`, with `response_id` where
/// the source names it; `None`, logged, for a thread id too long for the key, which is then
/// priced on its own.
pub(crate) fn compose_codex_sighting(
    source: UsageSightingSource,
    thread_id: &str,
    counts: &UsageAxisCounts,
    response_id: Option<&str>,
) -> Option<UsageSighting> {
    let [input, cached, written, output, reasoning, total] = sighting_counts(counts);
    let match_key = format!("{thread_id}:{input}:{cached}:{written}:{output}:{reasoning}:{total}");
    compose_sighting(source, match_key, response_id)
}

/// The sighting by `source` of the hosted web search `search_id`, keyed by that id alone, which
/// the stream, the rollout file and a fork's copy of the file's history all state alike, so a
/// search stated again is passed over; `None`, logged, for an id too long for the key, the search
/// then charged on its own.
pub(crate) fn compose_codex_search_sighting(
    source: UsageSightingSource,
    search_id: &str,
) -> Option<UsageSighting> {
    compose_sighting(source, search_id.to_owned(), Some(search_id))
}

fn compose_sighting(
    source: UsageSightingSource,
    match_key: String,
    sighting_key: Option<&str>,
) -> Option<UsageSighting> {
    let Some(match_key) = BoundedText::new(match_key) else {
        tracing::warn!(
            "a codex request's thread id is too long for its sighting; it is priced with none"
        );
        return None;
    };
    Some(UsageSighting {
        match_key,
        source,
        sighting_key: sighting_key.and_then(|id| BoundedText::new(id.to_owned())),
    })
}
