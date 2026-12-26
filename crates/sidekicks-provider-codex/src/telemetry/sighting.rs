//! What one sighting of a Codex model request carries for the usage record, which prices the
//! request once however many of its stream frame, export record and rollout line arrive, in any
//! order. The three share no id, so their key is what each states alike: the request's thread and
//! its six counts, an absent count reading as zero. The export alone names the model and tier, so
//! neither is in the key; a rollout line also carries its `response_id`, which passes over the
//! line read a second time. A hosted web search's charge is keyed by the search's own id.

use sidekicks_contracts::event::usage::{UsageSighting, UsageSightingSource};
use sidekicks_contracts::wire::text::BoundedText;
use sidekicks_provider::usage_delta_accountant::UsageAxisCounts;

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
