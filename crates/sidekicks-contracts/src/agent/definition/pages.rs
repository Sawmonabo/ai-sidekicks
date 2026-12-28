//! Each registry revision or one-shot result is read through its owning subscription.
//! A page can split a JSON line anywhere, including within a UTF-8 character.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::requests::{
    AgentDefinitionCreateRequest, AgentDefinitionImportRequest, AgentDefinitionUpdateRequest,
    SkippedImportFile,
};
use super::{AgentDefinitionId, AgentDefinitionListEntry};
use crate::jsonrpc::page::PAGE_MAX_BYTES;
use crate::jsonrpc::streaming::SubscriptionId;
use crate::wire::attachment::Bytes;
use crate::wire::instant::WireInstant;
use crate::wire::integer::SafeInt;

/// A watch delivers snapshots. A delivery reserves the result of exactly one call.
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate,
)]
#[serde(tag = "mode", rename_all = "camelCase", deny_unknown_fields)]
pub enum AgentDefinitionSubscribeRequest {
    /// Start with the full registry and follow changes.
    Watch {},
    /// Hold one list, creation, update or import until its caller has read it.
    Delivery {},
}

/// Select the acknowledged one-shot subscription that will own this list.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct AgentDefinitionListRequest {
    /// The reservation on the calling connection.
    pub subscription_id: SubscriptionId,
}

macro_rules! operation {
    ($name:ident, $request:ty) => {
        /// Reserve delivery before applying the enclosed request.
        #[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema, garde::Validate)]
        #[serde(rename_all = "camelCase", deny_unknown_fields)]
        #[garde(allow_unvalidated)]
        pub struct $name {
            /// The one-shot subscription on the calling connection.
            pub subscription_id: SubscriptionId,
            /// The complete logical input.
            #[garde(dive)]
            pub request: $request,
        }
    };
}

operation!(AgentDefinitionCreateCall, AgentDefinitionCreateRequest);
operation!(AgentDefinitionUpdateCall, AgentDefinitionUpdateRequest);
operation!(AgentDefinitionImportCall, AgentDefinitionImportRequest);

/// A frozen result, including the availability of each independent usage reading.
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate,
)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct AgentDefinitionReceipt {
    /// The subscription that owns this result.
    pub subscription_id: SubscriptionId,
    /// A zero-based revision within this subscription.
    pub sequence: SafeInt<0>,
    /// Number of newline-terminated records. Zero requires no page calls.
    pub item_count: SafeInt<0>,
    /// A successful workflow count can contain no records.
    pub workflow_usage: bool,
    /// A successful run-history reading can contain no records.
    pub last_used_at: bool,
}

/// The next contiguous span. A consumed or foreign position cannot select a result.
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate,
)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct AgentDefinitionPageRequest {
    /// The live subscription on this connection.
    pub subscription_id: SubscriptionId,
    /// The receipt's revision.
    pub sequence: SafeInt<0>,
    /// Number of bytes already consumed for this result.
    pub offset: SafeInt<0>,
}

/// A bounded piece of the UTF-8 JSON lines encoded from [`AgentDefinitionItem`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct AgentDefinitionPageResponse {
    /// The next bytes in order, with LF after every item including the last.
    pub data: Bytes<1, PAGE_MAX_BYTES>,
    /// Whether another page remains in this revision.
    pub more: bool,
}

/// One complete line of the selected result, before splitting into byte pages.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
#[garde(allow_unvalidated)]
pub enum AgentDefinitionItem {
    /// In original registry or import order, or the single committed edit.
    Definition {
        /// Exact saved row.
        #[garde(dive)]
        definition: Box<AgentDefinitionListEntry>,
    },
    /// One skipped import file.
    Skipped {
        /// The original file name and reason.
        file: SkippedImportFile,
    },
    /// One workflow count in the frozen reading.
    WorkflowUsage {
        /// The saved agent.
        definition_id: AgentDefinitionId,
        /// Number of workflows using it.
        count: SafeInt<0>,
    },
    /// One last-use time in the frozen reading.
    LastUsedAt {
        /// The saved agent.
        definition_id: AgentDefinitionId,
        /// Latest recorded use.
        #[garde(dive)]
        at: WireInstant,
    },
}
