//! The choices the host permits for the current account, project and reviewed commit.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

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

/// A host requirement with its own explanation or matching detail in Review.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum MergeBlocker {
    /// The current viewer needs permission to merge.
    Access,
    /// The author must mark the request ready.
    Draft,
    /// The target uses the host's merge queue.
    Queue,
    /// The branches conflict.
    Conflicts,
    /// A reviewer requested changes.
    RequestedChanges,
    /// Required approvals are missing.
    Approval,
    /// The source branch is behind the target.
    Behind,
    /// The protected branch has outstanding requirements.
    BranchRules,
    /// The host is evaluating its requirements.
    Evaluating,
    /// A merge is already in progress.
    Merging,
    /// The host is preparing a new comparison.
    PreparingDiff,
    /// The project's merge method could not be established.
    MergeMethod,
    /// The pipeline has not finished.
    PipelineRunning,
    /// The pipeline must pass.
    PipelineRequired,
    /// Open discussions must be resolved.
    Discussions,
    /// The host requires passing status checks.
    Checks,
    /// The source branch must be rebased.
    Rebase,
    /// Another request must merge first.
    Dependency,
    /// The host did not specify which requirements remain.
    Requirements,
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
    pub blockers: Vec<MergeBlocker>,
}
