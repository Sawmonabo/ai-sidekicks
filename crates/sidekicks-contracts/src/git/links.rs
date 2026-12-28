//! Persistent relationships between sessions and hosted change requests.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::git::hosting::{ChangeRequestIdentity, MergeAction, ReviewContext};
use crate::git::shared::{ChangeRequestNumber, HostingAddress};
use crate::repo::git_reads::GitObjectId;
use crate::repo::mount::RepoMountId;
use crate::session::id::SessionId;
use crate::typescript::{Definition, TypeScriptModule};
use crate::wire::text::NonEmptyText;

/// The person's delivery choice for one relationship.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum RequestWatch {
    /// No background reads.
    #[default]
    Off,
    /// Notify only.
    Notify,
    /// Queue eligible updates for the session's agent.
    FollowUp,
}

/// What to do with an eligible managed worktree after a confirmed merge.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum RequestCleanup {
    /// Offer removal.
    #[default]
    Ask,
    /// Keep this worktree.
    Keep,
    /// Remove only after the worktree service verifies its safety.
    Remove,
}

/// Physical removal is final. A retained worktree can be checked again on request.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "camelCase", deny_unknown_fields)]
pub enum RequestCleanupResult {
    /// The managed tree is still present.
    Kept {
        /// Why removal did not proceed.
        reason: NonEmptyText,
    },
    /// Cleanup started, but the original checkout may only be partially present.
    Incomplete {
        /// What to inspect before retrying.
        reason: NonEmptyText,
    },
    /// Physical cleanup completed.
    Removed {},
}

/// The relationship alone. Current request details come from the hosting service.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct ChangeRequestLink {
    /// The host, repository and request.
    pub request: ChangeRequestIdentity,
    /// The saved delivery preference.
    pub watch: RequestWatch,
    /// Whether delivery must be resumed after an access or ownership change.
    pub paused: bool,
    /// The cleanup preference, separate from permission to merge.
    pub cleanup: RequestCleanup,
    /// Whether the hosting service confirmed a merge.
    pub merged: bool,
    /// The reason the worktree was retained, or the result of removing it.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "RequestCleanupResult")]
    pub cleanup_result: Option<RequestCleanupResult>,
}

/// The address the person pasted or a number in one unambiguous repository.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "camelCase", deny_unknown_fields)]
pub enum ChangeRequestTarget {
    /// An explicit request on a configured hosting service.
    Url {
        /// The request page.
        url: HostingAddress,
    },
    /// A request number relative to the session.
    Number {
        /// The host's request number.
        number: ChangeRequestNumber,
    },
}

/// Link a verified request to one session.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct GitChangeRequestLinkRequest {
    /// The session receiving the link.
    pub session_id: SessionId,
    /// The selection to verify.
    pub target: ChangeRequestTarget,
}

/// Remove only this session's relationship.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct GitChangeRequestUnlinkRequest {
    /// The session losing the link.
    pub session_id: SessionId,
    /// The exact target.
    pub request: ChangeRequestIdentity,
}

/// A change to one preference cannot overwrite another window's independent choice.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum ChangeRequestPreference {
    /// Start or resume watching under the hosting identity shown in Review.
    Watch {
        /// The account and permanent request identities shown to the person.
        review_context: ReviewContext,
        /// Whether updates may also start work in the session.
        follow_up: bool,
    },
    /// Revoke permission locally, even without access to the host.
    StopWatching {},
    /// Set the cleanup preference separately from watch consent.
    Cleanup {
        /// The choice for a confirmed merge.
        value: RequestCleanup,
        /// Required for new removal consent. A retry can use the original identity.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "ReviewContext")]
        review_context: Option<ReviewContext>,
    },
}

/// Change one preference for an existing relationship.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct GitChangeRequestConfigureRequest {
    /// The session.
    pub session_id: SessionId,
    /// The exact target.
    pub request: ChangeRequestIdentity,
    /// The preference the person changed.
    pub change: ChangeRequestPreference,
}

/// Every stored relationship for this session.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct GitChangeRequestLinksResponse {
    /// Explicit and automatically linked requests, each once.
    pub links: Vec<ChangeRequestLink>,
}

/// Review supplies an exact identity. Search may match the same number in several repositories.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub enum GitChangeRequestSessionsRequest {
    /// The exact target.
    Request(ChangeRequestIdentity),
    /// A URL or number typed into session search.
    Target(ChangeRequestTarget),
}

/// A local reverse lookup, independent of the current checkout and host access.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub enum GitChangeRequestSessionsResponse {
    /// Directory keys for Review's exact request.
    SessionIds(Vec<SessionId>),
    /// One group per linked request found by session search.
    Matches(Vec<ChangeRequestSessions>),
}

/// Keep similarly numbered requests distinct when they share one or more sessions.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ChangeRequestSessions {
    /// The canonical request to open.
    pub request: ChangeRequestIdentity,
    /// Locally available linked sessions.
    pub session_ids: Vec<SessionId>,
}

/// Attached projects that can supply this request or identify sessions on its source branch.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct GitChangeRequestProjectsRequest {
    /// The request in the target repository.
    pub request: ChangeRequestIdentity,
    /// The host-reported source repository, absent for a missing fork.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "NonEmptyText")]
    pub head_repository: Option<NonEmptyText>,
}

/// An attached Git folder matching the source, the target or both.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ChangeRequestProject {
    /// Identifies one attachment, even if a folder has since moved.
    pub repo_mount_id: RepoMountId,
    /// The preferred remote identifies the source repository.
    pub is_source: bool,
    /// A remote identifies the target repository used for review and first send.
    pub is_target: bool,
    /// The target project's root checkout tip, absent unless positively identified.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "GitObjectId")]
    pub checkout_head: Option<GitObjectId>,
}

/// Matching attached folders from a local read that never starts a stopped distribution.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct GitChangeRequestProjectsResponse {
    /// Checked attachments only.
    pub projects: Vec<ChangeRequestProject>,
}

/// One explicitly confirmed hosting action on the reviewed head.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct GitChangeRequestMergeRequest {
    /// The session performing this action.
    pub session_id: SessionId,
    /// The exact request.
    pub request: ChangeRequestIdentity,
    /// The head reviewed by the person.
    pub head_commit_id: GitObjectId,
    /// The account, target and request identity shown during confirmation.
    pub review_context: ReviewContext,
    /// Merge, enable automatic merge, or cancel it.
    pub action: MergeAction,
}

/// TypeScript definitions for request relationships and actions.
pub(crate) const TYPESCRIPT_MODULE: TypeScriptModule = TypeScriptModule {
    path: "git/links",
    doc: "Stored relationships between sessions and change requests.",
    definitions: &[
        Definition::read::<RequestWatch>(),
        Definition::read::<RequestCleanup>(),
        Definition::read::<RequestCleanupResult>(),
        Definition::read::<ChangeRequestLink>(),
        Definition::read::<ChangeRequestTarget>(),
        Definition::read::<GitChangeRequestLinkRequest>(),
        Definition::read::<GitChangeRequestUnlinkRequest>(),
        Definition::read::<ChangeRequestPreference>(),
        Definition::read::<GitChangeRequestConfigureRequest>(),
        Definition::read::<GitChangeRequestLinksResponse>(),
        Definition::read::<GitChangeRequestSessionsRequest>(),
        Definition::read::<ChangeRequestSessions>(),
        Definition::read::<GitChangeRequestSessionsResponse>(),
        Definition::read::<ChangeRequestProject>(),
        Definition::read::<GitChangeRequestProjectsRequest>(),
        Definition::read::<GitChangeRequestProjectsResponse>(),
        Definition::read::<GitChangeRequestMergeRequest>(),
    ],
    constants: &[],
    method_tables: &[],
};
