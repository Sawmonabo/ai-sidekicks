//! The answer to a person's compaction of a session's conversation, composed by the daemon from
//! the wait's own end: applied, refused before anything was sent, or failed after it was sent.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::provider::driver::length_limits::PROVIDER_FAILURE_DETAIL_MAX_LEN;
use crate::typescript::{Definition, TypeScriptModule};
use crate::wire::text::FreeFormText;

/// Why a compaction was refused before anything was sent.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
#[schemars(inline)]
pub enum CompactionRefusal {
    /// The provider's own command list for this session lacks the command.
    CommandAbsent,
    /// The session never ran, so no provider conversation exists.
    NoConversation,
}

/// Why a compaction that was sent did not compact.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
#[schemars(inline)]
pub enum CompactionFailure {
    /// The provider's process ended before its compaction came.
    BindingLost,
    /// The provider's mechanism errored.
    ProviderError,
    /// The provider ended the compaction's turn without compacting.
    NotCompacted,
    /// The provider ran the command and found nothing to compact.
    NothingToCompact,
}

/// The answer to `session.context.compact`: `applied` only after the provider's compaction was
/// seen, `refused` when nothing was sent, `failed` when it was sent and nothing was compacted.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(
    tag = "status",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
#[garde(allow_unvalidated)]
pub enum SessionContextCompactResponse {
    /// The provider compacted.
    Applied {},
    /// Nothing was sent.
    Refused {
        /// Why.
        reason: CompactionRefusal,
    },
    /// It was sent and the provider did not compact.
    Failed {
        /// Why.
        reason: CompactionFailure,
        /// The provider's own words where it gave a reason, its framing taken off by the driver.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "FreeFormText<PROVIDER_FAILURE_DETAIL_MAX_LEN>")]
        detail: Option<FreeFormText<PROVIDER_FAILURE_DETAIL_MAX_LEN>>,
    },
}

/// The TypeScript module of a compaction's answer.
pub(crate) const TYPESCRIPT_MODULE: TypeScriptModule = TypeScriptModule {
    path: "provider/driver/compaction",
    doc: "The answer to a person's compaction of a session's conversation, composed by the daemon \
          from the wait's own end: applied, refused before anything was sent, or failed after it \
          was sent.",
    definitions: &[Definition::read::<SessionContextCompactResponse>()],
    constants: &[],
    method_tables: &[],
};
