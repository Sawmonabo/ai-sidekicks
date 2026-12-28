//! Worktree event payloads beyond the shared lifecycle payload: a worktree created and retired, a
//! session swept back to the repository root, and a session's branch changed.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::free_form_string::FILE_PATH_MAX_LEN;
use crate::git::shared::GitRefName;
use crate::repo::mount::{RepoMountId, lifecycle_payload};
use crate::session::id::SessionId;
use crate::typescript::{Definition, TypeScriptModule};
use crate::wire::text::FreeFormText;
use crate::wire::{NullableSchema, True, nullable};
use crate::worktree::lifecycle::{RemovedWorktreeId, WorktreeId, WorktreeState};

lifecycle_payload! {
    /// `worktree.created`'s payload, naming on a put-back the kept copy the tree came from, so no
    /// event type of its own is needed.
    pub struct WorktreeCreatedPayload(WorktreeState) {
        /// The kept copy a put-back restored.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "RemovedWorktreeId")]
        pub restored_from: Option<RemovedWorktreeId>,
    }
}

lifecycle_payload! {
    /// The checkout Git actually made, including any suffix selected after a collision.
    pub struct WorktreeBoundPayload(WorktreeState) {
        /// The folder name at binding.
        pub name: FreeFormText<FILE_PATH_MAX_LEN>,
        /// The starting ref chosen for this checkout.
        pub base_ref: GitRefName,
    }
}

lifecycle_payload! {
    /// `worktree.retired`'s payload, naming the kept copy when the removal was a discard that kept
    /// one.
    pub struct WorktreeRetiredPayload(WorktreeState) {
        /// The last folder name. Cleaning up a failed creation has no bound tree to remove.
        #[serde(default, skip_serializing_if = "Option::is_none", deserialize_with = "crate::wire::present")]
        #[schemars(with = "FreeFormText<FILE_PATH_MAX_LEN>")]
        pub name: Option<FreeFormText<FILE_PATH_MAX_LEN>>,
        /// The kept copy.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "RemovedWorktreeId")]
        pub removed_worktree_id: Option<RemovedWorktreeId>,
    }
}

/// `session.sweptToCheckout`'s payload, appended to each session a removal moved back to the
/// repository root. It records a move, not a state change.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SessionSweptToCheckoutPayload {
    /// The session moved.
    pub session_id: SessionId,
    /// The mount whose root the session now works in: its own workspace's mount, which for a
    /// session of another mount of the repository is not the removed tree's.
    pub repo_mount_id: RepoMountId,
    /// The removed tree.
    pub worktree_id: WorktreeId,
    /// Present when the same removal cleared a pending working-folder move that pointed at it.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "True")]
    pub pending_move_cleared: Option<True>,
}

/// `session.branch.changed`'s payload: the branch a session's folder is on changed outside the app,
/// and the daemon wrote it back to the session's record; one is appended to each session standing
/// in that folder.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SessionBranchChangedPayload {
    /// The session.
    pub session_id: SessionId,
    /// The mount.
    pub repo_mount_id: RepoMountId,
    /// The tree, `null` for the repository's own checkout.
    #[serde(deserialize_with = "nullable")]
    #[schemars(with = "NullableSchema<WorktreeId>")]
    pub worktree_id: Option<WorktreeId>,
    /// The branch now, `null` while HEAD is detached.
    #[serde(deserialize_with = "nullable")]
    #[schemars(with = "NullableSchema<GitRefName>")]
    pub branch: Option<GitRefName>,
    /// The branch before, `null` while HEAD was detached.
    #[serde(deserialize_with = "nullable")]
    #[schemars(with = "NullableSchema<GitRefName>")]
    pub previous_branch: Option<GitRefName>,
}

/// The TypeScript module of worktree event payloads beyond the shared lifecycle payload.
pub(crate) const TYPESCRIPT_MODULE: TypeScriptModule = TypeScriptModule {
    path: "worktree/events",
    doc: "Worktree event payloads beyond the shared lifecycle payload: a worktree created and \
          retired, a session swept back to the repository root, and a session's branch changed.",
    definitions: &[
        Definition::read::<WorktreeCreatedPayload>(),
        Definition::read::<WorktreeBoundPayload>(),
        Definition::read::<WorktreeRetiredPayload>(),
        Definition::read::<SessionSweptToCheckoutPayload>(),
        Definition::read::<SessionBranchChangedPayload>(),
    ],
    constants: &[],
    method_tables: &[],
};
