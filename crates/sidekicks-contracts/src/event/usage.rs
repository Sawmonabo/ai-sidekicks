//! The payloads of the usage telemetry events: a turn's tokens, a priced request and the context
//! window (the three metered readings), an account's quota snapshot, a provider's retry, the
//! provider's compaction of a session's conversation, and its move of a turn onto another model.
//!
//! The metered readings share the members the session, the run, the model and the subagent the
//! provider attributes a reading to; each adds its own. Every payload that names a run takes the
//! epoch stamp, and only with its run; the quota snapshot belongs to an account, names no run and
//! takes none.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use strum::IntoStaticStr;

use crate::agent::definition::AgentId;
use crate::agent::definition::binding::ProviderToken;
use crate::context_window::ContextWindowSource;
use crate::event::envelope::{
    SourceEpoch, SourcePosition, check_epoch_stamp, epoch_stamp_dependent_required,
};
use crate::event::version::EVENT_FIELD_MAX_LEN;
use crate::provider::account::record::{
    CredentialGeneration, PROVIDER_QUOTA_LABEL_MAX_LEN, ProviderAccountId,
};
use crate::provider::driver::length_limits::PROVIDER_FAILURE_DETAIL_MAX_LEN;
use crate::provider::id::ProviderId;
use crate::run::id::RunId;
use crate::run::subagent::SubagentId;
use crate::session::cost::UsdMicros;
use crate::session::id::SessionId;
use crate::typescript::{Definition, TypeScriptModule};
use crate::wire::instant::WireInstant;
use crate::wire::integer::{SafeInt, SafeSignedInt};
use crate::wire::list::BoundedVec;
use crate::wire::number::Number;
use crate::wire::text::{BoundedText, FreeFormText};

/// Whether a usage row's input figure has the cache's read and written tokens taken out of it:
/// taken out where the provider's breakdown showed them inside its input, else left in.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum UsageContainment {
    /// The breakdown's sum identity showed the cache counts inside input, so they were subtracted.
    ConfirmedSubtracted,
    /// No identity held, so input is the raw figure: an overstatement, surfaced by a diagnostic.
    UnconfirmedUnsubtracted,
}

/// The provider turn that contains this request, including requests priced individually.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct UsageBillingTurn {
    /// The conversation this turn belongs to.
    pub thread_id: BoundedText<1, EVENT_FIELD_MAX_LEN>,
    /// The turn whose charge covers the readings. A later sighting can supply a missing id.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "BoundedText<1, EVENT_FIELD_MAX_LEN>")]
    pub turn_id: Option<BoundedText<1, EVENT_FIELD_MAX_LEN>>,
}

/// The `usage.tokenCount.recorded` payload: one turn's own token figures, never a running total, so
/// a run's or a session's total is the sum of its rows. A count is absent when the provider
/// reported none, never zero. The account is the one the turn was charged to: the account its
/// runtime binding names when the reading is recorded, never the provider's word, so a turn that
/// spans an account switch records its readings on each side of the switch under each account.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
#[schemars(extend("dependentRequired" = epoch_stamp_dependent_required()))]
pub struct UsageTokenCountRecordedPayload {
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
    /// The turn's total, when the provider gives one.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "SafeInt<0>")]
    pub token_count: Option<SafeInt<0>>,
    /// The input tokens.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "SafeInt<0>")]
    pub input_tokens: Option<SafeInt<0>>,
    /// The output tokens.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "SafeInt<0>")]
    pub output_tokens: Option<SafeInt<0>>,
    /// The input tokens read from the provider's cache.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "SafeInt<0>")]
    pub cache_read_tokens: Option<SafeInt<0>>,
    /// The input tokens written to the provider's cache.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "SafeInt<0>")]
    pub cache_write_tokens: Option<SafeInt<0>>,
    /// The reasoning tokens.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "SafeInt<0>")]
    pub reasoning_tokens: Option<SafeInt<0>>,
    /// Whether `input_tokens` has the cache's read and written tokens taken out.
    pub containment: UsageContainment,
    /// The provider the reading came from, kept even if the account is later removed.
    pub provider_name: ProviderId,
    /// The original billing turn, including requests priced individually.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "UsageBillingTurn")]
    pub billing_turn: Option<UsageBillingTurn>,
    /// True for a plan, false for an API key. Omitted when the sign-in rule was unknown.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "bool")]
    pub billing_uses_plan: Option<bool>,
    /// The account the turn was charged to: its binding's account when the reading was recorded.
    pub provider_account_id: ProviderAccountId,
    /// The account's credential generation seen with the turn.
    pub credential_generation: CredentialGeneration,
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
    /// The provider's id of the request the row belongs to, shared by every row of that request;
    /// absent where the provider names none.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "BoundedText<1, EVENT_FIELD_MAX_LEN>")]
    pub request_key: Option<BoundedText<1, EVENT_FIELD_MAX_LEN>>,
    /// The speed tier the request ran at, in the provider's word; absent where it gave none.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "BoundedText<1, EVENT_FIELD_MAX_LEN>")]
    pub speed: Option<BoundedText<1, EVENT_FIELD_MAX_LEN>>,
    /// The region the request was processed in, in the driver's region word; absent for none.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "BoundedText<1, EVENT_FIELD_MAX_LEN>")]
    pub processing_region: Option<BoundedText<1, EVENT_FIELD_MAX_LEN>>,
    /// The part of `cacheWriteTokens` written at the longer cache lifetime; absent where the
    /// provider gave no split.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "SafeInt<0>")]
    pub cache_write_extended_tokens: Option<SafeInt<0>>,
    /// The web searches the request ran.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "SafeInt<0>")]
    pub web_search_requests: Option<SafeInt<0>>,
    /// The speed tier the reading's thread declared when the reading was taken, which prices the
    /// requests of helpers that thread spawned; absent where none was declared.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "BoundedText<1, EVENT_FIELD_MAX_LEN>")]
    pub thread_speed: Option<BoundedText<1, EVENT_FIELD_MAX_LEN>>,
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
    /// The sighting the row was priced from, where its provider sees one request more than once;
    /// a later sighting of the same request marks this row's record and is passed over.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "UsageSighting")]
    pub sighting: Option<UsageSighting>,
}

/// One sighting of a provider's request: the key two sightings of one request share, which
/// source saw it, and that source's own id of the request where it has one.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct UsageSighting {
    /// The key every sighting of the request carries alike.
    pub match_key: BoundedText<1, EVENT_FIELD_MAX_LEN>,
    /// The source that saw the request.
    pub source: UsageSightingSource,
    /// The source's own id of the request; absent where the source names none.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "BoundedText<1, EVENT_FIELD_MAX_LEN>")]
    pub sighting_key: Option<BoundedText<1, EVENT_FIELD_MAX_LEN>>,
}

/// Where a provider's request was seen: its live stream, its usage export, or a file it wrote;
/// converts to its wire word.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, IntoStaticStr)]
#[serde(rename_all = "camelCase")]
#[strum(serialize_all = "camelCase")]
pub enum UsageSightingSource {
    /// The provider's live stream.
    Stream,
    /// The provider's usage export.
    Export,
    /// A file the provider wrote.
    File,
}

/// Where a priced request's figure came from; converts to its wire word.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, IntoStaticStr)]
#[serde(rename_all = "camelCase")]
#[strum(serialize_all = "camelCase")]
pub enum UsageCostSource {
    /// The provider's own figure.
    ProviderReported,
    /// The price list's exact rates for the model, applied to the request's full breakdown.
    DerivedExact,
}

/// One token event's share of a priced request: the `usage.tokenCount.recorded` event and its
/// figure in whole millionths of a US dollar.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct UsagePricedEvent {
    /// The token event's id.
    pub event_id: FreeFormText<EVENT_FIELD_MAX_LEN>,
    /// Its share of the request's price.
    pub cost_usd_micros: UsdMicros,
}

/// The `usage.cost.updated` payload: one priced request on one account, priced once and never
/// again; `costUsdMicros` is the sum of `pricedEvents`' figures.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
#[schemars(extend("dependentRequired" = epoch_stamp_dependent_required()))]
pub struct UsageCostUpdatedPayload {
    /// The session.
    pub session_id: SessionId,
    /// The run every one of the account's rows of the request was counted toward; absent where
    /// they name different runs or none. Each row's own run is on the token event `pricedEvents`
    /// names.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "RunId")]
    pub run_id: Option<RunId>,
    /// The request's price on the account in whole millionths of a US dollar: the sum of
    /// `pricedEvents`' figures.
    pub cost_usd_micros: UsdMicros,
    /// Where the figure came from.
    pub cost_source: UsageCostSource,
    /// The account's token events of the request, each with its share of the figure.
    pub priced_events: BoundedVec<UsagePricedEvent, 1, { usize::MAX }>,
    /// The model the request was priced at.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "FreeFormText<EVENT_FIELD_MAX_LEN>")]
    pub model_id: Option<FreeFormText<EVENT_FIELD_MAX_LEN>>,
    /// The helper every one of the account's rows of the request was attributed to; absent where
    /// they name different helpers or none. Each row's own helper is on the token event
    /// `pricedEvents` names.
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

/// The `usage.contextWindow.updated` payload: the context window's reading. The two counts
/// travel together, absent only where the provider gave none (a bare signal that the window is
/// exceeded), and are never estimated.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
#[schemars(extend("dependentRequired" = window_dependent_required()))]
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
    /// The tokens the conversation uses; comes with `windowMaxTokens`.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "SafeInt<0>")]
    #[garde(custom(|used: &Option<SafeInt<0>>, (): &()| {
        check_window_counts(used.is_some(), self.window_max_tokens.is_some())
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

/// One window of an account's whole set of quota readings: its limit, absent naming the default
/// limit, and what names the window within it, its length in minutes or, where the provider sent
/// none, its label.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct UsageRateLimitWindowKey {
    /// Which of the account's limits the window belongs to; absent names the default limit.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "BoundedText<1, EVENT_FIELD_MAX_LEN>")]
    pub limit_id: Option<BoundedText<1, EVENT_FIELD_MAX_LEN>>,
    /// The window's length in minutes; absent where the provider sent none.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "SafeSignedInt")]
    pub window_mins: Option<SafeSignedInt>,
    /// The window's label, which names a window the provider sent with no length.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "FreeFormText<PROVIDER_QUOTA_LABEL_MAX_LEN>")]
    pub label: Option<FreeFormText<PROVIDER_QUOTA_LABEL_MAX_LEN>>,
}

/// The `limitId` of an account limit scoped to one model: the limit's kind, a colon, then the
/// model's display name, as in `weekly_scoped:Opus`, so every reader of one window keys it alike.
#[must_use]
pub fn compose_scoped_limit_id(kind: &str, model_display_name: &str) -> String {
    format!("{kind}:{model_display_name}")
}

/// A quota reading or the account's explicit empty set, recorded on the machine's sentinel
/// session. The envelope's `occurredAt` is when the quota was read.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
#[schemars(extend("allOf" = [{
    "if": { "required": ["wholeSet"], "properties": {
        "wholeSet": { "type": "array", "maxItems": 0 }
    }},
    "then": { "properties": { "usedPercent": false, "limitId": false,
        "windowMins": false, "label": false, "resetsAt": false }},
    "else": { "required": ["usedPercent"] }
}]))]
pub struct UsageRateLimitUpdatedPayload {
    /// The provider.
    pub provider: ProviderId,
    /// The account the quota belongs to.
    pub provider_account_id: ProviderAccountId,
    /// The account's credential generation when the reading was taken, so a reading from before a
    /// sign-in again reads as stale.
    pub credential_generation: CredentialGeneration,
    /// Which of the account's limits this is; absent names the default limit.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "BoundedText<1, EVENT_FIELD_MAX_LEN>")]
    pub limit_id: Option<BoundedText<1, EVENT_FIELD_MAX_LEN>>,
    /// The quota's window in minutes as the provider gave it, absent where it gave none; a reader
    /// drops a window at or below zero.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "SafeSignedInt")]
    pub window_mins: Option<SafeSignedInt>,
    /// The window's label, present on a window the provider sent with no length, which it names;
    /// a reader drops a window with neither.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "FreeFormText<PROVIDER_QUOTA_LABEL_MAX_LEN>")]
    pub label: Option<FreeFormText<PROVIDER_QUOTA_LABEL_MAX_LEN>>,
    /// The provider's percentage. Only an empty whole set carries no window.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "Number")]
    #[garde(custom(|used: &Option<Number>, (): &()| {
        let empty = self.whole_set.as_ref().is_some_and(Vec::is_empty);
        if empty == used.is_some() || (empty && (self.limit_id.is_some()
            || self.window_mins.is_some() || self.label.is_some() || self.resets_at.is_some())) {
            return Err(garde::Error::new("only an empty quota set omits the window"));
        }
        Ok(())
    }))]
    pub used_percent: Option<Number>,
    /// When the window resets, absent when the provider did not say.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "WireInstant")]
    #[garde(dive)]
    pub resets_at: Option<WireInstant>,
    /// A complete read retires omitted windows. An empty list retires them all.
    /// A sparse turn update omits this field.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "Vec<UsageRateLimitWindowKey>")]
    pub whole_set: Option<Vec<UsageRateLimitWindowKey>>,
}

/// Why a provider retried a request mid-run, in the vocabulary every provider's retry is read
/// into; `unknown` holds a cause the provider names that the vocabulary lacks.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum ApiRetryErrorKind {
    /// The credentials were refused.
    AuthenticationFailed,
    /// The organization does not allow this sign-in.
    OauthOrgNotAllowed,
    /// The account's billing refused the request.
    BillingError,
    /// A rate limit was hit.
    RateLimit,
    /// The provider was overloaded.
    Overloaded,
    /// The request was refused as invalid.
    InvalidRequest,
    /// The model was not found.
    ModelNotFound,
    /// The provider's server failed.
    ServerError,
    /// The reply reached its output token limit.
    MaxOutputTokens,
    /// The account is on hold.
    AccountOnHold,
    /// The account must be verified before it is used again.
    VerificationRequired,
    /// The cloud provider's credentials were refused.
    CloudCredentialError,
    /// A cause the vocabulary lacks.
    Unknown,
}

/// The `usage.apiRequest.retried` payload: the provider retried a request mid-run, so trouble with
/// the account, its billing or its rate limits shows rather than passing in silence. It takes the
/// epoch stamp.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
#[schemars(extend("dependentRequired" = epoch_stamp_dependent_required()))]
pub struct UsageApiRequestRetriedPayload {
    /// The session.
    pub session_id: SessionId,
    /// The run whose request was retried.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "RunId")]
    pub run_id: Option<RunId>,
    /// The provider.
    pub provider: ProviderId,
    /// Why the request was retried.
    pub error_kind: ApiRetryErrorKind,
    /// How long the provider waits before the retry, in milliseconds.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "SafeInt<0>")]
    pub retry_delay_ms: Option<SafeInt<0>>,
    /// Which attempt the retry is, as the provider counts them.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "SafeInt<0>")]
    pub attempt: Option<SafeInt<0>>,
    /// The execution epoch a late row is attributed to; comes with `sourcePosition` and `runId`.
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

/// The `session.context.compacted` payload: the provider shrank the session's conversation
/// context, and no stored event changed. `runId` names the run where one held the turn the
/// compaction ran in; `summary` is the summary the provider kept, in its own words and unchanged.
/// It takes the epoch stamp only with its run.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
#[schemars(extend("dependentRequired" = epoch_stamp_dependent_required()))]
pub struct SessionContextCompactedPayload {
    /// The session.
    pub session_id: SessionId,
    /// The run whose turn the compaction ran in, absent where no run held it.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "RunId")]
    pub run_id: Option<RunId>,
    /// The provider.
    pub provider: ProviderId,
    /// The tokens the context held before the compaction.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "SafeInt<0>")]
    pub pre_compaction_tokens: Option<SafeInt<0>>,
    /// The tokens the context holds after it; when present it replaces the session's last
    /// used-tokens reading.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "SafeInt<0>")]
    pub post_compaction_tokens: Option<SafeInt<0>>,
    /// The summary the provider kept, absent when it kept none.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "FreeFormText<{ usize::MAX }>")]
    pub summary: Option<FreeFormText<{ usize::MAX }>>,
    /// The execution epoch a late row is attributed to; comes with `sourcePosition` and `runId`.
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

/// How long a provider's move onto another model holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum ModelRerouteScope {
    /// This turn.
    Turn,
    /// The rest of the session.
    Session,
    /// One helper's response: a subagent's, a side question's or a background fork's.
    Local,
}

/// Why the provider moved a turn onto another model.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum ModelRerouteCause {
    /// The provider's safety check.
    Safety,
    /// The model was not available.
    ModelUnavailable,
    /// The model was blocked for the account.
    ModelBlocked,
    /// The account ran out of credits.
    OutOfCredits,
}

/// The `agent.turn.rerouted` payload: the provider moved a turn onto another model and the turn
/// went on. `sentence`, `explanation` and `safetyCategory` are the provider's own. It takes the
/// epoch stamp.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
#[schemars(extend("dependentRequired" = epoch_stamp_dependent_required()))]
pub struct AgentTurnReroutedPayload {
    /// The session.
    pub session_id: SessionId,
    /// The run whose turn moved.
    pub run_id: RunId,
    /// The agent whose turn moved.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "AgentId")]
    pub agent_id: Option<AgentId>,
    /// The model the turn was asked of.
    pub from_model: FreeFormText<EVENT_FIELD_MAX_LEN>,
    /// The model the turn ran on, and the model it is priced at; a session-long move makes it the
    /// model the session runs on, so it takes a model id's bound.
    pub to_model: ProviderToken,
    /// How long the move holds.
    pub scope: ModelRerouteScope,
    /// The provider's own sentence, absent when it sent none.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "FreeFormText<PROVIDER_FAILURE_DETAIL_MAX_LEN>")]
    pub sentence: Option<FreeFormText<PROVIDER_FAILURE_DETAIL_MAX_LEN>>,
    /// The provider's explanation, shown as sent.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "FreeFormText<PROVIDER_FAILURE_DETAIL_MAX_LEN>")]
    pub explanation: Option<FreeFormText<PROVIDER_FAILURE_DETAIL_MAX_LEN>>,
    /// Why the provider moved the turn.
    pub cause: ModelRerouteCause,
    /// The provider's open safety category, such as `cyber` or `bio`.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "FreeFormText<EVENT_FIELD_MAX_LEN>")]
    pub safety_category: Option<FreeFormText<EVENT_FIELD_MAX_LEN>>,
    /// The execution epoch a late row is attributed to; comes with `sourcePosition`.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "SourceEpoch")]
    #[garde(custom(|epoch: &Option<SourceEpoch>, (): &()| {
        check_epoch_stamp(*epoch, self.source_position, true)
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

/// Refuses one window count without the other.
fn check_window_counts(has_used: bool, has_max: bool) -> garde::Result {
    if has_used == has_max {
        Ok(())
    } else {
        Err(garde::Error::new(
            "windowUsedTokens and windowMaxTokens travel together",
        ))
    }
}

/// The context window reading's `dependentRequired`: the epoch stamp's pairs and the two counts.
fn window_dependent_required() -> Value {
    let mut dependent_required = epoch_stamp_dependent_required();
    if let Value::Object(members) = &mut dependent_required {
        members.insert(
            "windowUsedTokens".to_owned(),
            serde_json::json!(["windowMaxTokens"]),
        );
        members.insert(
            "windowMaxTokens".to_owned(),
            serde_json::json!(["windowUsedTokens"]),
        );
    }
    dependent_required
}

/// The TypeScript module of the usage telemetry payloads.
pub(crate) const TYPESCRIPT_MODULE: TypeScriptModule = TypeScriptModule {
    path: "event/usage",
    doc: "The payloads of the usage telemetry events: the three metered readings, an account's \
          quota snapshot, a provider's retry, a compaction of a session's conversation, and the \
          provider's move of a turn onto another model.",
    definitions: &[
        Definition::read::<UsageContainment>(),
        Definition::read::<UsageBillingTurn>(),
        Definition::read::<UsageTokenCountRecordedPayload>(),
        Definition::read::<UsageSighting>(),
        Definition::read::<UsageSightingSource>(),
        Definition::read::<UsageCostSource>(),
        Definition::read::<UsagePricedEvent>(),
        Definition::read::<UsageCostUpdatedPayload>(),
        Definition::read::<UsageContextWindowUpdatedPayload>(),
        Definition::read::<UsageRateLimitWindowKey>(),
        Definition::read::<UsageRateLimitUpdatedPayload>(),
        Definition::read::<ApiRetryErrorKind>(),
        Definition::read::<UsageApiRequestRetriedPayload>(),
        Definition::read::<SessionContextCompactedPayload>(),
        Definition::read::<ModelRerouteScope>(),
        Definition::read::<ModelRerouteCause>(),
        Definition::read::<AgentTurnReroutedPayload>(),
    ],
    constants: &[],
    method_tables: &[],
};
