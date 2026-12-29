//! Context telemetry is a point-in-time reading, independent of billed totals.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::context_window::ContextWindowSource;
use crate::event::envelope::{
    SourceEpoch, SourcePosition, check_epoch_stamp, epoch_stamp_dependent_required,
};
use crate::event::version::EVENT_FIELD_MAX_LEN;
use crate::run::id::RunId;
use crate::run::subagent::SubagentId;
use crate::session::id::SessionId;
use crate::wire::integer::SafeInt;
use crate::wire::text::FreeFormText;

/// The provider's last request, before billing normalization. Cache and reasoning
/// figures can be included in input and output. They must never be added to a bill.
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ContextRequest {
    /// Input as reported.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "SafeInt<0>")]
    pub input_tokens: Option<SafeInt<0>>,
    /// Input read from cache.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "SafeInt<0>")]
    pub cached_input_tokens: Option<SafeInt<0>>,
    /// Input written to cache.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "SafeInt<0>")]
    pub cache_write_tokens: Option<SafeInt<0>>,
    /// Output as reported.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "SafeInt<0>")]
    pub output_tokens: Option<SafeInt<0>>,
    /// Output spent on reasoning.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "SafeInt<0>")]
    pub reasoning_tokens: Option<SafeInt<0>>,
}

/// The `usage.contextWindow.updated` payload. A child can report its context
/// usage without a capacity. No size is inferred from the parent conversation.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
#[schemars(extend(
    "dependentRequired" = window_dependent_required(),
    "if" = {
        "properties": { "windowUsedTokens": true, "windowMaxTokens": false },
        "required": ["windowUsedTokens"]
    },
    "then" = {
        "properties": { "runId": true, "subagentId": true },
        "required": ["runId", "subagentId"]
    }
))]
pub struct UsageContextWindowUpdatedPayload {
    /// The session.
    pub session_id: SessionId,
    /// The run, absent on a turn no run owns.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "RunId")]
    pub run_id: Option<RunId>,
    /// The tokens the conversation uses.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "SafeInt<0>")]
    #[garde(custom(|used: &Option<SafeInt<0>>, (): &()| {
        check_window_counts(
            used.is_some(),
            self.window_max_tokens.is_some(),
            self.subagent_id.is_some() && self.run_id.is_some(),
        )
    }))]
    pub window_used_tokens: Option<SafeInt<0>>,
    /// The tokens the window holds; comes with `windowUsedTokens`.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "SafeInt<0>")]
    pub window_max_tokens: Option<SafeInt<0>>,
    /// The latest request's raw breakdown, where available.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "ContextRequest")]
    pub last_request: Option<ContextRequest>,
    /// The child is reducing its context. Its next boundary or a new reading ends this signal.
    #[serde(default)]
    pub is_compacting: bool,
    /// Where the window's figures came from.
    pub window_source: ContextWindowSource,
    /// Whether the provider's own reading shows the conversation past the window.
    pub exceeded: bool,
    /// The model the provider attributes the reading to, absent when it attributes only
    /// the run.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "FreeFormText<EVENT_FIELD_MAX_LEN>")]
    pub model_id: Option<FreeFormText<EVENT_FIELD_MAX_LEN>>,
    /// The subagent the provider attributes the reading to, paired with its start on the
    /// run, the provider and this id.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "SubagentId")]
    pub subagent_id: Option<SubagentId>,
    /// The execution epoch a late row is attributed to; comes with `sourcePosition` and
    /// `runId`.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "SourceEpoch")]
    #[garde(custom(|epoch: &Option<SourceEpoch>, (): &()| {
        check_epoch_stamp(*epoch, self.source_position, self.run_id.is_some())
    }))]
    pub source_epoch: Option<SourceEpoch>,
    /// The run position the row occupies within its epoch; comes with `sourceEpoch`.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "SourcePosition")]
    pub source_position: Option<SourcePosition>,
}

/// A child message can establish usage without reporting a window.
fn check_window_counts(has_used: bool, has_max: bool, child: bool) -> garde::Result {
    if has_used == has_max || (child && has_used) {
        Ok(())
    } else {
        Err(garde::Error::new(
            "windowUsedTokens and windowMaxTokens travel together",
        ))
    }
}

/// The context window reading's `dependentRequired`: a capacity always requires a reading.
fn window_dependent_required() -> Value {
    let mut dependent_required = epoch_stamp_dependent_required();
    if let Value::Object(members) = &mut dependent_required {
        members.insert(
            "windowMaxTokens".to_owned(),
            serde_json::json!(["windowUsedTokens"]),
        );
    }
    dependent_required
}
