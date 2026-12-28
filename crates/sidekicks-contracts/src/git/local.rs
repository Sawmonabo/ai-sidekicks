//! Local Git contracts for ship previews and progress, Generate, diffs of changes, branches,
//! requests and workflow runs, and the event that records a completed Git action.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::free_form_string::FilesystemPath;
use crate::git::hosting::{ChangeRequestSummary, GitHostKind, ReviewSubmitVerdict};
use crate::git::shared::{ChangeRequestNumber, GitRefName, GitShortObjectId, HostingAddress};
use crate::internal::branded::branded_uuid_id;
use crate::provider::driver::length_limits::PROVIDER_FAILURE_DETAIL_MAX_LEN;
use crate::release_manifest::Sha256Hex;
use crate::repo::git_reads::{
    GitDiffRange, GitObjectId, ProjectFileGap, ReviewCheckout, ReviewComparisonTag,
};
use crate::run::id::RunId;
use crate::session::draft::ProviderRefusedReason;
use crate::session::id::SessionId;
use crate::typescript::{Definition, TypeScriptModule};
use crate::wire::Never;
use crate::wire::instant::WireInstant;
use crate::wire::integer::SafeInt;
use crate::wire::list::BoundedVec;
use crate::wire::text::{FreeFormText, NonEmptyText};
use crate::workflow::run::id::WorkflowRunId;
use crate::workflow::run::snapshot::{WorkflowRunEpoch, WorkflowRunPauseNumber};
pub mod pages;
pub mod summary;

pub use pages::{DiffCommit, DiffCommitAgent, DiffFileStep};

branded_uuid_id! {
    /// One press, identified before submission so the same progress can be read on reconnect.
    GitActId
}

/// The half-finished git operations that stop a commit until they are ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum PendingGitOperationKind {
    /// A merge.
    Merge,
    /// A rebase.
    Rebase,
    /// A bisect.
    Bisect,
}

/// Where one command of a running act stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum GitActCommandState {
    /// Not run yet.
    Pending,
    /// Running.
    Running,
    /// Done.
    Done,
    /// Failed.
    Failed,
}

/// Why a changed file's contents cannot be shown.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum DiffFileUnreadableReason {
    /// The daemon may not read it.
    PermissionDenied,
    /// It is not a regular file.
    NotRegularFile,
}

/// The details of a `git.generateFailed` refusal: the provider's own words; nothing falls
/// back to another provider, model or account.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct GitGenerateFailedDetails {
    /// The provider's words.
    pub provider_failure_detail: FreeFormText<PROVIDER_FAILURE_DETAIL_MAX_LEN>,
}

/// The details of a `git.generateRefused` refusal: why, in the provider's own words; nothing
/// falls back to another provider, model or account.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct GitGenerateRefusedDetails {
    /// Why.
    pub reason: ProviderRefusedReason,
    /// The provider's words.
    pub provider_failure_detail: FreeFormText<PROVIDER_FAILURE_DETAIL_MAX_LEN>,
}

/// A half-finished merge, rebase or bisect, with the command that ends it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PendingGitOperation {
    /// The operation.
    pub kind: PendingGitOperationKind,
    /// The command that ends it.
    pub end_command: NonEmptyText,
}

/// The `git.branchContext.read` result: the branch's ship facts, which also carry what the
/// change-request form opens with.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct GitBranchContextReadResponse {
    /// The session's branch.
    pub head_branch: GitRefName,
    /// The branch it ships to.
    pub base_branch: GitRefName,
    /// The repository's default branch.
    pub default_branch: GitRefName,
    /// The subject and body of the branch tip seed the editable request.
    pub proposed_title: String,
    /// The branch tip's body.
    pub proposed_description: String,
    /// Whether there is a remote to push to or pull from.
    pub has_remote: bool,
    /// Its upstream.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "GitRefName")]
    pub upstream_ref: Option<GitRefName>,
    /// Uncommitted files.
    pub uncommitted_file_count: SafeInt<0>,
    /// Commits ahead of the base.
    pub ahead_of_base: SafeInt<0>,
    /// Commits behind the base.
    pub behind_base: SafeInt<0>,
    /// Commits not pushed.
    pub unpushed_commit_count: SafeInt<0>,
    /// The branch was never pushed, so opening a change request pushes it first.
    pub never_left_machine: bool,
    /// A half-finished operation.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "PendingGitOperation")]
    pub pending_operation: Option<PendingGitOperation>,
    /// The branch's change requests, newest first.
    #[garde(dive)]
    pub change_requests: Vec<ChangeRequestSummary>,
    /// The hosting service; absent where the daemon cannot say which service the remote is.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "GitHostKind")]
    pub host_kind: Option<GitHostKind>,
    /// When the background fetch `behindBase` comes from last succeeded.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "WireInstant")]
    #[garde(dive)]
    pub counts_as_of: Option<WireInstant>,
}

/// One of a workflow run's snapshot points: its start, an approval pause, or its end, within one
/// execution of the run (each re-execution opens the next epoch, counted from 0).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(
    tag = "point",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum WorkflowRunSnapshotPoint {
    /// The run's start.
    Start {
        /// The execution.
        epoch: WorkflowRunEpoch,
    },
    /// An approval pause.
    Pause {
        /// The execution.
        epoch: WorkflowRunEpoch,
        /// The pause.
        pause_number: WorkflowRunPauseNumber,
    },
    /// The run's end.
    End {
        /// The execution.
        epoch: WorkflowRunEpoch,
    },
}

/// `git.diff.subscribe`, one arm per comparison.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(
    tag = "scope",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
#[garde(allow_unvalidated)]
pub enum GitDiffReadRequest {
    /// The working folder against its last commit, untracked files included.
    Changes {
        /// The session.
        session_id: SessionId,
        /// When navigating from a checked path, require its original checkout.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "ReviewCheckout")]
        checkout: Option<ReviewCheckout>,
    },
    /// The branch against `base` (absent: the default base) or one of its commits.
    Branch {
        /// The session.
        session_id: SessionId,
        /// The base.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "GitRefName")]
        base: Option<GitRefName>,
        /// An exact pair instead of one commit.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "GitDiffRange")]
        range: Option<GitDiffRange>,
        /// One commit of the branch.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "GitObjectId")]
        commit_id: Option<GitObjectId>,
    },
    /// One change request.
    ChangeRequest {
        /// The session.
        session_id: SessionId,
        /// The change request.
        change_request_number: ChangeRequestNumber,
        /// The selected repository and request, even if the branch changes.
        request_url: HostingAddress,
        /// An exact pair from this request instead of one commit.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "GitDiffRange")]
        range: Option<GitDiffRange>,
        /// One commit of the request.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "GitObjectId")]
        commit_id: Option<GitObjectId>,
    },
    /// What a workflow run changed between two of its snapshot points.
    WorkflowRun {
        /// The session.
        session_id: SessionId,
        /// The run.
        workflow_run_id: WorkflowRunId,
        /// The earlier point.
        from: WorkflowRunSnapshotPoint,
        /// The later point.
        to: WorkflowRunSnapshotPoint,
    },
}

/// Declares [`DiffFile`]: each kind's own members, then the members every kind repeats.
macro_rules! diff_file {
    ($($(#[doc = $doc:literal])+ $arm:ident { $($own:tt)* })+) => {
        /// One changed path, composed into a single patch however many edits touched it, by what
        /// happened to it between the two sides; a copy reads `added`, and only a rename carries
        /// the old path.
        #[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
        #[serde(
            tag = "kind",
            rename_all = "camelCase",
            rename_all_fields = "camelCase",
            deny_unknown_fields
        )]
        pub enum DiffFile {$(
            $(#[doc = $doc])+
            $arm {
                $($own)*
                /// The path.
                path: FilesystemPath,
                /// Whether its mode changed.
                #[serde(
                    default,
                    skip_serializing_if = "Option::is_none",
                    deserialize_with = "crate::wire::present"
                )]
                #[schemars(with = "bool")]
                mode_changed: Option<bool>,
                /// Whether it is binary.
                #[serde(
                    default,
                    skip_serializing_if = "Option::is_none",
                    deserialize_with = "crate::wire::present"
                )]
                #[schemars(with = "bool")]
                binary: Option<bool>,
                /// Why its contents cannot be shown.
                #[serde(
                    default,
                    skip_serializing_if = "Option::is_none",
                    deserialize_with = "crate::wire::present"
                )]
                #[schemars(with = "DiffFileUnreadableReason")]
                unreadable: Option<DiffFileUnreadableReason>,
                /// Lines added.
                additions: SafeInt<0>,
                /// Lines deleted.
                deletions: SafeInt<0>,
                /// Size of the selected unified patch, absent for binary or unreadable files.
                #[serde(
                    default,
                    skip_serializing_if = "Option::is_none",
                    deserialize_with = "crate::wire::present"
                )]
                #[schemars(with = "SafeInt<0>")]
                patch_bytes: Option<SafeInt<0>>,
                /// Digest of the original bytes, including headers and newline markers.
                #[serde(
                    default,
                    skip_serializing_if = "Option::is_none",
                    deserialize_with = "crate::wire::present"
                )]
                #[schemars(with = "Sha256Hex")]
                patch_digest: Option<Sha256Hex>,
                /// The pinned source of unchanged lines in this file.
                #[serde(
                    default,
                    skip_serializing_if = "Option::is_none",
                    deserialize_with = "crate::wire::present"
                )]
                #[schemars(with = "ProjectFileGap")]
                gap: Option<ProjectFileGap>,
                /// The blob before.
                #[serde(
                    default,
                    skip_serializing_if = "Option::is_none",
                    deserialize_with = "crate::wire::present"
                )]
                #[schemars(with = "GitObjectId")]
                old_blob_id: Option<GitObjectId>,
                /// The blob after.
                #[serde(
                    default,
                    skip_serializing_if = "Option::is_none",
                    deserialize_with = "crate::wire::present"
                )]
                #[schemars(with = "GitObjectId")]
                new_blob_id: Option<GitObjectId>,
                /// The newest turn that touched it; absent for a change made outside a turn.
                #[serde(
                    default,
                    skip_serializing_if = "Option::is_none",
                    deserialize_with = "crate::wire::present"
                )]
                #[schemars(with = "SafeInt<1>")]
                newest_turn: Option<SafeInt<1>>,
                /// On a workflow run's diff, the step that changed it; absent for an edit made in
                /// the checkout by anyone else.
                #[serde(
                    default,
                    skip_serializing_if = "Option::is_none",
                    deserialize_with = "crate::wire::present"
                )]
                #[schemars(with = "DiffFileStep")]
                step: Option<DiffFileStep>,
            },
        )+}

        impl DiffFile {
            /// The full blob id on the selected side, if present in the patch.
            pub fn blob(&self, before: bool) -> Option<&GitObjectId> {
                match self {
                    $(Self::$arm {old_blob_id, new_blob_id, ..} => {
                        if before { old_blob_id.as_ref() } else { new_blob_id.as_ref() }
                    },)+
                }
            }

            /// The destination or the deleted path, exactly as selected.
            pub fn path(&self) -> &FilesystemPath {
                match self {
                    $(Self::$arm {path, ..} => path,)+
                }
            }
        }
    };
}

diff_file! {
    /// A file added.
    Added {
        /// Only a rename carries the old path.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "Never")]
        old_path: Option<Never>,
    }
    /// A file deleted.
    Deleted {
        /// Only a rename carries the old path.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "Never")]
        old_path: Option<Never>,
    }
    /// A file renamed.
    Renamed {
        /// The path before the rename.
        old_path: FilesystemPath,
    }
    /// A file modified.
    Modified {
        /// Only a rename carries the old path.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "Never")]
        old_path: Option<Never>,
    }
}

/// The selected comparison. Its subscription holds every file until cancellation.
/// `head` and `base` name the two ends. Branch and change request comparisons include commits.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct GitDiffFrame {
    /// Ordered file, patch and commit identity for reconnecting a checkout comparison. Workflow
    /// snapshots have immutable endpoints and omit this digest.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "Sha256Hex")]
    pub content_digest: Option<Sha256Hex>,
    /// Proof for a note in this exact comparison. Workflow snapshots do not offer notes.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "ReviewComparisonTag")]
    pub comparison_tag: Option<ReviewComparisonTag>,
    /// The checkout that supplied the comparison, absent for workflow snapshots.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "ReviewCheckout")]
    pub checkout: Option<ReviewCheckout>,
    /// The head end.
    pub head: NonEmptyText,
    /// The branch or request tip, even when the comparison shows only one commit.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "GitObjectId")]
    pub head_commit_id: Option<GitObjectId>,
    /// The host's base before resolving the merge base or selecting one commit.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "GitObjectId")]
    pub request_base_commit_id: Option<GitObjectId>,
    /// The address of the change request whose patch was read.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "HostingAddress")]
    pub request_url: Option<HostingAddress>,
    /// The base end.
    pub base: NonEmptyText,
    /// The exact base commit or tree used for this project comparison.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "GitObjectId")]
    pub base_commit_id: Option<GitObjectId>,
    /// Number of changed files.
    pub file_count: SafeInt<0>,
    /// Layout bands across all files, including closed ones.
    pub band_count: SafeInt<0>,
    /// Lines added in this selection.
    pub additions: SafeInt<0>,
    /// Lines deleted in this selection.
    pub deletions: SafeInt<0>,
    /// Number of commits on a branch or change request.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "SafeInt<0>")]
    pub commit_count: Option<SafeInt<0>>,
}

/// The commit form. The subject has no length limit: its counter past 72 is a reading, never a
/// refusal.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CommitFormValues {
    /// The subject.
    pub subject: NonEmptyText,
    /// The body.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "String")]
    pub body: Option<String>,
}

/// The change-request form.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ChangeRequestFormValues {
    /// The base branch.
    pub base: GitRefName,
    /// The title.
    pub title: NonEmptyText,
    /// The description.
    pub description: String,
    /// Whether it opens as a draft.
    pub draft: bool,
    /// The reviewers asked.
    pub reviewers: Vec<NonEmptyText>,
    /// The labels.
    pub labels: Vec<NonEmptyText>,
}

/// The failed command of an earlier act that a retry runs again from.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct GitActRetryPoint {
    /// The earlier act.
    pub act_id: GitActId,
    /// Its failed command, from 0.
    pub command_index: SafeInt<0>,
}

/// Declares a ship-act request: one arm per act with the values of its form (push and pull have
/// none), each followed by the request's own members.
macro_rules! git_act_request {
    ($(#[doc = $doc:literal])+ pub enum $name:ident { $($own:tt)* }) => {
        $(#[doc = $doc])+
        #[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
        #[serde(
            tag = "act",
            rename_all = "camelCase",
            rename_all_fields = "camelCase",
            deny_unknown_fields
        )]
        #[garde(allow_unvalidated)]
        pub enum $name {
            /// A commit.
            Commit {
                /// The session.
                session_id: SessionId,
                /// The commit form.
                form_values: CommitFormValues,
                $($own)*
            },
            /// A push.
            Push {
                /// The session.
                session_id: SessionId,
                $($own)*
            },
            /// A pull.
            Pull {
                /// The session.
                session_id: SessionId,
                $($own)*
            },
            /// Opening a change request.
            OpenChangeRequest {
                /// The session.
                session_id: SessionId,
                /// The change-request form.
                form_values: ChangeRequestFormValues,
                $($own)*
            },
        }
    };
}

git_act_request! {
    /// `git.action.preview`: one ship act with the values of its form. The preview and the
    /// execution take this one shape, so the commands shown before the press are built by the code
    /// that runs them.
    pub enum GitActionPreviewRequest {}
}

git_act_request! {
    /// `git.action.execute`: the act, and with `retryFromCommand` the earlier act's failed
    /// command it resumes at instead of starting over.
    pub enum GitActionExecuteRequest {
        /// The caller's id for this press, including a new id for an explicit retry.
        act_id: GitActId,
        /// Pins the preview's checkout, tip, index and arguments across the confirmation.
        preview_key: NonEmptyText,
        /// The failed command to resume at.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "GitActRetryPoint")]
        retry_from_command: Option<GitActRetryPoint>,
    }
}

/// The `git.action.preview` result: the exact commands the act will run, in order.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct GitActionPreviewResponse {
    /// The checkout, tip and commands that pressing the button will authorize.
    pub preview_key: NonEmptyText,
    /// The commands.
    pub commands: BoundedVec<NonEmptyText, 1, { usize::MAX }>,
}

/// The `git.action.execute` result: the act's id, whose progress `git.action.subscribe`
/// streams, and the commands it runs. A failed command is a failed command on that stream, not an
/// error reply.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct GitActionExecuteResponse {
    /// The act.
    pub act_id: GitActId,
    /// The commands.
    pub commands: BoundedVec<NonEmptyText, 1, { usize::MAX }>,
}

/// `git.action.subscribe`: the act to follow.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct GitActionSubscribeRequest {
    /// The session that accepted the act.
    pub session_id: SessionId,
    /// The act.
    pub act_id: GitActId,
}

/// One command of a running act; `output` is its credential-scrubbed output.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct GitActCommand {
    /// Its place in the exact preview, from 0. The pane keeps those labels.
    pub index: SafeInt<0>,
    /// Where it stands.
    pub state: GitActCommandState,
    /// A failed command can run again only when the write itself failed.
    pub retryable: bool,
    /// Its output.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "String")]
    pub output: Option<String>,
}

/// One frame of `git.action.subscribe`: every command of the act and where it stands.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct GitActFrame {
    /// The act.
    pub act_id: GitActId,
    /// Its commands.
    pub commands: BoundedVec<GitActCommand, 1, { usize::MAX }>,
}

/// The `git.commitMessage.generate` result.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct GitCommitMessageGenerateResponse {
    /// The subject.
    pub subject: NonEmptyText,
    /// The body.
    pub body: String,
    /// Each changed file no pass could read, which the text does not cover; empty when every file
    /// was read.
    pub unread_paths: Vec<FilesystemPath>,
}

/// The change request includes the branch's commits relative to the base chosen in its form.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct GitChangeRequestTextGenerateRequest {
    /// The session whose working folder holds the branch.
    pub session_id: SessionId,
    /// The selected target branch.
    pub base: GitRefName,
}

/// The `git.changeRequest.text.generate` result.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct GitChangeRequestTextGenerateResponse {
    /// The title.
    pub title: NonEmptyText,
    /// The description.
    pub description: String,
    /// Each changed file no pass could read, which the text does not cover; empty when every file
    /// was read.
    pub unread_paths: Vec<FilesystemPath>,
}

/// The `git.settled` payload: one record per act that left or changed the session's branch, so its
/// conversation row survives a reload. `runId` marks an agent's commit (from its run trailer) or
/// opened request; a push carries none, because its row names the act and not the actor.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(
    tag = "cause",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum GitSettledPayload {
    /// A command that stopped the action.
    Failed {
        /// The session.
        session_id: SessionId,
        /// The failed action.
        action: NonEmptyText,
        /// The last error line after removing credentials.
        detail: String,
    },
    /// A commit.
    Committed {
        /// The session.
        session_id: SessionId,
        /// The commit.
        commit_id: GitObjectId,
        /// Git's own abbreviation.
        short_id: GitShortObjectId,
        /// The subject as committed, including any hook edits.
        subject: String,
        /// The agent's run that made it.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "RunId")]
        run_id: Option<RunId>,
    },
    /// A push.
    Pushed {
        /// The session.
        session_id: SessionId,
        /// The branch pushed.
        branch: GitRefName,
    },
    /// A pull.
    Pulled {
        /// The session.
        session_id: SessionId,
        /// The branch pulled.
        branch: GitRefName,
        /// The commit it pulled to.
        commit_id: GitObjectId,
    },
    /// An opened change request.
    PullRequestOpened {
        /// The session.
        session_id: SessionId,
        /// The service whose request vocabulary the conversation uses.
        host_kind: GitHostKind,
        /// Its number.
        request_number: ChangeRequestNumber,
        /// Its address.
        request_url: HostingAddress,
        /// The agent's run that opened it.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "RunId")]
        run_id: Option<RunId>,
    },
    /// A posted review.
    ReviewPosted {
        /// The session.
        session_id: SessionId,
        /// The service whose request vocabulary the conversation uses.
        host_kind: GitHostKind,
        /// The change request.
        request_number: ChangeRequestNumber,
        /// The verdict.
        verdict: ReviewSubmitVerdict,
    },
}

/// The TypeScript module of what local git answers.
pub(crate) const TYPESCRIPT_MODULE: TypeScriptModule = TypeScriptModule {
    path: "git/local",
    doc: "Local Git facts, Review, ship actions, Generate and git.settled.",
    definitions: &[
        Definition::read::<GitActId>().checked(),
        Definition::read::<PendingGitOperationKind>(),
        Definition::read::<GitActCommandState>(),
        Definition::read::<DiffFileUnreadableReason>(),
        Definition::read::<GitGenerateFailedDetails>(),
        Definition::read::<GitGenerateRefusedDetails>(),
        Definition::read::<PendingGitOperation>(),
        Definition::read::<GitBranchContextReadResponse>(),
        Definition::read::<WorkflowRunSnapshotPoint>(),
        Definition::read::<GitDiffReadRequest>(),
        Definition::read::<DiffFileStep>(),
        Definition::read::<DiffFile>(),
        Definition::read::<DiffCommitAgent>(),
        Definition::read::<DiffCommit>(),
        Definition::read::<GitDiffFrame>(),
        Definition::read::<pages::DiffCatalogFile>(),
        Definition::read::<pages::DiffBand>(),
        Definition::read::<pages::DiffBlock>(),
        Definition::read::<pages::GitDiffWindow>(),
        Definition::read::<pages::GitDiffPageRequest>(),
        Definition::read::<pages::GitDiffPageResponse>(),
        Definition::read::<summary::GitDiffSummaryRequest>(),
        Definition::read::<summary::GitDiffPath>(),
        Definition::read::<summary::GitDiffSummaryResponse>(),
        Definition::read::<CommitFormValues>(),
        Definition::read::<ChangeRequestFormValues>(),
        Definition::read::<GitActRetryPoint>(),
        Definition::read::<GitActionPreviewRequest>(),
        Definition::read::<GitActionExecuteRequest>(),
        Definition::read::<GitActionPreviewResponse>(),
        Definition::read::<GitActionExecuteResponse>(),
        Definition::read::<GitActionSubscribeRequest>(),
        Definition::read::<GitActCommand>(),
        Definition::read::<GitActFrame>(),
        Definition::read::<GitCommitMessageGenerateResponse>(),
        Definition::read::<GitChangeRequestTextGenerateRequest>(),
        Definition::read::<GitChangeRequestTextGenerateResponse>(),
        Definition::read::<GitSettledPayload>(),
    ],
    constants: pages::TS_CONSTANTS,
    method_tables: &[],
};
