//! The folders the service can reach and where each came from (`repoMount.list`), browsing the
//! machine's folders from another device (`machine.folder.list`), one folder's attach, read, detach
//! and re-attach, a lost mount's move to a picked folder, and the details of their refusals.
//!
//! Attach is the only way a path enters the machine's trust envelope. A mount belongs to the
//! machine, not to a session: the daemon stamps its own machine id on the row, and a session
//! reaches the mount by binding a workspace to it.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::free_form_string::{FILE_PATH_MAX_LEN, FilesystemPath};
use crate::machine::id::MachineId;
use crate::place::{DistroName, Place, WslPlace};
use crate::project::{ProjectId, ProjectName};
use crate::repo::git_reads::ReviewFileOrigin;
use crate::repo::mount::{RepoMountHealth, RepoMountId, RepoMountState, VcsType, WorkspaceId};
use crate::session::id::SessionId;
use crate::typescript::{Definition, TypeScriptModule, ts_constants};
use crate::wire::instant::WireInstant;
use crate::wire::integer::SafeInt;
use crate::wire::list::{BoundedVec, ListKey, UniqueList};
use crate::wire::text::FreeFormText;
use crate::wire::{Never, NullableSchema, True, nullable};
use crate::worktree::lifecycle::{RunningHolder, WorktreeId};

ts_constants! {
    /// The longest system reason a `repoMount.rootResolutionFailed` refusal carries, in code
    /// points: room for any system's own message, which is a sentence.
    pub const ROOT_RESOLUTION_DETAIL_MAX_LEN: usize = 1024;
}

/// Where a folder the service can reach came from, carrying the ids its removal act takes: a
/// project's folder the person attached (removed by the project's detach); a chat's own workspace,
/// which goes only when that session is purged; or a worktree the app made (removed by its
/// retire).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum RepoMountOrigin {
    /// A project's folder.
    Attached {
        /// The mount.
        repo_mount_id: RepoMountId,
        /// Its project.
        project_id: ProjectId,
    },
    /// A chat's own workspace, which the daemon made and registered as a mount.
    Managed {
        /// The mount.
        repo_mount_id: RepoMountId,
        /// The one chat that owns it.
        session_id: SessionId,
    },
    /// A worktree the app made, listed under its project.
    Worktree {
        /// The worktree.
        worktree_id: WorktreeId,
        /// Its project.
        project_id: ProjectId,
    },
}

/// One folder the service can reach, with how many sessions use it and, on a Windows computer,
/// where it is.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RepoMountListEntry {
    /// The folder.
    pub path: FilesystemPath,
    /// Where it came from.
    pub origin: RepoMountOrigin,
    /// How many sessions use it.
    pub using_session_count: SafeInt<0>,
    /// Where it is; absent on macOS and Linux.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "Place")]
    pub place: Option<Place>,
}

/// The `repoMount.list` result.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct RepoMountListResponse {
    /// Every folder.
    pub mounts: Vec<RepoMountListEntry>,
}

/// An offered file in a session or a project folder in a distribution, even before a first run.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(untagged, rename_all_fields = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub enum MachineFolderNativePathRequest {
    /// A file named by the session.
    Session {
        /// The session that named the file.
        session_id: SessionId,
        /// The file in the session's place.
        path: FilesystemPath,
        /// Require the original file in the original checkout when redeeming a Review token.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "ReviewFileOrigin")]
        review: Option<ReviewFileOrigin>,
    },
    /// The folder a mount offered to open in an editor.
    Project {
        /// The distribution that holds the project.
        place: WslPlace,
        /// Its root in the distribution.
        path: FilesystemPath,
    },
}

/// An editor's target inside a distribution.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DistributionFile {
    /// The installed name of the distribution.
    pub distro: DistroName,
    /// Its login name.
    pub user: String,
    /// The Linux path to open.
    pub path: FilesystemPath,
}

/// The desktop application's native path and, for distribution-aware editors, its Linux target.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct MachineFolderNativePathResponse {
    /// The path a native application opens.
    pub path: FilesystemPath,
    /// The target for an editor with WSL support.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "DistributionFile")]
    pub wsl: Option<DistributionFile>,
    /// Reveal the parent when a name has characters Explorer cannot select.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "True")]
    pub reveal_parent: Option<True>,
}

/// `machine.folder.list` for one folder: where to browse (Windows itself when absent, or a WSL 2
/// distribution), the folder to show there (that place's home folder when absent), the text that
/// narrows its folders, and whether hidden folders are listed.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[schemars(inline)]
pub struct MachineFolderListFolderRequest {
    /// Never present: this asks for a folder.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "Never")]
    pub top: Option<Never>,
    /// The distribution to browse; absent on macOS and Linux and for Windows itself.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "WslPlace")]
    pub place: Option<WslPlace>,
    /// The folder to show, in that place's own form.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "FilesystemPath")]
    pub path: Option<FilesystemPath>,
    /// The text that narrows its folders.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "FreeFormText<FILE_PATH_MAX_LEN>")]
    pub filter: Option<FreeFormText<FILE_PATH_MAX_LEN>>,
    /// Whether hidden folders are listed.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "bool")]
    pub show_hidden: Option<bool>,
}

/// `machine.folder.list` for the top level of a Windows computer: its drives and its WSL 2
/// distributions. Listing it starts no distribution; macOS and Linux refuse it with
/// `machine.folder.topLevel.notOffered`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[schemars(inline)]
pub struct MachineFolderListTopRequest {
    /// Always `true`.
    pub top: True,
}

/// What `machine.folder.list` takes: one folder, or the top level of a Windows computer. macOS and
/// Linux have no top level and refuse it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(untagged)]
#[garde(allow_unvalidated)]
pub enum MachineFolderListRequest {
    /// One folder.
    Folder(MachineFolderListFolderRequest),
    /// The top level.
    Top(MachineFolderListTopRequest),
}

/// One folder in a listing.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct MachineFolderListEntry {
    /// Its name, which may be only spaces.
    pub name: FilesystemPath,
    /// Its path.
    pub path: FilesystemPath,
    /// Whether it is a git repository.
    pub is_repository: bool,
}

/// One step of the path to the folder in view, pressable to go back to it: on Windows the first is
/// the top level, so the device can go back up and change drive or distribution; every other step
/// is a folder.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum MachineFolderPathSegment {
    /// The top level of a Windows computer.
    Top {},
    /// A folder.
    Folder {
        /// Its name, which may be only spaces.
        name: FilesystemPath,
        /// Its path.
        path: FilesystemPath,
        /// This segment is the service account's home in this place.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "True")]
        home: Option<True>,
    },
}

/// One entry of a Windows computer's top level: a drive, or a WSL 2 distribution, which opens on
/// its home folder through `machine.folder.list` with its place.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum MachineFolderTopEntry {
    /// A drive, by its root folder (`C:\`).
    Drive {
        /// Its root folder.
        path: FilesystemPath,
    },
    /// A WSL 2 distribution.
    Distribution {
        /// Its place.
        place: WslPlace,
    },
}

// A drive or distribution entry is keyed by its one member, the drive's path or the distribution,
// and carries no rule its read does not hold.
impl ListKey for MachineFolderTopEntry {
    type Key = Self;

    fn list_key(&self) -> Self {
        self.clone()
    }

    fn validate_item(&self, _parent: &mut dyn FnMut() -> garde::Path, _report: &mut garde::Report) {
    }
}

/// One folder as `machine.folder.list` lists it: where the folder in view is, the folder as that
/// place writes its path, the path's segments from the top down (the last is the folder in view),
/// its folders, and `more` when the filter would narrow further. Every path in it is in that
/// place's own form.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[schemars(inline)]
pub struct MachineFolderListFolderResponse {
    /// Never present: this is a folder.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "Never")]
    pub top: Option<Never>,
    /// Where the folder in view is; absent on macOS and Linux.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "Place")]
    pub place: Option<Place>,
    /// The folder in view.
    pub path: FilesystemPath,
    /// The lossless Windows form of a distribution folder, for fields accepting only
    /// one native path. Mount requests use the original path and place.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "FilesystemPath")]
    pub host_path: Option<FilesystemPath>,
    /// The path's segments, at least the folder in view.
    pub segments: BoundedVec<MachineFolderPathSegment, 1, { usize::MAX }>,
    /// Its folders.
    pub entries: Vec<MachineFolderListEntry>,
    /// Whether the filter would narrow further.
    pub more: bool,
}

/// The top level of a Windows computer: its drives, then one entry per WSL 2 distribution, none
/// twice.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[schemars(inline)]
#[garde(allow_unvalidated)]
pub struct MachineFolderListTopResponse {
    /// Always `true`.
    pub top: True,
    /// The drives, then the distributions.
    #[garde(dive)]
    pub entries: UniqueList<MachineFolderTopEntry, 0, { usize::MAX }>,
}

/// The `machine.folder.list` result: one folder, or the top level of a Windows computer.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(untagged)]
#[garde(allow_unvalidated)]
pub enum MachineFolderListResponse {
    /// One folder.
    Folder(MachineFolderListFolderResponse),
    /// The top level.
    Top(#[garde(dive)] MachineFolderListTopResponse),
}

/// `repoMount.attach`: a path on the machine the service runs on, the folder the platform's chooser
/// returned or, from another device, a folder `machine.folder.list` showed. A Linux path comes with
/// the WSL 2 distribution it was given in, since the path alone does not say which one holds it;
/// without a place, the path's own form says where it is (a drive path on Windows, a
/// `\\wsl.localhost\<distro>\` path in that distribution). The folder's own disk sets the mount's
/// place, so a Windows drive reached from a distribution is on Windows. The path is kept as
/// entered. A folder outside Git attaches as a plain project. The resolver refuses a relative
/// path, traversal, a missing folder, or a distribution running on WSL 1 or absent here.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct RepoMountAttachRequest {
    /// The path as entered.
    pub local_path: FilesystemPath,
    /// The distribution a Linux path was given in; absent on macOS and Linux and wherever the
    /// path's own form says, Windows itself among them.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "WslPlace")]
    pub place: Option<WslPlace>,
}

/// The `repoMount.attach` result: the new mount and the root its path resolved to.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct RepoMountAttachResponse {
    /// The mount.
    pub repo_mount_id: RepoMountId,
    /// Its state.
    pub state: RepoMountState,
    /// Its version-control system.
    pub vcs_type: VcsType,
    /// The resolver's absolute, symlink-resolved root, never the entered path, in its place's own
    /// form.
    pub canonical_root: FilesystemPath,
    /// Where the root is, fixed for the mount's life; absent on macOS and Linux.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "Place")]
    pub place: Option<Place>,
}

/// The mount to read, detach, reattach or initialize Git in.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct RepoMountRequest {
    /// The mount.
    pub repo_mount_id: RepoMountId,
}

/// One session using a folder.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RepoMountUser {
    /// The session.
    pub session_id: SessionId,
}

/// One mount as `repoMount.read` or `repoMount.git.initialize` reports it, with fresh health.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct RepoMountReadResponse {
    /// The mount.
    pub id: RepoMountId,
    /// The machine's daemon that holds it.
    pub machine_id: MachineId,
    /// The path as entered; it differs from `canonicalRoot` when entered inside or via a link.
    pub local_path: FilesystemPath,
    /// The resolved root.
    pub canonical_root: FilesystemPath,
    /// Where both paths are, in that place's own form; absent on macOS and Linux.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "Place")]
    pub place: Option<Place>,
    /// Its version-control system.
    pub vcs_type: VcsType,
    /// Its state.
    pub state: RepoMountState,
    /// Its health, probed for this read.
    #[garde(dive)]
    pub health: RepoMountHealth,
    /// When it was attached.
    #[garde(dive)]
    pub attached_at: WireInstant,
    /// Where it came from.
    pub origin: RepoMountOrigin,
    /// Its project's name, absent on a chat's own workspace, which belongs to no project.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "ProjectName")]
    pub display_name: Option<ProjectName>,
    /// The sessions using it.
    pub used_by: Vec<RepoMountUser>,
}

/// The `repoMount.detach` result. Detaching is a project's `Delete`: the mount turns `detached` for
/// good, every dependent workspace is archived, the project record is forgotten with its setup
/// steps, and the project's sessions are archived and stay readable. Nothing on disk is touched.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct RepoMountDetachResponse {
    /// The mount.
    pub repo_mount_id: RepoMountId,
    /// Its state.
    pub state: RepoMountState,
    /// The workspaces archived.
    pub archived_workspace_ids: Vec<WorkspaceId>,
    /// The sessions archived.
    pub archived_session_ids: Vec<SessionId>,
    /// The project this call forgot, `null` when the mount was already detached.
    #[serde(deserialize_with = "nullable")]
    #[schemars(with = "NullableSchema<ProjectId>")]
    pub forgotten_project_id: Option<ProjectId>,
}

/// Why a folder was refused `repoMount.outsideTrustEnvelope`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum RepoMountOutsideTrustEnvelopeReason {
    /// No admitted root of the project.
    OutsideProject,
    /// A tree whose removal is committed while its folder still waits for deletion, or one deleted
    /// outside the app: a folder that does not exist which the daemon's tree records or git's
    /// worktree list of the repository still name.
    WorktreeRemoved,
}

/// The details of a `repoMount.outsideTrustEnvelope` refusal: its reason and no path, since the
/// caller already holds the folder it sent.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RepoMountOutsideTrustEnvelopeDetails {
    /// Why.
    pub reason: RepoMountOutsideTrustEnvelopeReason,
}

/// Why a `repoMount.rootResolutionFailed` refusal could not resolve a path's canonical repository
/// root: the path is missing, unreadable or not absolute, git could not answer for it, its working
/// tree is not one git names for the repository, git reports a folder with no visible `.git`
/// entry is not a repository, or the resolved path is not valid Unicode or is longer than the
/// wire's path cap.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum RepoMountRootResolutionReason {
    /// The path does not exist.
    PathNotFound,
    /// The path or its root cannot be read.
    NotReadable,
    /// Git could not answer for the path, or its repository metadata is damaged.
    VcsError,
    /// The path does not name one complete location.
    NotAbsolute,
    /// The working tree is neither the main one git names nor one git lists for the repository.
    RootMismatch,
    /// Git reports the folder is not a repository and no `.git` entry contradicts it.
    NotARepository,
    /// The resolved path is not valid Unicode, so no provider's wire can carry it.
    NotUnicode,
    /// The resolved path is longer than the wire's path cap, as a link or junction can make a
    /// short path entered resolve, so no reply can carry it.
    PathTooLong,
}

/// The details of a `repoMount.rootResolutionFailed` refusal: its reason, the system's own words
/// for it where the system gave any, and no path, since the message never echoes the path tried.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RepoMountRootResolutionFailedDetails {
    /// Why.
    pub reason: RepoMountRootResolutionReason,
    /// The system's own reason a folder could not be read (`Permission denied`), shown beside it;
    /// absent where the system gave none. Never a path.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "FreeFormText<ROOT_RESOLUTION_DETAIL_MAX_LEN>")]
    pub detail: Option<FreeFormText<ROOT_RESOLUTION_DETAIL_MAX_LEN>>,
}

/// The details of a `repoMount.alreadyAttached` refusal: the mount that holds the repository and
/// its project, `null` when the holder is a chat's own workspace. No path.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RepoMountAlreadyAttachedDetails {
    /// The mount holding the repository.
    pub conflicting_repo_mount_id: RepoMountId,
    /// Its project.
    #[serde(deserialize_with = "nullable")]
    #[schemars(with = "NullableSchema<ProjectId>")]
    pub conflicting_project_id: Option<ProjectId>,
}

/// `repoMount.move` takes a lost mount and the folder picked for it, in the same form as
/// `repoMount.attach`. When the mount recorded a first commit, the folder must hold it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct RepoMountMoveRequest {
    /// The mount whose folder is lost.
    pub repo_mount_id: RepoMountId,
    /// The picked folder's path as entered.
    pub local_path: FilesystemPath,
    /// The distribution a Linux path was given in; absent on macOS and Linux and wherever the
    /// path's own form says, Windows itself among them.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "WslPlace")]
    pub place: Option<WslPlace>,
}

/// The `repoMount.reattach` and `repoMount.move` result: the new mount. The old one turns
/// `detached` and the folder, the same one or the picked one, is attached fresh under the same
/// project record, keeping its sessions and their workspaces.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct RepoMountReattachResponse {
    /// The new mount.
    pub repo_mount_id: RepoMountId,
}

/// Why a re-attach was refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum RepoMountReattachRefusedReason {
    /// The mount does not read `identityMismatch` at the call.
    IdentityMatches,
}

/// The details of a `repoMount.reattachRefused` refusal.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RepoMountReattachRefusedDetails {
    /// Why.
    pub reason: RepoMountReattachRefusedReason,
}

/// The details of a `repoMount.reattachConflict` refusal, naming the project's newest live
/// run and its session.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RepoMountReattachConflictDetails {
    /// The session running there.
    pub running_session_id: SessionId,
    /// The run.
    pub running_holder: RunningHolder,
}

/// The TypeScript module of the folders the service can reach.
pub(crate) const TYPESCRIPT_MODULE: TypeScriptModule = TypeScriptModule {
    path: "repo/folders",
    doc: "The folders the service can reach and where each came from, browsing the machine's \
          folders, one folder's attach, read, detach and re-attach, a lost mount's move to a \
          picked folder, and the details of their refusals.",
    definitions: &[
        Definition::read::<RepoMountOrigin>(),
        Definition::read::<RepoMountListEntry>(),
        Definition::read::<RepoMountListResponse>(),
        Definition::read::<MachineFolderListRequest>(),
        Definition::read::<MachineFolderListEntry>(),
        Definition::read::<MachineFolderPathSegment>(),
        Definition::read::<MachineFolderTopEntry>(),
        Definition::read::<MachineFolderListResponse>(),
        Definition::read::<MachineFolderNativePathRequest>(),
        Definition::read::<DistributionFile>(),
        Definition::read::<MachineFolderNativePathResponse>(),
        Definition::read::<RepoMountAttachRequest>(),
        Definition::read::<RepoMountAttachResponse>(),
        Definition::read::<RepoMountRequest>(),
        Definition::read::<RepoMountUser>(),
        Definition::read::<RepoMountReadResponse>(),
        Definition::read::<RepoMountDetachResponse>(),
        Definition::read::<RepoMountOutsideTrustEnvelopeReason>(),
        Definition::read::<RepoMountOutsideTrustEnvelopeDetails>(),
        Definition::read::<RepoMountRootResolutionReason>(),
        Definition::read::<RepoMountRootResolutionFailedDetails>(),
        Definition::read::<RepoMountAlreadyAttachedDetails>(),
        Definition::read::<RepoMountMoveRequest>(),
        Definition::read::<RepoMountReattachResponse>(),
        Definition::read::<RepoMountReattachRefusedReason>(),
        Definition::read::<RepoMountReattachRefusedDetails>(),
        Definition::read::<RepoMountReattachConflictDetails>(),
    ],
    constants: TS_CONSTANTS,
    method_tables: &[],
};
