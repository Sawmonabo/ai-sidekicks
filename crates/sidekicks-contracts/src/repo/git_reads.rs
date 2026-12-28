//! The git reads the panes make: the branch list both base pickers use, reading file content by
//! path or from a reviewed change, and the signal that a session's working folder changed.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::artifacts::ingest::ARTIFACT_CHUNK_MAX_BYTES;
use crate::artifacts::operations::ArtifactPictureSize;
use crate::free_form_string::{FILE_PATH_MAX_LEN, FilesystemPath};
use crate::git::local::{DiffFileUnreadableReason, WorkflowRunSnapshotPoint};
use crate::git::shared::{GitRefName, HostingAddress};
use crate::jsonrpc::framing::MAX_ATTACHMENT_BYTES;
use crate::release_manifest::Sha256Hex;
use crate::repo::mount::{RepoMountId, WorkspaceId};
use crate::session::id::SessionId;
use crate::typescript::{Definition, TypeScriptModule, ts_constants};
use crate::wire::attachment::Bytes;
use crate::wire::instant::WireInstant;
use crate::wire::integer::{BoundedInt, SafeInt, count_bound};
use crate::wire::list::BoundedVec;
use crate::wire::text::{FreeFormText, pattern_text};
use crate::wire::{Never, True};
use crate::workflow::run::id::WorkflowRunId;
use crate::worktree::lifecycle::WorktreeId;

ts_constants! {
    /// The most context rows in one reply. A wide line can span several replies.
    pub const PROJECT_FILE_GAP_LINES: usize = 2048;
    /// Byte stride for pieces of an oversized line. A boundary inside a UTF-8
    /// character moves back to the start of that character.
    pub const PROJECT_FILE_GAP_PIECE_BYTES: usize = 8192;
    /// Bound the disk work of one verification to the normal attachment budget.
    pub const PROJECT_FILE_VERIFY_WINDOWS: usize = MAX_ATTACHMENT_BYTES / ARTIFACT_CHUNK_MAX_BYTES;
}

pattern_text! {
    /// A git object name as git prints it: 40 lower-case hex digits for SHA-1, 64 for SHA-256.
    /// Commits and blobs are both named this way.
    pub struct GitObjectId("^(?:[0-9a-f]{40}|[0-9a-f]{64})$") branded;
}

/// `project.branch.list`: the mount whose branches both base pickers list.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct ProjectBranchListRequest {
    /// The mount.
    pub repo_mount_id: RepoMountId,
}

/// The proposed branch name, checked in the same repository that would create the tree.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct ProjectBranchCheckRequest {
    /// The project's attached repository.
    pub repo_mount_id: RepoMountId,
    /// The complete name after filling the project's pattern.
    pub branch_name: GitRefName,
}

/// Git's refusal of the proposed branch, absent when a branch of that name can be made.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct ProjectBranchCheckResponse {
    /// The line under the branch field.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "String")]
    pub refusal: Option<String>,
}

/// The worktree that has a branch checked out, which the create form's list grays.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct BranchHolder {
    /// Present only for a tree the app made; the main checkout and a tree the person made carry a
    /// name alone.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "WorktreeId")]
    pub worktree_id: Option<WorktreeId>,
    /// The tree's name.
    pub name: FreeFormText<FILE_PATH_MAX_LEN>,
}

/// One branch in a base list. `ahead` and `behind` count commits against the branch's upstream and
/// are absent when it has none.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ProjectBranchListEntry {
    /// The branch.
    pub name: GitRefName,
    /// Commits ahead of its upstream.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "SafeInt<0>")]
    pub ahead: Option<SafeInt<0>>,
    /// Commits behind its upstream.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "SafeInt<0>")]
    pub behind: Option<SafeInt<0>>,
    /// The worktree that has it checked out.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "BranchHolder")]
    pub held_by: Option<BranchHolder>,
}

/// The `project.branch.list` result, in the daemon's one order: the default branch, then the
/// branches this project's last picks came from, most recent first, then the rest by their newest
/// commit.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct ProjectBranchListResponse {
    /// The default branch.
    pub default_branch: GitRefName,
    /// The branches.
    pub branches: Vec<ProjectBranchListEntry>,
    /// Present when the last background fetch failed: when the figures were last true.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "WireInstant")]
    #[garde(dive)]
    pub counts_as_of: Option<WireInstant>,
}

/// The checkout in which the daemon resolved a file. The service derives the folder
/// from its own records again before using the path.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ReviewCheckout {
    /// The workspace whose Review pane can show this file.
    pub workspace_id: WorkspaceId,
    /// The session, mount, workspace revision and disk identities, without exposing paths.
    pub version: Sha256Hex,
    /// Only a workflow's editor offer names the run whose recorded checkout owns the file.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "WorkflowRunId")]
    pub workflow_run_id: Option<WorkflowRunId>,
}

/// A branch or change request offers a working file only when its tip and blob match.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ReviewFileCommit {
    /// The checked-out commit that supplied this comparison.
    pub head: GitObjectId,
    /// The file's content after Git applies its clean filters.
    pub blob: GitObjectId,
}

/// An editor offer follows edits to a working file, but never silently changes a commit.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ReviewFileVersion {
    /// The name and identity of the regular file on the owning disk.
    pub entry: Sha256Hex,
    /// Present only for a file reviewed against a branch or change request.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "ReviewFileCommit")]
    pub commit: Option<ReviewFileCommit>,
}

/// A regular file checked on the disk that owns the session.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ReviewFileOffer {
    /// The absolute name used by the editor or file manager.
    pub path: FilesystemPath,
    /// The entry and any commit constraint on its contents.
    pub version: ReviewFileVersion,
}

/// The file and checkout that a Review token must still name when redeemed.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ReviewFileOrigin {
    /// The checkout that offered the path.
    pub checkout: ReviewCheckout,
    /// The identity from that file's offer.
    pub version: ReviewFileVersion,
}

pattern_text! {
    /// The service's authentication tag for one reviewed file.
    pub struct ProjectFileGapTag("^[0-9a-f]{64}$") branded;
}

pattern_text! {
    /// Binds a note to the exact project comparison that the service returned.
    pub struct ReviewComparisonTag("^[0-9a-f]{64}$") branded;
}

/// Reopen a displayed pair in the authorized history of the selected branch or request.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct GitDiffRange {
    /// The selected merge base or parent.
    pub base_commit_id: GitObjectId,
    /// The head that supplied the reviewed file.
    pub head_commit_id: GitObjectId,
    /// Required for a hosted comparison, absent for a local branch.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "HostingAddress")]
    pub request_url: Option<HostingAddress>,
}

/// The post-image of a file in Review. An individual commit takes precedence over a branch tip.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum ProjectFileSide {
    /// A checked file on the owning disk, including on a project without Git.
    WorkingTree {
        /// The entry that supplied the file.
        entry: Sha256Hex,
    },
    /// A commit already compared in this checkout.
    Committed {
        /// The exact commit that supplied the lines.
        commit_id: GitObjectId,
    },
    /// A point in a workflow's own capture repository.
    WorkflowRun {
        /// The owning run.
        workflow_run_id: WorkflowRunId,
        /// The selected snapshot.
        point: WorkflowRunSnapshotPoint,
        /// The snapshot commit at the time of the comparison.
        commit_id: GitObjectId,
    },
}

/// The source offered for unchanged lines. Return it intact with the original checkout and path.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ProjectFileGap {
    /// Present when the verified comparison reads another attached repository.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "HostingAddress")]
    pub request_url: Option<HostingAddress>,
    /// The Git blob whose line numbers the post-image uses.
    pub blob_id: GitObjectId,
    /// Where the service found it.
    pub side: ProjectFileSide,
    /// Binds the selection to this session, file and source.
    pub tag: ProjectFileGapTag,
}

/// A window of context lines. A count of zero asks only for the file's line count.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ProjectFileLineRange {
    /// The first line, from 1.
    pub from: SafeInt<1>,
    /// How many lines.
    pub count: BoundedInt<0, { count_bound(PROJECT_FILE_GAP_LINES) }>,
    /// Select a piece of one long line by a multiple of the byte stride.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "SafeInt<1>")]
    pub offset: Option<SafeInt<1>>,
}

/// A digest of a previously indexed range, starting at a byte offset in the source.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ProjectFileRangeDigest {
    /// First byte of this range, counted from zero.
    pub offset: SafeInt<0>,
    /// SHA-256 of the entire range returned by that read.
    pub digest: Sha256Hex,
}

/// A subsequent working file read or a disk-side check of an indexed group of ranges.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "camelCase", deny_unknown_fields)]
pub enum ProjectFileWindow {
    /// Read from a selected revision. Reopening a range checks its exact bytes.
    Read {
        /// The version selected at open, bound to the checkout, path and file facts.
        revision: Sha256Hex,
        /// The first byte to return, counted from zero.
        offset: SafeInt<0>,
        /// The digest of that range when the reader has already seen it.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "Sha256Hex")]
        digest: Option<Sha256Hex>,
    },
    /// Compare the ranges locally without transferring the source again.
    Verify {
        /// The version selected at open.
        revision: Sha256Hex,
        /// Ranges from that revision, bounded by the disk work of one call.
        ranges: BoundedVec<ProjectFileRangeDigest, 1, PROJECT_FILE_VERIFY_WINDOWS>,
    },
}

/// The common address of a file read, followed by the selector for each source.
macro_rules! file_read_request {
    ($(#[doc = $doc:literal])+ pub struct $name:ident { $($own:tt)* }) => {
        $(#[doc = $doc])+
        #[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
        #[serde(rename_all = "camelCase", deny_unknown_fields)]
        #[schemars(inline)]
        pub struct $name {
            /// The session whose working folder is read.
            pub session_id: SessionId,
            /// When navigating from a checked path, require its original checkout.
            #[serde(
                default,
                skip_serializing_if = "Option::is_none",
                deserialize_with = "crate::wire::present"
            )]
            #[schemars(with = "ReviewCheckout")]
            pub checkout: Option<ReviewCheckout>,
            /// The file, inside the working folder.
            pub path: FilesystemPath,
            $($own)*
        }
    };
}

file_read_request! {
    /// Unchanged lines in a comparison supplied by the service.
    pub struct ProjectFileGapReadRequest {
        /// The file's source from that comparison.
        pub gap: ProjectFileGap,
        /// The lines to read from the comparison.
        pub lines: ProjectFileLineRange,
        /// Only a standalone working file selects a byte range.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "Never")]
        pub window: Option<Never>,
    }
}

file_read_request! {
    /// A read of a file the diff does not hold, by path alone, from the working tree.
    pub struct ProjectWorkingFileReadRequest {
        /// Only a gap read names a comparison.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "Never")]
        pub gap: Option<Never>,
        /// Only a gap read selects a line range.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "Never")]
        pub lines: Option<Never>,
        /// Read a picture from a checked transcript path without starting a guest or
        /// granting editor access. On opening, return dimensions instead of bytes.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "True")]
        pub picture: Option<True>,
        /// Omit on opening. Later reads must name the original revision.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "ProjectFileWindow")]
        pub window: Option<ProjectFileWindow>,
    }
}

/// `project.file.read`: a file in the session's working folder, or the lines inside a collapsed gap
/// of a comparison the service returned.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(untagged)]
#[garde(allow_unvalidated)]
pub enum ProjectFileReadRequest {
    /// A gap read.
    Gap(ProjectFileGapReadRequest),
    /// A read by path alone.
    WorkingFile(ProjectWorkingFileReadRequest),
}

/// A working file travels as byte ranges, so a line can cross any number of replies.
/// A comparison reads its lines at the requested blob.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(
    tag = "outcome",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
#[garde(allow_unvalidated)]
pub enum ProjectFileReadResponse {
    /// The lines read, starting at `firstLine`, with the file's `totalLines`.
    Lines {
        /// The file.
        path: FilesystemPath,
        /// The lines.
        lines: BoundedVec<String, 0, PROJECT_FILE_GAP_LINES>,
        /// Only an oversized line travels alone in pieces. Its complete byte length
        /// excludes the line ending and determines how many pieces it has.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "SafeInt<1>")]
        line_bytes: Option<SafeInt<1>>,
        /// When present, request the next piece of this same line at this byte offset.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "SafeInt<1>")]
        next_offset: Option<SafeInt<1>>,
        /// The first line's number, from 1.
        first_line: SafeInt<1>,
        /// How many lines the file has.
        total_lines: SafeInt<0>,
    },
    /// The checked source of an inline picture, before any bytes reach the renderer.
    Picture {
        /// The checkout that owns the picture.
        checkout: ReviewCheckout,
        /// The selected revision for subsequent byte windows.
        revision: Sha256Hex,
        /// Size of the original file in bytes.
        size: SafeInt<0>,
        /// Display dimensions, absent for an unsupported or unreadable picture header.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "ArtifactPictureSize")]
        natural_size: Option<ArtifactPictureSize>,
    },
    /// One exact range of a working file. Only an ordinary initial read grants an editor action.
    Window {
        /// The checkout checked before and after the read.
        checkout: ReviewCheckout,
        /// The version every range of this file must name.
        revision: Sha256Hex,
        /// Size of the file in bytes.
        size: SafeInt<0>,
        /// The first byte in this range.
        offset: SafeInt<0>,
        /// The range's SHA-256 digest.
        digest: Sha256Hex,
        /// Exact bytes including any line endings, up to one file window.
        bytes: Bytes<0, ARTIFACT_CHUNK_MAX_BYTES>,
        /// Whether the reader needs a disk-side check before displaying this scan.
        verify: bool,
        /// A checked editor target for the selected working file.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "ReviewFileOffer")]
        open_file: Option<ReviewFileOffer>,
    },
    /// The selected group still matches the bytes that were indexed.
    Verified {},
    /// The file no longer matches the displayed source.
    Stale {},
    /// The selected content could not be reproduced safely, for example after a filter.
    Unavailable {},
    /// A line read found non-text content.
    Binary {},
    /// The path was inaccessible or did not name a file this checkout can show.
    Unreadable {
        /// Why no lines were returned.
        reason: DiffFileUnreadableReason,
    },
}

/// `session.workingFolder.subscribe`: the session whose working folder the daemon watches.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct SessionWorkingFolderSubscribeRequest {
    /// The session.
    pub session_id: SessionId,
}

/// How the daemon noticed a working folder change: a file watch, or a slow tick for a folder too
/// large for the machine's watch limit, so a late mark is never read as a tree that did not change.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum WorkingTreeChangeMode {
    /// A file watch.
    Watch,
    /// A slow tick.
    SlowTick,
}

/// A working folder change or its initial slow watch mode.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct WorkingTreeChange {
    /// The session.
    pub session_id: SessionId,
    /// When it changed. Absent for the initial mode alone.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "WireInstant")]
    #[garde(dive)]
    pub changed_at: Option<WireInstant>,
    /// How the daemon watches the folder.
    pub mode: WorkingTreeChangeMode,
}

/// The TypeScript module of the git reads the panes make.
pub(crate) const TYPESCRIPT_MODULE: TypeScriptModule = TypeScriptModule {
    path: "repo/git-reads",
    doc: "The git reads the panes make: the branch list, working file byte ranges, gap lines \
          from a comparison, and the signal that a session's working folder changed.",
    definitions: &[
        Definition::read::<GitObjectId>(),
        Definition::read::<ProjectBranchCheckRequest>(),
        Definition::read::<ProjectBranchCheckResponse>(),
        Definition::read::<ProjectBranchListRequest>(),
        Definition::read::<BranchHolder>(),
        Definition::read::<ProjectBranchListEntry>(),
        Definition::read::<ProjectBranchListResponse>(),
        Definition::read::<ReviewCheckout>(),
        Definition::read::<ReviewFileCommit>(),
        Definition::read::<ReviewFileVersion>(),
        Definition::read::<ReviewFileOffer>(),
        Definition::read::<ReviewFileOrigin>(),
        Definition::read::<ProjectFileGapTag>(),
        Definition::read::<ReviewComparisonTag>(),
        Definition::read::<GitDiffRange>(),
        Definition::read::<ProjectFileSide>(),
        Definition::read::<ProjectFileGap>(),
        Definition::read::<ProjectFileLineRange>(),
        Definition::read::<ProjectFileRangeDigest>(),
        Definition::read::<ProjectFileWindow>(),
        Definition::read::<ProjectFileReadRequest>(),
        Definition::read::<ProjectFileReadResponse>(),
        Definition::read::<SessionWorkingFolderSubscribeRequest>(),
        Definition::read::<WorkingTreeChangeMode>(),
        Definition::read::<WorkingTreeChange>(),
    ],
    constants: TS_CONSTANTS,
    method_tables: &[],
};
