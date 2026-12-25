//! The check a person's message makes of its session's working folder before anything of it is
//! written, so a folder that is lost refuses the send at once with its own cause rather than
//! leaving a message that later reads not delivered.
//!
//! - It reads the workspace the run will bind, as the run setup gate reads it; a session with no
//!   workspace, or one with no root yet, has nothing to check, but for a worktree preparation a
//!   stop cut short, whose tree recorded at its checkout is checked as a lost root is.
//! - A preparation under way reads as one cut short, so the workspace's preparation hold is tried
//!   first, never waited for: one held is a live preparation, which the run's setup waits for, and
//!   the send goes on; one taken is kept to the check's end, the workspace read again under it. A
//!   try never waits, so a send holding a session's appends adds no wait on a preparation hold.
//! - The mount's health is what the health re-probe holds now, probed once more where that is not
//!   `healthy`, so a folder that came back since the last pass sends; the send waits for that pass
//!   at most the bounded read's ceiling and then goes by the verdict held, the pass running on. A
//!   mount that cannot be reached refuses `session.workingFolder.missing`, one that holds another
//!   repository `session.workingFolder.identityMismatch`.
//! - On a healthy mount the workspace's root is read once, within the bounded read's ceiling, so a
//!   hung network folder cannot hold the send; a root in place runs no git command. A workspace a
//!   re-attach moved keeps its root unread: the gate prepares it again.
//! - A session's own worktree folder that is gone is followed or rebuilt at the run's setup while
//!   its branch is free or held by the tree itself where it moved, so the send goes on; where the
//!   branch stands is read as the run's setup reads it. A move can retire a tree while its folder
//!   stays on disk. The retired tree is unavailable for a send too. Only git's answer that a branch is
//!   gone refuses `session.worktree.branchGone`. A branch checked out in another folder, the
//!   repository's own checkout included, a gone root with no tree of the daemon's at it, a bound
//!   folder that is gone and a git that could not answer refuse `session.workingFolder.missing`.
//! - A `session.workingFolder.missing` names the mount only when its own folder cannot be reached,
//!   for `repoMount.move`; a lost root probes that folder once more, since a kept `healthy` is not
//!   probed again. While the folder stands it is named itself instead, for a move of the session
//!   there, since the project needs no new folder. A chat's refusal names neither: its folder is
//!   its own mount's, which neither move takes.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Weak};

use rusqlite::Connection;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::repo::mount::{ExecutionMode, RepoMountId, WorkspaceId, WorkspaceState};
use sidekicks_contracts::session::directory::{
    SessionWorkingFolderIdentityMismatchDetails, SessionWorkingFolderMissingDetails,
    SessionWorktreeBranchGoneDetails,
};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::text::TextError;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_ipc::registry::HandlerError;
use sidekicks_std::keyed_lock::KeyedLock;
use sidekicks_store::database::connection::read_pool::{
    DatabaseReadError, DatabaseReadPool, ReadLength,
};

use crate::folder::absence::is_folder_gone;
use crate::folder::moved_path::rebased_path;
use crate::git::process::GitRunner;
use crate::git::worktree::branch_standing::BranchStanding;
use crate::git::worktree::moved_tree::GoneTree;
use crate::git::worktree::watch::WorkingFolderWatcher;
use crate::repo::mount::health::current_verdict::RootVerdict;
use crate::repo::mount::health::{MountHealthReadError, RepoMountHealthReprobe};
use crate::row_guards::probe_filesystem_path;
use crate::run_setup_gates::execution_root::run_workspace::{
    RunBindingReadError, RunWorkspace, TreeBranch, read_preparing_tree, read_run_workspace,
    read_tree_at,
};
use crate::service::checkout::read_checkout_owners;
use crate::service::{read_paths, wire_path};
use crate::trust_envelope::same_location;

/// The statements the check's reads prepare that no other reading service's set holds: the
/// mount's own folder. The run's workspace and the tree at its root are the run setup gate's, and
/// a session's logged verdict the health re-probe's.
pub const LOST_FOLDER_CHECK_STATEMENT_CAPACITY: usize = 1;

const SELECT_MOUNT_ROOT_SQL: &str =
    "SELECT canonical_root FROM repo_mounts WHERE id = @repo_mount_id";

const TREE_GONE_MESSAGE: &str =
    "The session's worktree folder is gone and cannot be rebuilt, so the message was not sent.";
const TREE_UNAVAILABLE_MESSAGE: &str =
    "The session's worktree is no longer available, so the message was not sent.";

/// Why the check could not tell whether the session's working folder is in place.
#[derive(Debug, thiserror::Error)]
pub enum LostFolderError {
    /// The folder is lost, and the send is refused with its cause.
    #[error(transparent)]
    Refused(#[from] DomainError),
    /// The read pool did not run a read.
    #[error("the session's workspace could not be read")]
    Pool(#[from] DatabaseReadError),
    /// SQLite refused a read, or a stored row does not read as its type.
    #[error("the session's workspace rows could not be read")]
    Row(#[from] rusqlite::Error),
    /// The mount's health could not be read.
    #[error(transparent)]
    Health(#[from] MountHealthReadError),
    /// The project's folder is too long for the wire.
    #[error("the project's folder cannot be sent")]
    PathNotSendable(#[from] TextError),
}

impl From<RunBindingReadError> for LostFolderError {
    fn from(error: RunBindingReadError) -> Self {
        match error {
            RunBindingReadError::Read(error) => Self::Pool(error),
            RunBindingReadError::Row(error) => Self::Row(error),
        }
    }
}

impl From<LostFolderError> for HandlerError {
    /// A refusal is answered with its code; every other failure is a fault.
    fn from(error: LostFolderError) -> Self {
        match error {
            LostFolderError::Refused(refusal) => Self::Refused(refusal),
            fault @ (LostFolderError::Pool(_)
            | LostFolderError::Row(_)
            | LostFolderError::Health(_)
            | LostFolderError::PathNotSendable(_)) => Self::Internal(Box::new(fault)),
        }
    }
}

/// Refuses a send to a session whose working folder is lost. See the module doc.
pub struct LostFolderCheck {
    reads: Arc<DatabaseReadPool>,
    git: GitRunner,
    health: Arc<RepoMountHealthReprobe>,
    preparation_lock: Arc<KeyedLock<WorkspaceId>>,
    watches: Weak<WorkingFolderWatcher>,
}

impl LostFolderCheck {
    /// The check reading rows through `reads`, the mount's health from `health`, the session's
    /// branch through `git`, and trying a workspace's preparation hold in `preparation_lock`, the
    /// execution roots' own.
    pub fn new(
        reads: Arc<DatabaseReadPool>,
        git: GitRunner,
        health: Arc<RepoMountHealthReprobe>,
        preparation_lock: Arc<KeyedLock<WorkspaceId>>,
        watches: Weak<WorkingFolderWatcher>,
    ) -> Self {
        Self {
            reads,
            git,
            health,
            preparation_lock,
            watches,
        }
    }

    /// Refuses a send to `session_id` naming `workspace_id`, else to its newest workspace, whose
    /// folder is lost: `session.workingFolder.missing` for a project folder that cannot be reached
    /// or a working folder gone, `session.workingFolder.identityMismatch` for a project folder
    /// that holds another repository, and `session.worktree.branchGone` for a worktree folder
    /// gone with its branch. Writes nothing. Fails where the rows or the mount's health cannot be
    /// read.
    pub async fn refuse_lost_folder(
        &self,
        session_id: SessionId,
        workspace_id: Option<WorkspaceId>,
    ) -> Result<(), LostFolderError> {
        let workspace = self
            .reads
            .read(ReadLength::Short, move |connection| {
                read_run_workspace(connection, session_id, workspace_id, None)
            })
            .await?;
        let Some(workspace) = workspace else {
            return Ok(());
        };
        let parked = workspace.state == WorkspaceState::RootLost
            && workspace.execution_mode == ExecutionMode::BoundRoot;
        let root = workspace
            .fs_root
            .as_ref()
            .or(workspace.bound_root.as_ref().filter(|_| parked));
        match root.cloned() {
            Some(root) => self.refuse_lost_root(session_id, workspace, root).await,
            None => self.refuse_cut_tree(session_id, workspace).await,
        }
    }

    // A worktree preparation a stop cut short, `preparing` with no root: the daemon's tree it
    // worked in, where one stands recorded at its checkout, is checked as a lost root is, since the
    // run's setup brings that tree back. A live preparation reads the same and holds the
    // workspace's preparation hold, so the hold is tried without waiting: held, the setup waits for
    // that preparation and the send goes on; taken, the workspace is read again under it and
    // checked with the hold kept, a root it gained meanwhile as any root. Any other workspace with
    // no root has nothing to check.
    async fn refuse_cut_tree(
        &self,
        session_id: SessionId,
        workspace: RunWorkspace,
    ) -> Result<(), LostFolderError> {
        if workspace.cut_tree_preparation().is_none() {
            return Ok(());
        }
        let workspace_id = workspace.id;
        let Ok(_hold) = self.preparation_lock.try_acquire(workspace_id) else {
            return Ok(());
        };
        let held = self
            .reads
            .read(ReadLength::Short, move |connection| {
                read_run_workspace(connection, session_id, Some(workspace_id), None)
            })
            .await?;
        let Some(workspace) = held else {
            return Ok(());
        };
        if let Some(root) = workspace.fs_root.clone() {
            return self.refuse_lost_root(session_id, workspace, root).await;
        }
        let held = workspace.clone();
        let Some(checkout_root) = self
            .reads
            .read(ReadLength::Short, move |connection| {
                read_preparing_tree(connection, &held)
            })
            .await?
        else {
            return Ok(());
        };
        self.refuse_lost_root(session_id, workspace, checkout_root)
            .await
    }

    // Refuses the send where `root`, the folder `workspace` works in, is lost: the mount's verdict
    // first, then the root itself, and only once that is gone, the project's own folder and git.
    async fn refuse_lost_root(
        &self,
        session_id: SessionId,
        workspace: RunWorkspace,
        root: PathBuf,
    ) -> Result<(), LostFolderError> {
        let repo_mount_id = workspace.repo_mount_id;
        match self
            .health
            .current_root_verdict(repo_mount_id, session_id)
            .await?
        {
            RootVerdict::Healthy => {}
            RootVerdict::Unreachable => {
                return Err(project_unreachable(session_id, &workspace).into());
            }
            RootVerdict::IdentityMismatch { is_repository } => {
                return Err(DomainError::new(
                    "The session's project folder holds another repository now, so the message \
                     was not sent.",
                    RefusalCode::SessionWorkingFolderIdentityMismatch,
                )
                .with_detail(SessionWorkingFolderIdentityMismatchDetails {
                    session_id,
                    repo_mount_id: (!workspace.is_managed).then_some(repo_mount_id),
                    is_repository,
                })
                .into());
            }
        }
        // A root being made by a preparation under way is not read; a cut one has none.
        // An issued link hides this exact tree from standing reads until
        // active setup settles it under the owner's hold.
        if workspace.pending_link.is_some()
            || (workspace.state == WorkspaceState::Preparing && workspace.fs_root.is_some())
        {
            return Ok(());
        }
        // A move can retire an unlisted checkout while leaving all of its
        // files on disk. The bound folder cannot be readmitted as personal.
        if workspace.state == WorkspaceState::RootLost
            && workspace.bound_tree().is_some()
            && !workspace
                .checkout_root
                .as_deref()
                .zip(workspace.registered_root.as_deref())
                .is_some_and(|(picked, live)| same_location(workspace.place.as_ref(), picked, live))
        {
            return Err(folder_gone(
                session_id,
                Some(&workspace.canonical_root),
                TREE_UNAVAILABLE_MESSAGE,
            )?
            .into());
        }
        if probe_filesystem_path(&self.git, &root, workspace.place.as_ref())
            .await
            .is_reachable
        {
            // A move retires unlisted trees without deleting the person's files. No
            // standing tree means setup cannot rebuild this workspace on its branch.
            if workspace.state == WorkspaceState::RootLost
                && workspace.execution_mode == ExecutionMode::ProvisionedWorktree
                && self.standing_tree(&workspace, &root).await?.is_none()
            {
                return Err(folder_gone(
                    session_id,
                    Some(&workspace.canonical_root),
                    TREE_UNAVAILABLE_MESSAGE,
                )?
                .into());
            }
            return Ok(());
        }
        let project_folder = self
            .reads
            .read(ReadLength::Short, move |connection| {
                Ok::<_, LostFolderError>(read_mount_root(connection, repo_mount_id)?)
            })
            .await?;
        // A kept `healthy` verdict is not probed again, so a project folder gone since the last
        // pass is read here, on the lost path alone, and named as out of reach; a project folder
        // that is the root itself was just probed, so a hung one costs one probe's ceiling.
        let project_folder = match project_folder {
            Some(folder) => {
                if same_location(workspace.place.as_ref(), &folder, &root)
                    || !probe_filesystem_path(&self.git, &folder, workspace.place.as_ref())
                        .await
                        .is_reachable
                {
                    return Err(project_unreachable(session_id, &workspace).into());
                }
                Some(folder)
            }
            None => None,
        };
        match workspace.execution_mode {
            ExecutionMode::ProvisionedWorktree => {
                self.refuse_lost_tree(session_id, &workspace, &root, project_folder)
                    .await
            }
            ExecutionMode::BoundRoot if self.can_follow(&workspace, &root).await? => Ok(()),
            // A chat's folder is its own mount's, which no move of the session takes.
            ExecutionMode::BoundRoot => Err(folder_gone(
                session_id,
                project_folder.as_deref().filter(|_| !workspace.is_managed),
                "The session's working folder is gone, so the message was not sent.",
            )?
            .into()),
        }
    }

    // The gate follows a bound session only with its enclosing checkout.
    // A missing child in a checkout still in place is a missing folder.
    async fn can_follow(
        &self,
        workspace: &RunWorkspace,
        root: &Path,
    ) -> Result<bool, LostFolderError> {
        let (Some(id), Some(checkout)) =
            (workspace.bound_tree(), workspace.checkout_root.as_deref())
        else {
            return Ok(false);
        };
        let place = workspace.place.as_ref();
        if !matches!(is_folder_gone(&self.git, place, checkout).await, Ok(true)) {
            return Ok(false);
        }
        let mount = workspace.repo_mount_id;
        let owner = self
            .reads
            .read(ReadLength::Short, move |connection| {
                Ok::<_, LostFolderError>(read_checkout_owners(connection, mount, Some(id))?.pop())
            })
            .await?;
        let Some(owner) = owner.filter(|owner| same_location(place, &owner.checkout, checkout))
        else {
            return Ok(false);
        };
        let gone = GoneTree::registered(owner, workspace.place.clone());
        let Ok(BranchStanding::InTree(new)) = gone
            .standing(&self.git, self.watches.upgrade().as_deref())
            .await
        else {
            return Ok(false);
        };
        let Some(expected) = rebased_path(place, root, checkout, &new).map(PathBuf::from) else {
            return Ok(false);
        };
        Ok(crate::wsl::real_path(&self.git, place, &expected)
            .await
            .is_ok_and(|path| same_location(place, &expected, &path)))
    }

    async fn standing_tree(
        &self,
        workspace: &RunWorkspace,
        root: &Path,
    ) -> Result<Option<TreeBranch>, LostFolderError> {
        let folder = root.to_path_buf();
        let mount = workspace.repo_mount_id;
        let expected = workspace.preparing_worktree_id.or(workspace.checkout_tree);
        self.reads
            .read(ReadLength::Short, move |connection| {
                Ok::<_, LostFolderError>(read_tree_at(connection, mount, &folder, expected)?)
            })
            .await
    }

    // The worktree folder `root` of `workspace` is gone while the project's own folder,
    // `project_folder`, stands: the send goes on while its branch is free or held by the tree
    // itself, for the run's setup to rebuild the tree or follow it.
    async fn refuse_lost_tree(
        &self,
        session_id: SessionId,
        workspace: &RunWorkspace,
        root: &Path,
        project_folder: Option<PathBuf>,
    ) -> Result<(), LostFolderError> {
        let Some(project_folder) = project_folder else {
            return Err(folder_gone(session_id, None, TREE_GONE_MESSAGE)?.into());
        };
        let Some(TreeBranch {
            worktree_id,
            branch,
            registration,
            ..
        }) = self.standing_tree(workspace, root).await?
        else {
            return Err(folder_gone(session_id, Some(&project_folder), TREE_GONE_MESSAGE)?.into());
        };
        let gone = GoneTree {
            worktree_id,
            repo_mount_id: workspace.repo_mount_id,
            repository: project_folder.clone(),
            old_root: root.to_owned(),
            registration,
            branch: branch.as_str().to_owned(),
            place: workspace.place.clone(),
        };
        let standing = gone
            .standing(&self.git, self.watches.upgrade().as_deref())
            .await;
        match standing {
            Ok(BranchStanding::Free | BranchStanding::InTree(_)) => Ok(()),
            Ok(BranchStanding::Elsewhere(_)) => Err(folder_gone(
                session_id,
                Some(&project_folder),
                "The session's worktree folder is gone and its branch is checked out in another \
                 folder, so the message was not sent.",
            )?
            .into()),
            Ok(BranchStanding::Gone) => Err(DomainError::new(
                "The session's worktree folder and its branch are both gone, so the message was \
                 not sent.",
                RefusalCode::SessionWorktreeBranchGone,
            )
            .with_detail(SessionWorktreeBranchGoneDetails {
                session_id,
                branch,
                path: wire_path(&project_folder)?,
            })
            .into()),
            Err(error) => Err(
                folder_gone(session_id, Some(&project_folder), TREE_GONE_MESSAGE)?
                    .with_source(error)
                    .into(),
            ),
        }
    }
}

// `session.workingFolder.missing` for `session_id`, whose project folder cannot be reached, naming
// `workspace`'s mount for `repoMount.move`, except a chat's own, which that move refuses.
fn project_unreachable(session_id: SessionId, workspace: &RunWorkspace) -> DomainError {
    DomainError::new(
        "The session's project folder cannot be reached, so the message was not sent.",
        RefusalCode::SessionWorkingFolderMissing,
    )
    .with_detail(SessionWorkingFolderMissingDetails {
        session_id,
        repo_mount_id: (!workspace.is_managed).then_some(workspace.repo_mount_id),
        path: None,
    })
}

// `session.workingFolder.missing` for `session_id`, whose project folder stands, saying `message`
// and naming `project_folder` for a move of the session there; `None` for a mount no longer stored
// and for a chat's own folder. Fails where the folder is too long for the wire.
fn folder_gone(
    session_id: SessionId,
    project_folder: Option<&Path>,
    message: &'static str,
) -> Result<DomainError, TextError> {
    Ok(
        DomainError::new(message, RefusalCode::SessionWorkingFolderMissing).with_detail(
            SessionWorkingFolderMissingDetails {
                session_id,
                repo_mount_id: None,
                path: project_folder.map(wire_path).transpose()?,
            },
        ),
    )
}

// The project's own folder, the mount's canonical root; `None` for a mount no longer stored.
fn read_mount_root(
    connection: &Connection,
    repo_mount_id: RepoMountId,
) -> Result<Option<PathBuf>, rusqlite::Error> {
    let repo_mount_id = repo_mount_id.text();
    Ok(read_paths(
        connection,
        SELECT_MOUNT_ROOT_SQL,
        &[("@repo_mount_id", &repo_mount_id.as_str())],
    )?
    .into_iter()
    .next())
}
