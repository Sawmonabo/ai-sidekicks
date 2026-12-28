//! The choices the host permits for the current account, project and reviewed commit.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::wire::text::NonEmptyText;

/// How the host integrates the change.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum MergeMethod {
    /// Create a merge commit.
    Merge,
    /// Combine the changes in one commit.
    Squash,
    /// Replay commits onto the target branch.
    Rebase,
    /// Advance the target without a merge commit.
    FastForward,
}

/// One expressly confirmed action. Canceling never submits a new merge.
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate,
)]
#[serde(tag = "type", rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub enum MergeAction {
    /// Merge the reviewed commit now.
    Merge {
        /// The confirmed method.
        method: MergeMethod,
    },
    /// Let the host merge when the remaining conditions are met.
    EnableAutoMerge {
        /// The confirmed method.
        method: MergeMethod,
    },
    /// Withdraw the host's pending auto-merge.
    CancelAutoMerge {
        /// The pending method shown at confirmation.
        method: MergeMethod,
    },
}

/// Available methods and pending host state. An empty list grants no action.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct MergeOptions {
    /// Methods available now.
    pub methods: Vec<MergeMethod>,
    /// Methods available through the host's auto-merge.
    pub auto_methods: Vec<MergeMethod>,
    /// Whether auto-merge is already enabled.
    pub auto_merge: bool,
    /// The pending method, when the host reports one.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "MergeMethod")]
    pub auto_method: Option<MergeMethod>,
    /// Whether this account can withdraw the pending auto-merge.
    pub can_cancel: bool,
    /// Outstanding host requirements.
    pub blockers: Vec<NonEmptyText>,
}
