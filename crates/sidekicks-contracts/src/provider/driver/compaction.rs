//! The answer to a person's compaction of a session's conversation, composed by the daemon from
//! the wait's own end: applied, held behind a running turn, refused before anything was sent, or
//! failed once sent or once its write failed; the driver's own answer, which is never held; and
//! the refused or failed end alone, which a held compaction's queue item reads as when it did not
//! compact.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::provider::driver::length_limits::PROVIDER_FAILURE_DETAIL_MAX_LEN;
use crate::run::queue::QueueItemId;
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

/// Why a compaction that was sent, or whose write failed, did not compact.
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

/// Declares one compaction answer tagged on `status`: the arms its declaration names, then the two
/// every answer that did not compact ends in, `refused` with nothing sent and `failed` once sent or
/// once its write failed.
macro_rules! compaction_answer {
    ($(#[doc = $doc:literal])+ $name:ident { $($arms:tt)* }) => {
        $(#[doc = $doc])+
        #[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
        #[serde(
            tag = "status",
            rename_all = "camelCase",
            rename_all_fields = "camelCase",
            deny_unknown_fields
        )]
        #[garde(allow_unvalidated)]
        pub enum $name {
            $($arms)*
            /// Nothing was sent.
            Refused {
                /// Why.
                reason: CompactionRefusal,
            },
            /// It was sent, or its write failed, and the provider did not compact.
            Failed {
                /// Why.
                reason: CompactionFailure,
                /// The provider's own words where it gave a reason, its framing taken off by the
                /// driver.
                #[serde(
                    default,
                    skip_serializing_if = "Option::is_none",
                    deserialize_with = "crate::wire::present"
                )]
                #[schemars(with = "FreeFormText<PROVIDER_FAILURE_DETAIL_MAX_LEN>")]
                detail: Option<FreeFormText<PROVIDER_FAILURE_DETAIL_MAX_LEN>>,
            },
        }
    };
}

compaction_answer! {
    /// The answer to `session.context.compact`: `applied` only after the provider's compaction was
    /// seen, `held` when it waits on the lead's queue for the running turn's end, `refused` when
    /// nothing was sent, `failed` when it was sent, or its write failed, and nothing was compacted.
    SessionContextCompactResponse {
        /// The provider compacted.
        Applied {},
        /// The compaction waits on the lead's queue as its item, and runs once the turn before it
        /// ends; its item says how it ended.
        Held {
            /// The waiting item.
            queue_item_id: QueueItemId,
        },
    }
}

compaction_answer! {
    /// A driver's answer to a compaction it was asked to make: the person's answer without `held`,
    /// which only the queue gives.
    CompactionAnswer {
        /// The provider compacted.
        Applied {},
    }
}

compaction_answer! {
    /// How a compaction that did not compact ended, as the answer's own `refused` and `failed`
    /// arms say it: what a held compaction's item reads once its compaction was refused or failed.
    CompactionNotApplied {}
}

impl From<CompactionAnswer> for SessionContextCompactResponse {
    fn from(answer: CompactionAnswer) -> Self {
        match answer {
            CompactionAnswer::Applied {} => Self::Applied {},
            CompactionAnswer::Refused { reason } => Self::Refused { reason },
            CompactionAnswer::Failed { reason, detail } => Self::Failed { reason, detail },
        }
    }
}

/// The TypeScript module of a compaction's answer.
pub(crate) const TYPESCRIPT_MODULE: TypeScriptModule = TypeScriptModule {
    path: "provider/driver/compaction",
    doc: "The answer to a person's compaction of a session's conversation, composed by the daemon \
          from the wait's own end: applied, held behind a running turn, refused before anything \
          was sent, or failed once sent or once its write failed; and the refused or failed end \
          alone, which a held compaction's queue item reads as when it did not compact.",
    definitions: &[
        Definition::read::<SessionContextCompactResponse>(),
        Definition::read::<CompactionNotApplied>(),
    ],
    constants: &[],
    method_tables: &[],
};
