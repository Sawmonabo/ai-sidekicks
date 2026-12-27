//! What a Claude Code turn's settling `result` frame proves about how the turn ended.

use serde_json::Value;
use sidekicks_provider::turn_evidence::{
    TurnEvidenceClass, TurnEvidenceClassification, UNRECOGNIZED_TURN_EVIDENCE,
    observed_turn_evidence,
};

// The members that move together on a real turn and are all zero on an intercepted one.
const CLAUDE_TURN_ACCOUNTING_MEMBERS: [&str; 3] =
    ["num_turns", "duration_api_ms", "total_cost_usd"];

/// Reads a settling `result` frame for typed evidence that a model turn happened. `num_turns`,
/// `duration_api_ms`, `total_cost_usd` and `modelUsage` move together on a real turn and are all
/// zero-valued on an intercepted one; the frame is untrusted provider output.
pub(crate) fn classify_claude_turn_evidence(terminal_frame: &Value) -> TurnEvidenceClassification {
    let Some(frame) = terminal_frame.as_object() else {
        return UNRECOGNIZED_TURN_EVIDENCE;
    };
    // Accounting and native error subtypes still prove a turn when a newer
    // provider adds another result. An intercepted command can have is_error.
    if frame.get("type").and_then(Value::as_str) != Some("result") {
        return UNRECOGNIZED_TURN_EVIDENCE;
    }

    // Not read: `is_error` (false on an intercepted run, true on a refused real turn), the
    // `<synthetic>` model (an API-errored turn renders it too), and the `<local-command-stdout>`
    // wrapper or `is_meta`, whose shape set is open and would fail open.
    let mut observations = Vec::new();
    if CLAUDE_TURN_ACCOUNTING_MEMBERS
        .iter()
        .any(|member| frame.get(*member).is_some_and(is_positive_finite_number))
    {
        observations.push(TurnEvidenceClass::TurnAccounting);
    }
    if frame
        .get("modelUsage")
        .and_then(Value::as_object)
        .is_some_and(|usage| !usage.is_empty())
    {
        observations.push(TurnEvidenceClass::ModelOutput);
    }
    // `success` is no declared failure: a zero-turn command reply wears it too.
    if frame
        .get("subtype")
        .and_then(Value::as_str)
        .is_some_and(|name| name.starts_with("error_"))
    {
        observations.push(TurnEvidenceClass::DeclaredTurnFailure);
    }
    observed_turn_evidence(&observations)
}
/// Whether `value` is a number above zero; a parsed JSON number is always finite.
pub(crate) fn is_positive_finite_number(value: &Value) -> bool {
    value.as_f64().is_some_and(|number| number > 0.0)
}
