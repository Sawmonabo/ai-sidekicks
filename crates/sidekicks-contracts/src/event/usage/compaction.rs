//! Evidence attached to a single reduction of a provider conversation's context.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::event::envelope::{
    SourceEpoch, SourcePosition, check_epoch_stamp, epoch_stamp_dependent_required,
};
use crate::provider::id::ProviderId;
use crate::release_manifest::Sha256Hex;
use crate::run::id::RunId;
use crate::session::id::SessionId;
use crate::wire::integer::SafeInt;
use crate::wire::text::FreeFormText;

/// How the provider says this compaction began.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum CompactionTrigger {
    /// The provider reduced context automatically.
    Auto,
    /// An explicit compaction request.
    Manual,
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
    /// Stable digest of the provider occurrence within this conversation, when recoverable.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "Sha256Hex")]
    pub provider_occurrence: Option<Sha256Hex>,
    /// What prompted compaction, when the provider identifies it.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "CompactionTrigger")]
    pub trigger: Option<CompactionTrigger>,
    /// Elapsed time in milliseconds measured by the provider.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "SafeInt<0>")]
    pub duration_ms: Option<SafeInt<0>>,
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
