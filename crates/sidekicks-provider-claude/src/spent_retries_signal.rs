//! Claude Code announces each retry it makes. Only a failure of the last announced attempt
//! spends the request's retries. Account limits have their own evidence.

use serde_json::{Map, Value};
use sidekicks_contracts::provider::driver::usage_limit::{
    ProviderSpentRetriesSignal, RetriesExhausted,
};

use sidekicks_provider::record_readers::read_count;

/// The signal to use if this `api_retry` or `api_error` ends in request failure.
/// The frame carries the applicable cap even for a first-byte timeout.
pub(crate) fn classify_claude_spent_retries(
    frame: &Map<String, Value>,
) -> Option<ProviderSpentRetriesSignal> {
    let attempt = read_count(frame, "attempt")?;
    let maximum = read_count(frame, "max_retries")?;
    (attempt > 0 && attempt == maximum).then_some(ProviderSpentRetriesSignal {
        cause: RetriesExhausted::RetriesExhausted,
    })
}
