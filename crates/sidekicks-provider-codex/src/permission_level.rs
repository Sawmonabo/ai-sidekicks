//! What each permission level sends Codex: the permission profile a conversation runs under, who
//! reviews its asks, when it asks at all, and how connector tools ask by default. Below YOLO every
//! profile is the daemon's own, defined inline under a fresh name so the project's files cannot
//! add permissions by name. YOLO selects Codex's own full access profile.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::{Serialize, Serializer};
use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::provider::driver::capabilities::ProviderMode;
use sidekicks_contracts::session::controls::methods::PermissionLevel;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_platforms::wsl::process_path;
use sidekicks_provider::driver::command_sandbox::SandboxReadiness;
use sidekicks_provider::git_folder::protected_set::{ProtectedGitNames, SessionCheckout};
use sidekicks_std::random_hex::random_hex;
use sidekicks_workspace::git::worktree::reads::{
    RECORD_COMMONDIR_FILE_NAME, RECORD_GITDIR_FILE_NAME,
};
use strum::VariantArray;

use crate::config_read::permission_profiles::{
    CODEX_FULL_ACCESS_PROFILE, CODEX_READ_ONLY_PROFILE, CODEX_WORKSPACE_PROFILE,
    SCOPED_ROOT_SUBPATH,
};
use crate::exec_relay::CodexChannelFolders;
use crate::session::errors::CodexError;

/// The settings file in a linked worktree's own record, which git reads for that worktree alone.
const WORKTREE_CONFIG_FILE_NAME: &str = "config.worktree";

/// Who Codex routes an ask to (`ApprovalsReviewer`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum CodexApprovalsReviewer {
    /// The person, through the daemon's approvals.
    User,
    /// Codex's own automatic reviewer.
    AutoReview,
}

/// When Codex asks before acting (`AskForApproval`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum CodexApprovalPolicy {
    /// It asks when a call needs approval.
    OnRequest,
    /// It never asks; a refused call fails.
    Never,
}

/// How Codex approves a connector's tool calls (`AppToolApproval`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum CodexConnectorApprovalMode {
    /// A tool not marked read-only asks.
    Writes,
    /// Every tool runs unasked.
    Approve,
}

/// One filesystem entry's access, as Codex's profiles spell it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CodexPathAccess {
    /// Readable only.
    Read,
    /// Readable and writable.
    Write,
    /// Neither.
    Deny,
}

/// One path's entry in a profile's filesystem table: an access over the whole path, or an access
/// for each sub-path under it, as Codex's scoped entries take it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(untagged)]
pub(crate) enum CodexFilesystemPermission {
    /// The access over the whole path.
    Access(CodexPathAccess),
    /// The access for each sub-path under the path, `.` naming the path itself.
    Scoped(BTreeMap<String, CodexPathAccess>),
}

/// One deny of the profile Codex reports active under the person's own settings, as its
/// filesystem table writes it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CodexPersonalDeny {
    /// The entry's path as the config writes it: absolute, under `~/`, or one of Codex's own names
    /// such as `:workspace_roots`.
    pub(crate) path: String,
    /// The sub-path under `path` of a scoped entry; `None` for a plain one.
    pub(crate) subpath: Option<String>,
}

impl CodexPathAccess {
    /// Codex's word for the access, as a profile's filesystem entry and a `config/read` reply
    /// spell it.
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Read => "read",
            Self::Write => "write",
            Self::Deny => "deny",
        }
    }
}

impl Serialize for CodexPathAccess {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

/// The built-in profile a daemon profile extends, written as Codex's id for it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CodexProfileBase {
    /// Reads anywhere, writes nowhere.
    ReadOnly,
    /// Writes inside the workspace.
    Workspace,
}

impl CodexProfileBase {
    /// The built-in profile's name in Codex's permission tables.
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::ReadOnly => CODEX_READ_ONLY_PROFILE,
            Self::Workspace => CODEX_WORKSPACE_PROFILE,
        }
    }
}

impl Serialize for CodexProfileBase {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

/// One profile as a conversation's `config.permissions` defines it. Each path appears once, the
/// last entry written for it winning.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct CodexDaemonProfile {
    /// The built-in profile it extends.
    pub(crate) extends: CodexProfileBase,
    /// Each entry, by its absolute path or Codex's own folder name.
    pub(crate) filesystem: BTreeMap<String, CodexFilesystemPermission>,
}

/// The random suffix shared by one conversation's permission profiles.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CodexProfileId(String);

impl CodexProfileId {
    /// Draws a fresh suffix for a start, resume or fork. Fails if the system cannot supply it.
    pub(crate) fn new() -> Result<Self, CodexError> {
        random_hex(8)
            .map(Self)
            .map_err(|error| CodexError::Transport {
                detail: "Could not create a Codex permission profile name.".to_owned(),
                cause: Some(Box::new(error)),
            })
    }
}

/// The name, folders and denies one conversation's profiles are built from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CodexProfileFolders {
    /// Shared by this conversation and its sandboxed servers until the next resume or fork.
    pub(crate) profile_id: CodexProfileId,
    /// The conversation's working folder: its worktree, absolute.
    pub(crate) working_directory: PathBuf,
    /// The checkout's Git paths, absent outside a repository.
    pub(crate) git: Option<ProtectedGitNames>,
    /// The credential paths no level may read, absolute.
    pub(crate) deny_paths: Vec<PathBuf>,
    /// The denies of the profile the person's own Codex settings select, which every level below
    /// YOLO keeps, as Codex does outside the app.
    pub(crate) personal_denies: Vec<CodexPersonalDeny>,
    /// The extra folders the person made writable in their own Codex home.
    pub(crate) additional_writable_folders: Vec<FilesystemPath>,
    /// The saved agents' own note folders at every permission level.
    pub(crate) memory_folders: Vec<PathBuf>,
    /// The selected relay's grant. Unwrapped copies need no channel access.
    pub(crate) command_channel: Option<Arc<CodexChannelFolders>>,
}

/// The thread members one level sets on start, resume, fork and a level move.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CodexLevelSettings {
    /// The profile id the thread selects.
    pub(crate) permissions: String,
    /// When Codex asks.
    pub(crate) approval_policy: CodexApprovalPolicy,
    /// Who answers its asks.
    pub(crate) approvals_reviewer: CodexApprovalsReviewer,
}

/// The connectors' defaults a level sets, as `apps._default` members only.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct CodexConnectorDefaults {
    /// How a connector's tools ask by default.
    #[serde(rename = "apps._default.default_tools_approval_mode")]
    pub(crate) default_tools_approval_mode: CodexConnectorApprovalMode,
    /// Who answers a connector's ask by default.
    #[serde(rename = "apps._default.approvals_reviewer")]
    pub(crate) approvals_reviewer: CodexApprovalsReviewer,
}

/// The `config` members that define every daemon profile and select one level's.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct CodexDaemonPermissionConfig {
    /// Every daemon profile, by its id.
    pub(crate) permissions: BTreeMap<String, CodexDaemonProfile>,
    /// The id of the profile the level selects.
    pub(crate) default_permissions: String,
}

/// The root of the repository a conversation in `folders` runs in: the parent of its common git
/// folder, which a linked worktree shares with its repository, else its working folder outside a
/// repository.
pub(crate) fn codex_repository_root(folders: &CodexProfileFolders) -> &Path {
    folders
        .git
        .as_ref()
        .map_or(folders.working_directory.as_path(), |git| {
            git.common_folder.parent().unwrap_or(&git.common_folder)
        })
}

/// The selected conversation profile, or Codex's built-in full access at YOLO.
pub(crate) fn compose_codex_profile_name(
    level: PermissionLevel,
    folders: &CodexProfileFolders,
) -> String {
    profile_name(level, &folders.profile_id)
}

/// A private profile name that a project's own settings cannot redefine ahead of the launch.
pub(crate) fn profile_name(level: PermissionLevel, id: &CodexProfileId) -> String {
    match level {
        PermissionLevel::Yolo => CODEX_FULL_ACCESS_PROFILE.to_owned(),
        PermissionLevel::Readonly
        | PermissionLevel::Ask
        | PermissionLevel::Reviewed
        | PermissionLevel::Sandboxed => {
            let suffix = &id.0;
            format!("sidekicks-{}-{suffix}", <&'static str>::from(level))
        }
    }
}

/// Who answers Codex's asks at a level: Codex's own automatic reviewer at Reviewed, which is what
/// that level means, and the person, through the daemon's approvals, at every other level.
pub(crate) fn compose_codex_approvals_reviewer(level: PermissionLevel) -> CodexApprovalsReviewer {
    match level {
        PermissionLevel::Reviewed => CodexApprovalsReviewer::AutoReview,
        PermissionLevel::Readonly
        | PermissionLevel::Ask
        | PermissionLevel::Sandboxed
        | PermissionLevel::Yolo => CodexApprovalsReviewer::User,
    }
}

/// When the level allows Codex to ask.
pub(crate) fn compose_codex_approval_policy(level: PermissionLevel) -> CodexApprovalPolicy {
    // Sandboxed never asks: a command the profile refuses fails with Codex's own sentence. YOLO
    // asks on request so Codex's own forced-removal check still reaches the person.
    match level {
        PermissionLevel::Sandboxed => CodexApprovalPolicy::Never,
        PermissionLevel::Readonly
        | PermissionLevel::Ask
        | PermissionLevel::Reviewed
        | PermissionLevel::Yolo => CodexApprovalPolicy::OnRequest,
    }
}

/// The built-in root of a daemon profile. YOLO selects full access directly.
pub(crate) fn codex_profile_base(level: PermissionLevel) -> Option<CodexProfileBase> {
    match level {
        PermissionLevel::Readonly => Some(CodexProfileBase::ReadOnly),
        PermissionLevel::Ask | PermissionLevel::Reviewed | PermissionLevel::Sandboxed => {
            Some(CodexProfileBase::Workspace)
        }
        PermissionLevel::Yolo => None,
    }
}

/// The members a level sends for one conversation.
pub(crate) fn compose_codex_level_settings(
    level: PermissionLevel,
    folders: &CodexProfileFolders,
) -> CodexLevelSettings {
    CodexLevelSettings {
        permissions: compose_codex_profile_name(level, folders),
        approval_policy: compose_codex_approval_policy(level),
        approvals_reviewer: compose_codex_approvals_reviewer(level),
    }
}

/// The connectors' defaults a level sets, only as `apps._default`, so a reviewer or approval mode
/// the person set for one app or tool keeps its own: `writes` below YOLO, so a tool not marked
/// read-only asks, and `approve` at YOLO. Codex reads a connector ask's reviewer from the `apps`
/// table before the conversation's, so it carries the level's too.
pub(crate) fn compose_codex_connector_defaults(level: PermissionLevel) -> CodexConnectorDefaults {
    let default_tools_approval_mode = match level {
        PermissionLevel::Yolo => CodexConnectorApprovalMode::Approve,
        PermissionLevel::Readonly
        | PermissionLevel::Ask
        | PermissionLevel::Reviewed
        | PermissionLevel::Sandboxed => CodexConnectorApprovalMode::Writes,
    };
    CodexConnectorDefaults {
        default_tools_approval_mode,
        approvals_reviewer: compose_codex_approvals_reviewer(level),
    }
}

/// The `config` members that define every daemon profile and select the level's. All four are
/// defined on every conversation, so a later level move selects one its config already holds;
/// `default_permissions` sits in `config` too, since a profile selected only through the thread
/// member breaks a service-wide tool-server reload.
pub(crate) fn compose_codex_permission_config(
    level: PermissionLevel,
    folders: &CodexProfileFolders,
) -> CodexDaemonPermissionConfig {
    CodexDaemonPermissionConfig {
        permissions: PermissionLevel::VARIANTS
            .iter()
            .filter_map(|&profile_level| {
                let profile = compose_codex_daemon_profile(profile_level, folders)?;
                Some((compose_codex_profile_name(profile_level, folders), profile))
            })
            .collect(),
        default_permissions: compose_codex_profile_name(level, folders),
    }
}

/// The levels a Codex session can run at, each named by the profile it selects: Codex's full
/// access at YOLO, and below it the daemon's profile name without its random suffix.
pub(crate) fn list_codex_modes(
    offers: impl Fn(PermissionLevel) -> bool,
    sandbox: &SandboxReadiness,
) -> Vec<ProviderMode> {
    PermissionLevel::VARIANTS
        .iter()
        .filter(|&&level| offers(level))
        .map(|&level| {
            let name = match level {
                PermissionLevel::Yolo => CODEX_FULL_ACCESS_PROFILE.to_owned(),
                PermissionLevel::Readonly
                | PermissionLevel::Ask
                | PermissionLevel::Reviewed
                | PermissionLevel::Sandboxed => {
                    format!("sidekicks-{}", <&'static str>::from(level))
                }
            };
            ProviderMode {
                id: FreeFormText::new(<&'static str>::from(level).to_owned())
                    .expect("a level's name is a short word"),
                name: FreeFormText::new(name).expect("a level's profile name is a short word"),
                unavailable_reason: if level == PermissionLevel::Sandboxed {
                    sandbox.reason()
                } else {
                    None
                },
            }
        })
        .collect()
}

/// The daemon's own profile for a level, or `None` at YOLO, which runs under Codex's full access.
/// Wrapped commands write the channel folder but cannot write requests. Credential and
/// personal denies are applied last, so a deny wins over every other entry for its path.
fn compose_codex_daemon_profile(
    level: PermissionLevel,
    folders: &CodexProfileFolders,
) -> Option<CodexDaemonProfile> {
    // `:workspace` makes both temporary folders writable by default. Only folders the person
    // named in their own settings join the writable workspace.
    let workspace_base = [
        (":tmpdir".to_owned(), CodexPathAccess::Read),
        (":slash_tmp".to_owned(), CodexPathAccess::Read),
    ];
    let extends = codex_profile_base(level)?;
    let mut entries = match extends {
        CodexProfileBase::ReadOnly => Vec::new(),
        CodexProfileBase::Workspace => workspace_base
            .into_iter()
            .chain(
                folders
                    .additional_writable_folders
                    .iter()
                    .map(|folder| (folder.as_str().to_owned(), CodexPathAccess::Write)),
            )
            .collect(),
    };
    if level == PermissionLevel::Sandboxed {
        entries.extend(compose_repository_entries(folders));
    }
    entries.extend(
        folders
            .memory_folders
            .iter()
            .map(|path| (compose_path_key(path), CodexPathAccess::Write)),
    );
    // The daemon alone writes its requests, so no command forges one to another party.
    if let Some(channel) = &folders.command_channel {
        entries.push((compose_path_key(&channel.folder), CodexPathAccess::Write));
        entries.push((compose_path_key(&channel.requests), CodexPathAccess::Read));
    }
    let mut filesystem = BTreeMap::new();
    for (path, access) in entries {
        filesystem.insert(path, CodexFilesystemPermission::Access(access));
    }
    apply_denies(
        &mut filesystem,
        &folders.deny_paths,
        &folders.personal_denies,
    );
    Some(CodexDaemonProfile {
        extends,
        filesystem,
    })
}

/// A terminal copy has no command channel or writable folders, and carries both sets of denies.
pub(crate) fn terminal_copy_permissions(
    deny_paths: &[PathBuf],
    personal_denies: &[CodexPersonalDeny],
) -> Result<CodexDaemonPermissionConfig, CodexError> {
    let id = profile_name(PermissionLevel::Readonly, &CodexProfileId::new()?);
    let mut filesystem = BTreeMap::new();
    apply_denies(&mut filesystem, deny_paths, personal_denies);
    let profile = CodexDaemonProfile {
        extends: CodexProfileBase::ReadOnly,
        filesystem,
    };
    Ok(CodexDaemonPermissionConfig {
        permissions: BTreeMap::from([(id.clone(), profile)]),
        default_permissions: id,
    })
}

fn apply_denies(
    filesystem: &mut BTreeMap<String, CodexFilesystemPermission>,
    deny_paths: &[PathBuf],
    personal_denies: &[CodexPersonalDeny],
) {
    for path in deny_paths {
        filesystem.insert(
            compose_path_key(path),
            CodexFilesystemPermission::Access(CodexPathAccess::Deny),
        );
    }
    for deny in personal_denies {
        insert_personal_deny(filesystem, deny);
    }
}

/// Writes `deny` over its path's entry. A scoped deny preserves the path's own access.
pub(crate) fn insert_personal_deny(
    filesystem: &mut BTreeMap<String, CodexFilesystemPermission>,
    deny: &CodexPersonalDeny,
) {
    let Some(subpath) = deny
        .subpath
        .as_deref()
        .filter(|subpath| *subpath != SCOPED_ROOT_SUBPATH)
    else {
        filesystem.insert(
            deny.path.clone(),
            CodexFilesystemPermission::Access(CodexPathAccess::Deny),
        );
        return;
    };
    let entry = filesystem
        .entry(deny.path.clone())
        .or_insert_with(|| CodexFilesystemPermission::Scoped(BTreeMap::new()));
    match entry {
        // The whole path is denied already.
        CodexFilesystemPermission::Access(CodexPathAccess::Deny) => {}
        CodexFilesystemPermission::Access(access) => {
            let held = *access;
            *entry = CodexFilesystemPermission::Scoped(BTreeMap::from([
                (SCOPED_ROOT_SUBPATH.to_owned(), held),
                (subpath.to_owned(), CodexPathAccess::Deny),
            ]));
        }
        CodexFilesystemPermission::Scoped(subpaths) => {
            subpaths.insert(subpath.to_owned(), CodexPathAccess::Deny);
        }
    }
}

// A linked checkout writes shared Git data and its own record. The common folder itself
// stays read-only, so a command cannot start an operation in the person's checkout.
fn compose_repository_entries(folders: &CodexProfileFolders) -> Vec<(String, CodexPathAccess)> {
    let Some(git) = &folders.git else {
        return Vec::new();
    };
    let mut entries = Vec::new();
    match git.checkout {
        SessionCheckout::RepositoryCheckout => {
            entries.push((compose_path_key(&git.common_folder), CodexPathAccess::Write));
        }
        SessionCheckout::LinkedWorktree => {
            entries.push((compose_path_key(&git.common_folder), CodexPathAccess::Read));
            entries.push((process_path(&git.pointer), CodexPathAccess::Read));
            entries.extend(
                git.shared_writable_folders
                    .iter()
                    .map(|path| (process_path(path), CodexPathAccess::Write)),
            );
            if let Some(record) = git.worktree_record.as_deref() {
                entries.push((process_path(record), CodexPathAccess::Write));
                for name in [
                    RECORD_COMMONDIR_FILE_NAME,
                    RECORD_GITDIR_FILE_NAME,
                    WORKTREE_CONFIG_FILE_NAME,
                ] {
                    entries.push((process_path(&record.join(name)), CodexPathAccess::Read));
                }
            }
        }
    }
    // Missing files beneath a writable folder need an explicit deny in Codex. A read
    // grant alone can leave the parent writable at that name.
    let denied = [
        git.attributes_file.as_path(),
        git.grafts_file.as_path(),
        git.alternates_file.as_path(),
    ];
    entries.extend(git.protected_paths().map(|path| {
        let access = if denied.contains(&path) {
            CodexPathAccess::Deny
        } else {
            CodexPathAccess::Read
        };
        (process_path(path), access)
    }));
    entries
}

fn compose_path_key(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::path::{Path, PathBuf};

    use sidekicks_contracts::free_form_string::FilesystemPath;
    use sidekicks_contracts::session::controls::methods::PermissionLevel;
    use sidekicks_provider::command::channel::REQUESTS_FOLDER;

    use super::{
        CodexFilesystemPermission, CodexPathAccess, CodexPersonalDeny, CodexProfileFolders,
        CodexProfileId, compose_codex_permission_config, compose_codex_profile_name,
    };

    const COMMAND_CHANNEL_FOLDER: &str = "/data/command-channels/session";

    const WORKTREE_RECORD: &str = "/work/repo/.git/worktrees/feature";

    const DAEMON_PROFILE_LEVELS: [PermissionLevel; 4] = [
        PermissionLevel::Readonly,
        PermissionLevel::Ask,
        PermissionLevel::Reviewed,
        PermissionLevel::Sandboxed,
    ];

    fn key(path: &Path) -> String {
        path.to_string_lossy().into_owned()
    }

    fn folders(working_directory: &Path, deny_paths: Vec<PathBuf>) -> CodexProfileFolders {
        CodexProfileFolders {
            profile_id: CodexProfileId::new().expect("the test can draw a profile id"),
            working_directory: working_directory.to_path_buf(),
            git: Some({
                let mut git =
                    sidekicks_provider::git_folder::protected_set::ProtectedGitNames::test_worktree(
                        working_directory,
                        Path::new("/work/repo/.git"),
                    );
                git.worktree_record = Some(PathBuf::from(WORKTREE_RECORD));
                git
            }),
            deny_paths,
            personal_denies: Vec::new(),
            additional_writable_folders: Vec::new(),
            memory_folders: Vec::new(),
            command_channel: Some(crate::exec_relay::CodexChannelFolders::new(
                PathBuf::from(COMMAND_CHANNEL_FOLDER),
                false,
            )),
        }
    }

    fn plain(access: CodexPathAccess) -> CodexFilesystemPermission {
        CodexFilesystemPermission::Access(access)
    }

    #[test]
    fn every_daemon_profile_lets_commands_write_the_channel_and_denies_every_deny_path() {
        let git_common_folder = PathBuf::from("/work/repo/.git");
        let channel_folder = PathBuf::from(COMMAND_CHANNEL_FOLDER);
        let requests_folder = channel_folder.join(REQUESTS_FOLDER);
        let denied_inside_channel = channel_folder.join("denied");
        let deny_paths = vec![
            PathBuf::from("/home/person/.ssh"),
            git_common_folder.join("config"),
            git_common_folder.clone(),
            requests_folder.clone(),
            denied_inside_channel,
        ];
        let mut worktree = folders(Path::new("/work/worktrees/feature"), deny_paths.clone());
        let extra = "/work/shared";
        worktree.additional_writable_folders = [extra, "/home/person/.ssh"]
            .map(|path| FilesystemPath::new(path.to_owned()).expect("an absolute folder"))
            .to_vec();
        let next = folders(&worktree.working_directory, deny_paths.clone());

        let config = compose_codex_permission_config(PermissionLevel::Yolo, &worktree);

        assert_eq!(config.permissions.len(), DAEMON_PROFILE_LEVELS.len());
        for level in DAEMON_PROFILE_LEVELS {
            let next_name = compose_codex_profile_name(level, &next);
            assert!(!config.permissions.contains_key(&next_name));
            let filesystem =
                &config.permissions[&compose_codex_profile_name(level, &worktree)].filesystem;
            assert_eq!(
                filesystem.get(extra),
                (level != PermissionLevel::Readonly)
                    .then_some(plain(CodexPathAccess::Write))
                    .as_ref(),
            );
            assert_eq!(
                filesystem[&key(&channel_folder)],
                plain(CodexPathAccess::Write),
                "{level:?} keeps the commands from the channel"
            );
            for denied in &deny_paths {
                assert_eq!(
                    filesystem[&key(denied)],
                    plain(CodexPathAccess::Deny),
                    "{level:?} lets {} through",
                    denied.display()
                );
            }
        }
        let worktree_directory = Path::new("/work/worktrees/feature");
        let without_denies = folders(worktree_directory, Vec::new());
        let config = compose_codex_permission_config(PermissionLevel::Readonly, &without_denies);
        for level in DAEMON_PROFILE_LEVELS {
            let filesystem =
                &config.permissions[&compose_codex_profile_name(level, &without_denies)].filesystem;
            assert_eq!(
                filesystem[&key(&requests_folder)],
                plain(CodexPathAccess::Read),
                "{level:?} lets commands write the daemon's requests"
            );
        }

        let name = compose_codex_profile_name(PermissionLevel::Sandboxed, &without_denies);
        let filesystem = &config.permissions[&name].filesystem;
        let worktree_record = PathBuf::from(WORKTREE_RECORD);
        for writable in [
            git_common_folder.join("objects"),
            git_common_folder.join("refs"),
            git_common_folder.join("logs"),
            git_common_folder.join("info"),
            worktree_record.clone(),
        ] {
            assert_eq!(
                filesystem[&key(&writable)],
                plain(CodexPathAccess::Write),
                "sandboxed commands cannot write {}",
                writable.display()
            );
        }
        for denied in [
            git_common_folder.join("info/attributes"),
            git_common_folder.join("info/grafts"),
            git_common_folder.join("objects/info/alternates"),
        ] {
            assert_eq!(filesystem[&key(&denied)], plain(CodexPathAccess::Deny));
        }
        for protected in [
            git_common_folder.clone(),
            git_common_folder.join("modules"),
            git_common_folder.join("hooks"),
            git_common_folder.join("config"),
            worktree_directory.join(".git"),
            worktree_record.join("commondir"),
            worktree_record.join("gitdir"),
            worktree_record.join("config.worktree"),
        ] {
            assert_eq!(
                filesystem[&key(&protected)],
                plain(CodexPathAccess::Read),
                "sandboxed commands can modify {}",
                protected.display()
            );
        }
    }

    #[test]
    fn a_personal_deny_reaches_every_level_below_yolo_and_not_yolo() {
        let worktree_directory = Path::new("/work/worktrees/feature");
        let mut worktree = folders(worktree_directory, Vec::new());
        worktree.personal_denies = vec![CodexPersonalDeny {
            path: "/home/person/secrets".to_owned(),
            subpath: None,
        }];

        let config = compose_codex_permission_config(PermissionLevel::Yolo, &worktree);

        for level in DAEMON_PROFILE_LEVELS {
            let filesystem =
                &config.permissions[&compose_codex_profile_name(level, &worktree)].filesystem;
            assert_eq!(
                filesystem.get("/home/person/secrets"),
                Some(&plain(CodexPathAccess::Deny)),
                "{level:?} drops the person's deny"
            );
        }
        let yolo = compose_codex_profile_name(PermissionLevel::Yolo, &worktree);
        assert_eq!(config.default_permissions, yolo);
        assert!(
            config
                .permissions
                .get(&yolo)
                .is_none_or(|profile| { !profile.filesystem.contains_key("/home/person/secrets") }),
            "YOLO carries the person's deny"
        );
    }

    #[test]
    fn a_scoped_personal_deny_reaches_the_profile_in_codex_form() {
        let mut worktree = folders(Path::new("/work/worktrees/feature"), Vec::new());
        worktree.personal_denies = vec![
            CodexPersonalDeny {
                path: ":workspace_roots".to_owned(),
                subpath: Some("**/*.env".to_owned()),
            },
            CodexPersonalDeny {
                path: ":tmpdir".to_owned(),
                subpath: Some("keys".to_owned()),
            },
        ];

        let config = compose_codex_permission_config(PermissionLevel::Ask, &worktree);

        for level in DAEMON_PROFILE_LEVELS {
            let filesystem =
                &config.permissions[&compose_codex_profile_name(level, &worktree)].filesystem;
            assert_eq!(
                filesystem.get(":workspace_roots"),
                Some(&CodexFilesystemPermission::Scoped(BTreeMap::from([(
                    "**/*.env".to_owned(),
                    CodexPathAccess::Deny
                )]))),
                "{level:?} loses the scoped deny"
            );
        }
        // A scoped deny under a path the level already sets keeps that access for the path itself.
        let ask = &config.permissions[&compose_codex_profile_name(PermissionLevel::Ask, &worktree)];
        assert_eq!(
            ask.filesystem.get(":tmpdir"),
            Some(&CodexFilesystemPermission::Scoped(BTreeMap::from([
                (".".to_owned(), CodexPathAccess::Read),
                ("keys".to_owned(), CodexPathAccess::Deny),
            ])))
        );
        let serialized = serde_json::to_value(&ask.filesystem).expect("a profile serializes");
        assert_eq!(
            serialized[":workspace_roots"],
            serde_json::json!({ "**/*.env": "deny" })
        );
    }
}
