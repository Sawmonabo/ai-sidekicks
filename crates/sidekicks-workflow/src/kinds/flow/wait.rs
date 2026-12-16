//! Wait uses the engine's durable resume clock. An already due instant passes its items at once.

use jiff::{SignedDuration, Timestamp};
use serde_json::{Map, Value, json};
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::workflow::definition::item::WorkflowItem;

use super::{StepFailure, StepOutcome, fail, text};

const DEFAULT_DURATION_MS: u64 = 60_000;

/// A duration is relative to execution. An instant includes its offset.
pub(super) fn params() -> Value {
    json!([
        {"id":"until","label":"Until","type":"select","default":"duration","options":[
            {"value":"duration","label":"A duration"},{"value":"instant","label":"An instant"}
        ]},
        {"id":"durationMs","label":"Duration (ms)","type":"number","default":DEFAULT_DURATION_MS,"showWhen":{"until":["duration"]}},
        {"id":"instant","label":"Instant","type":"string","showWhen":{"until":["instant"]},"help":"Include the time zone offset."}
    ])
}

/// Resolves the resume instant once. The saved instant also governs a restarted service.
pub(super) fn until(
    params: &Map<String, Value>,
    inputs: Vec<Vec<WorkflowItem>>,
) -> Result<StepOutcome, StepFailure> {
    let now = Timestamp::now();
    let instant = match params.get("until").map_or(Some("duration"), Value::as_str) {
        Some("duration") => {
            let duration = params
                .get("durationMs")
                .map_or(Some(DEFAULT_DURATION_MS), Value::as_u64)
                .and_then(|number| i64::try_from(number).ok())
                .ok_or_else(|| {
                    fail("Duration must be a nonnegative whole number of milliseconds.")
                })?;
            now.checked_add(SignedDuration::from_millis(duration))
                .map_err(|_out_of_range| fail("Duration ends outside the supported date range."))?
        }
        Some("instant") => {
            text(params, "instant")?
                .parse::<Timestamp>()
                .map_err(|_invalid_instant| {
                    fail("Instant needs a date and time with a time zone offset.")
                })?
        }
        _ => return Err(fail("Choose a duration or an instant.")),
    };
    if instant <= now {
        return Ok(StepOutcome::Outputs(pass_through(inputs)));
    }
    let resume_at = WireInstant::from_timestamp(instant)
        .ok_or_else(|| fail("Instant is outside the supported date range."))?;
    Ok(StepOutcome::Timer(resume_at))
}

/// The wait has one input. Each output item points to its matching input position.
pub(crate) fn pass_through(mut inputs: Vec<Vec<WorkflowItem>>) -> Vec<Vec<WorkflowItem>> {
    for item in inputs.iter_mut().flatten() {
        item.paired_item = None;
    }
    inputs
}
