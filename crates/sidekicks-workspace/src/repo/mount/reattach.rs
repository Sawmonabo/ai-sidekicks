//! The re-attach: the recovery for a mount whose folder holds another repository than the one
//! attached there. The old row turns `detached` and a new `attached` row takes its root under the
//! same project, anchored on the repository git finds there now; no detach cascade runs, so the
//! project, its sessions and the folder are untouched. A lost mount's move to a picked folder
//! holding its repository commits through the same write, the new row taking the picked root (see
//! `moved_folder`).
//!
//! - The refusals are decided before the write and tested again inside it, so a refusal writes
//!   nothing.
//! - Each workspace moves to the new mount keeping its id, mode and root. One with a root turns
//!   `preparing` in the same write, its root kept, so no run binds it before it is admitted again;
//!   events cannot share the mount write, so after the commit each is admitted again in place under
//!   its preparation hold, by this service or by a run's gate, whichever comes first. One whose
//!   root git does not list for the new repository turns `rootLost` with why, and one still in its
//!   first preparation has its bound folder admitted the same way.
//! - Each tree the daemon made moves to the new mount in the same write when the new repository
//!   lists its folder; any other is retired and stamped cleaned there, so its folder stays on disk
//!   as it is and no sweep removes it. Its `worktree.retired` follows the commit. A tree's kept
//!   copies stay on the old mount.
//! - A move carries each owner's captures of the repository to the new folder's name (see
//!   `moved_captures`).
//! - Once the write commits, the project attach notice is raised, as an attach raises it, so what
//!   reads the projects' folders reads them again.
//! - Each session on the new mount hears its first health naming the mount it replaced, so what
//!   the session drew for the ended mount ends on that fact. The write records it owed and the
//!   health re-probe's pass of the new mount sends it, so a send that fails or that a stop cuts
//!   off is sent by a later pass.

use std::collections::HashSet;
use std::error::Error;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};

use futures::future::BoxFuture;
use notify::{RecommendedWatcher, Watcher};
use rusqlite::{Connection, OptionalExtension, named_params};
use sidekicks_contracts::project::ProjectId;
use sidekicks_contracts::repo::folders::{
    RepoMountReattachResponse, RepoMountRequest, RepoMountRootResolutionReason,
};
use sidekicks_contracts::repo::mount::{RepoMountHealth, RepoMountId, WorkspaceId};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::worktree::lifecycle::{RunningHolder, WorktreeId};
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_ipc::registry::HandlerError;
#[cfg(test)]
use sidekicks_std::pause_point::PausePoint;
use sidekicks_std::settle_all::{SettleFailures, settle_all};
use sidekicks_store::database::connection::read_pool::{
    DatabaseReadError, DatabaseReadPool, ReadLength,
};
use sidekicks_store::database::stored_column::{optional_text_column, text_column};
use sidekicks_store::database::writer::{DatabaseWriter, WriteError};
use sidekicks_store::events::session::appender::{SessionEventEmitError, SessionEventLinkage};

use self::moved_captures::{CaptureCarryError, CommonFolderColumn, RUN_CONTEXT_COMMON_FOLDER};
use self::write::{
    DETACH_OLD_MOUNT_STATEMENT, IDENTITY_HOLDER_STATEMENT, RUNNING_RUN_STATEMENT, ReattachBindings,
    ReattachWritten, RebasedWorkspace, read_written, reattach_statements,
};
use crate::event_emitter::WorkspaceEventEmitter;
use crate::execution_root::{ExecutionRootError, ExecutionRootService};
use crate::folder::canonical_path::canonical_folder_path;
use crate::git::turn_snapshot::capture_folder::capture_folder_name;
use crate::git::turn_snapshot::capture_folder::carry::{CaptureCarry, WrittenCarry};
use crate::git::turn_snapshot::repack::CapturePacking;
use crate::git::worktree::event_emitter::{EmitWorktreeEventInput, WorktreeEventEmitter};
use crate::git::worktree::rows::LIVE_WORKTREE_STATE_PREDICATE;
use crate::projector::{HealthProjectionError, RepoMountHealthRow};
use crate::repo::errors::RepoRefusal;
use crate::repo::mount::SELECT_IDENTITY_HOLDER_SQL;
use crate::repo::mount::attach_notice::ProjectAttachNotice;
use crate::repo::mount::health::{
    MountHealthProbeError, MountPassFailure, RepoMountHealthReprobe, probe_repo_mount_health,
};
use crate::repo::mount::service::detach::read_running_run;
use crate::repo::mount::service::new_repo_mount_id;
use crate::repo::root_resolver::RepoRootResolver;
use crate::service::{AttachedMount, WorkspaceService, WorkspaceServiceError, root_mismatch};
use crate::trust_envelope::components_equal;

pub mod moved_captures;
mod moved_folder;
mod moved_workspace;
mod write;

/// The statements the re-attach's reads keep prepared on each read connection: the running run,
/// the holder of the repository, the mount's live trees, a move's recorded first commit and
/// workspace paths, the mounts whose captures are still to be carried, a carry's record, whether a
/// mount ended, and the stored common folders of the run contexts and the command windows a carry
/// rewrites.
pub const REPO_MOUNT_REATTACH_SERVICE_STATEMENT_CAPACITY: usize = 10;

// What a log line names a failed follow-up's group as.
const FOLLOW_UP_OPERATION: &str = "a re-attach's follow-ups";

// The daemon's live trees on the old mount, whose folders the new repository's list is read for.
static SELECT_LIVE_WORKTREES_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT id, fs_root FROM worktrees
  WHERE repo_mount_id = @repo_mount_id AND {}",
        *LIVE_WORKTREE_STATE_PREDICATE
    )
});

/// Why a running run could not be read as its holder; the implementation's own failure is the
/// cause.
#[derive(Debug, thiserror::Error)]
#[error("a run in the project could not be read")]
pub struct RunningHolderLookupError(#[source] pub Box<dyn Error + Send + Sync>);

/// Where the re-attach reads what a running run is, an agent's run with its agent or a workflow
/// run, so its conflict can name who holds the folder.
pub trait RunningHolderLookup: Send + Sync {
    /// The run `run_id`, an agent run's or a workflow run's id, of `session_id`. Fails when the
    /// read fails or an agent run's session log names no agent for it.
    fn read_running_holder<'a>(
        &'a self,
        session_id: &'a SessionId,
        run_id: &'a str,
    ) -> BoxFuture<'a, Result<RunningHolder, RunningHolderLookupError>>;
}

/// One thing a committed re-attach owed after its write that did not happen.
#[derive(Debug, thiserror::Error)]
pub enum RepoMountReattachFollowUpFailure {
    /// A workspace or tree the write moved could not be read into its typed facts.
    #[error("a row the re-attach moved could not be read")]
    Rows(#[source] rusqlite::Error),
    /// A retired tree's `worktree.retired` was not appended.
    #[error("an event the re-attach owed was not appended")]
    Announcement(#[source] SessionEventEmitError),
    /// A moved workspace could not be admitted again.
    #[error("workspace {workspace_id} could not be admitted again on the new mount")]
    MovedWorkspace {
        /// The workspace.
        workspace_id: WorkspaceId,
        /// Why.
        #[source]
        source: ExecutionRootError,
    },
    /// The new mount's first health did not reach every session on it; its record keeps it owed
    /// and the next health pass sends it.
    #[error("the new mount's first health did not reach every session on it")]
    FirstVerdict(#[source] Arc<MountPassFailure>),
    /// A move's captures were not carried to the new folder; the next start's carry finishes it.
    #[error("a move's captures were not carried to the new folder")]
    Captures(#[source] CaptureCarryError),
}

/// Why a re-attach failed: a refusal the wire carries, a failure inside the daemon before the
/// write committed, or follow-ups a committed re-attach did not finish.
#[derive(Debug, thiserror::Error)]
pub enum RepoMountReattachError {
    /// The call was refused with its code; nothing was written.
    #[error(transparent)]
    Refused(#[from] DomainError),
    /// The workspace service failed inside the daemon.
    #[error(transparent)]
    Workspace(WorkspaceServiceError),
    /// The mount's rows did not reach the database.
    #[error("the repo mount's rows did not reach the database")]
    Read(#[from] DatabaseReadError),
    /// A stored row could not be read into its typed facts.
    #[error("a repo mount, worktree or run row could not be read")]
    Row(#[from] rusqlite::Error),
    /// The re-attach's write was not kept.
    #[error("the re-attach's write was not kept")]
    Write(#[from] WriteError),
    /// The mount's health probe and its row did not belong together.
    #[error(transparent)]
    HealthProjection(#[from] HealthProjectionError),
    /// A folder could not be resolved: the new root, to hold it against the cleanup, a tree's, to
    /// compare it with the ones git lists, or a moved repository's old or new common folder, to
    /// name its captures.
    #[error("the new root, a worktree's or a moved repository's folder could not be resolved")]
    Folder(#[source] io::Error),
    /// The run that holds the folder could not be read.
    #[error(transparent)]
    Holder(#[from] RunningHolderLookupError),
    /// The re-attach committed, but something it owed after the write did not happen; the rows
    /// are the truth and a moved workspace is admitted again at its next run.
    #[error(
        "repo mount {replaced_repo_mount_id} was re-attached as {repo_mount_id}, but a follow-up \
         failed: a retired tree announced, a workspace admitted again or a session told the new \
         health"
    )]
    FollowUpIncomplete {
        /// The new mount.
        repo_mount_id: RepoMountId,
        /// The mount it replaced.
        replaced_repo_mount_id: RepoMountId,
        /// Every follow-up that failed, boxed to keep the error small.
        #[source]
        source: Box<SettleFailures<RepoMountReattachFollowUpFailure>>,
    },
}

/// What the re-attach runs with; `W` is the worktree setup card's file watch.
pub struct RepoMountReattachServiceDeps<W = RecommendedWatcher> {
    /// The writer the re-attach's one write goes through.
    pub writer: Arc<DatabaseWriter>,
    /// The read pool, sized with [`REPO_MOUNT_REATTACH_SERVICE_STATEMENT_CAPACITY`].
    pub reads: Arc<DatabaseReadPool>,
    /// The workspace lifecycle, through which a moved workspace is admitted again.
    pub workspaces: Arc<WorkspaceService>,
    /// The owner of every workspace's preparation hold.
    pub execution_roots: Arc<ExecutionRootService<W>>,
    /// Where a moved workspace's `workspace.preparing` goes.
    pub events: Arc<WorkspaceEventEmitter>,
    /// Where each tree the re-attach retired is announced, as a removal announces it.
    pub worktree_events: Arc<WorktreeEventEmitter>,
    /// Resolves the folder again exactly as attach resolves a path.
    pub resolver: RepoRootResolver,
    /// Reads what a running run is.
    pub holders: Arc<dyn RunningHolderLookup>,
    /// The capture folders' packing, through which a move renames each owner's capture folder.
    pub packing: Arc<CapturePacking>,
    /// The daemon's data folder, which holds each owner's folder.
    pub data_folder: PathBuf,
    /// Every stored common folder of a capture's repository outside this crate's tables, which a
    /// move rewrites beside the run contexts' own.
    pub common_folder_columns: Vec<CommonFolderColumn>,
    /// Raised once a re-attach or a move commits, since the project's folder is a new mount's.
    pub attach_notice: Arc<ProjectAttachNotice>,
    /// The mounts' health re-probe, whose pass of the new mount sends its first verdict.
    pub health: Arc<RepoMountHealthReprobe>,
}

// Where a re-attach's new mount goes: the old root for a re-attach in place, the picked one for a
// move, with the repository's anchor and first commit there and the workspace paths that follow.
struct ReattachTarget {
    local_path: PathBuf,
    canonical_root: PathBuf,
    common_folder: Option<PathBuf>,
    root_commit: Option<String>,
    rebased_workspaces: Vec<RebasedWorkspace>,
}

/// Re-attaches a mount whose folder holds another repository now, or moves a lost one to a picked
/// folder holding its repository, keeping the project's sessions and every workspace id. See the
/// module doc.
pub struct RepoMountReattachService<W = RecommendedWatcher> {
    writer: Arc<DatabaseWriter>,
    reads: Arc<DatabaseReadPool>,
    workspaces: Arc<WorkspaceService>,
    execution_roots: Arc<ExecutionRootService<W>>,
    events: Arc<WorkspaceEventEmitter>,
    worktree_events: Arc<WorktreeEventEmitter>,
    resolver: RepoRootResolver,
    holders: Arc<dyn RunningHolderLookup>,
    packing: Arc<CapturePacking>,
    data_folder: PathBuf,
    // The run contexts' common folder first, then the deps' columns.
    common_folder_columns: Vec<CommonFolderColumn>,
    attach_notice: Arc<ProjectAttachNotice>,
    health: Arc<RepoMountHealthReprobe>,
    /// Where a test holds a re-attach between its checks and its write.
    #[cfg(test)]
    pub(crate) write_pause: PausePoint,
    /// Where a test holds a carry between its read and its write.
    #[cfg(test)]
    pub(crate) carry_write_pause: PausePoint,
    /// Where a test holds a re-attach between its committed write and its carry's end of wait.
    #[cfg(test)]
    pub(crate) written_pause: PausePoint,
}

impl<W: Watcher + Send + 'static> RepoMountReattachService<W> {
    /// The service over `deps`.
    pub fn new(deps: RepoMountReattachServiceDeps<W>) -> Self {
        Self {
            writer: deps.writer,
            reads: deps.reads,
            workspaces: deps.workspaces,
            execution_roots: deps.execution_roots,
            events: deps.events,
            worktree_events: deps.worktree_events,
            resolver: deps.resolver,
            holders: deps.holders,
            packing: deps.packing,
            data_folder: deps.data_folder,
            common_folder_columns: [RUN_CONTEXT_COMMON_FOLDER]
                .into_iter()
                .chain(deps.common_folder_columns)
                .collect(),
            attach_notice: deps.attach_notice,
            health: deps.health,
            #[cfg(test)]
            write_pause: PausePoint::default(),
            #[cfg(test)]
            carry_write_pause: PausePoint::default(),
            #[cfg(test)]
            written_pause: PausePoint::default(),
        }
    }

    /// Re-attaches the mount at its root under the same project, answering the new mount.
    /// Refuses, writing nothing: `repoMount.notFound` for a mount that is not attached,
    /// `repoMount.managed` for a chat's managed workspace, `repoMount.reattachRefused` when the
    /// mount does not read `identityMismatch`, `repoMount.rootResolutionFailed` when the folder is
    /// no repository (`notARepository`), resolves to another root (`rootMismatch`) or git cannot
    /// answer for it, `repoMount.reattachConflict` naming the session and the run while a run, an
    /// agent's or a workflow's, is live anywhere in the project, and `repoMount.alreadyAttached`
    /// when another attached mount holds the folder's repository. Fails with
    /// [`RepoMountReattachError::FollowUpIncomplete`] when it committed but an event or a moved
    /// workspace's admission did not follow.
    pub async fn reattach(
        &self,
        request: &RepoMountRequest,
    ) -> Result<RepoMountReattachResponse, RepoMountReattachError> {
        let repo_mount_id = request.repo_mount_id;
        let mount = self.require_project_mount(repo_mount_id).await?;
        match self.probe_health(&mount).await? {
            RepoMountHealth::IdentityMismatch {
                is_repository: true,
                ..
            } => {}
            RepoMountHealth::IdentityMismatch {
                is_repository: false,
                ..
            } => {
                return Err(RepoRefusal::RootResolutionFailed {
                    reason: RepoMountRootResolutionReason::NotARepository,
                    detail: None,
                }
                .into());
            }
            RepoMountHealth::Healthy { .. } | RepoMountHealth::Unreachable { .. } => {
                return Err(RepoRefusal::ReattachRefused { repo_mount_id }.into());
            }
        }
        // Resolved exactly as attach resolves a path; the new row takes the old one's root.
        let resolution = self
            .resolver
            .resolve_canonical_root(&mount.canonical_root)
            .await?;
        if resolution.canonical_root != mount.canonical_root {
            return Err(root_mismatch().into());
        }
        let root_commit = self
            .resolver
            .read_root_commit(mount.place.as_ref(), &resolution.canonical_root)
            .await?;
        let target = ReattachTarget {
            local_path: mount.local_path.clone(),
            canonical_root: resolution.canonical_root,
            common_folder: Some(resolution.common_folder),
            root_commit,
            rebased_workspaces: Vec::new(),
        };
        self.commit(&mount, target).await
    }

    async fn require_project_mount(
        &self,
        repo_mount_id: RepoMountId,
    ) -> Result<AttachedMount, RepoMountReattachError> {
        let mount = self
            .workspaces
            .require_attached_mount(repo_mount_id)
            .await?;
        if mount.managed_session_id.is_some() {
            return Err(RepoRefusal::MountManaged { repo_mount_id }.into());
        }
        Ok(mount)
    }

    // Ends `mount` and attaches `target` under its project in one write once no run holds the
    // project and no other mount holds the repository or the root, then owes each follow-up.
    async fn commit(
        &self,
        mount: &AttachedMount,
        target: ReattachTarget,
    ) -> Result<RepoMountReattachResponse, RepoMountReattachError> {
        let repo_mount_id = mount.id;
        // The new root stands for the mount the write attaches there and for every folder inside
        // it the write moves a workspace into, so its one hold, kept until the write commits,
        // keeps the cleanup from deleting any of them. Taken before every check below, so a
        // folder the cleanup deleted while the hold waited is decided by those checks and by
        // each moved workspace's admission after the commit.
        let _written = self
            .workspaces
            .occupancy()
            .hold_root_for_write(&target.canonical_root)
            .await
            .map_err(RepoMountReattachError::Folder)?;
        let canonical_root = target.canonical_root.to_string_lossy().into_owned();
        let common_dir = target
            .common_folder
            .as_ref()
            .map(|folder| folder.to_string_lossy().into_owned());
        self.refuse_running_run(repo_mount_id).await?;
        self.refuse_identity_holder(repo_mount_id, common_dir.as_deref(), &canonical_root)
            .await?;
        let is_moved = !components_equal(&target.canonical_root, &mount.canonical_root);
        if is_moved && common_dir.is_some() {
            // A repair that did not finish refuses the move before its write, so no tree is
            // retired over a failure that would pass; a tree the new folder's repository never
            // held stays unlisted and is retired below.
            self.resolver
                .repair_working_trees(None, &target.canonical_root)
                .await?;
        }
        let old_common_dir = mount
            .common_folder_anchor
            .as_ref()
            .map(|folder| folder.to_string_lossy().into_owned());
        let bindings = ReattachBindings {
            repo_mount_id,
            new_repo_mount_id: new_repo_mount_id(),
            is_moved,
            old_common_dir,
            common_dir,
            local_path: target.local_path.to_string_lossy().into_owned(),
            canonical_root,
            root_commit: target.root_commit,
            listed_worktree_ids: if target.common_folder.is_some() {
                self.read_listed_worktree_ids(repo_mount_id, &target.canonical_root)
                    .await?
            } else {
                "[]".to_owned()
            },
            rebased_workspaces: target.rebased_workspaces,
            now: WireInstant::now(),
        };
        // Pending from before the write, so a capture folder of any name the move carries waits
        // for the write and opens only once it is carried, whatever runs between the write and
        // the carry. Nothing between here and the write's end takes a checkout lock or opens a
        // capture folder, so an opener waiting on it holds up nothing the write needs. It is of the
        // mount's lineage, which the mount the write makes keeps.
        let carry_write = if let (Some(old_anchor), Some(new_anchor)) =
            (&mount.common_folder_anchor, &target.common_folder)
        {
            let moved_from = if is_moved {
                vec![old_anchor.to_path_buf()]
            } else {
                Vec::new()
            };
            let move_carry = CaptureCarry::new(mount.lineage_id, &moved_from, new_anchor)
                .await
                .map_err(|unresolved| RepoMountReattachError::Folder(unresolved.into()))?;
            let replaced_name = capture_folder_name(mount.lineage_id, old_anchor)
                .await
                .map_err(RepoMountReattachError::Folder)?;
            Some(self.packing.carries().expect_write(
                repo_mount_id,
                old_anchor.to_path_buf(),
                replaced_name,
                bindings.new_repo_mount_id,
                move_carry,
            ))
        } else {
            None
        };
        #[cfg(test)]
        self.write_pause.pass().await;

        let results = match self.writer.write(reattach_statements(&bindings)).await {
            Ok(results) => results,
            Err(error) => {
                // A refused move renames nothing: its carry goes before any opener looks again.
                drop(carry_write);
                return Err(self.refusal_of_write(error, &bindings).await);
            }
        };
        #[cfg(test)]
        self.written_pause.pass().await;
        let carry = carry_write.map(|write| write.written());
        self.attach_notice.raise();
        let new_repo_mount_id = bindings.new_repo_mount_id;
        let mut failures = Vec::new();
        let written = match read_written(&results) {
            Ok(written) => written,
            Err(unread) => {
                failures.push(RepoMountReattachFollowUpFailure::Rows(unread));
                ReattachWritten {
                    moved_workspaces: Vec::new(),
                    retired_worktrees: Vec::new(),
                    project_id: None,
                }
            }
        };
        tracing::info!(
            project_id = ?written.project_id,
            %new_repo_mount_id,
            replaced_repo_mount_id = %repo_mount_id,
            "repo.attached"
        );

        // The re-attach is committed: every follow-up is tried, and the failures answered together.
        // The captures go first, so a run admitted on the new mount finds them at the new name. A
        // chain the ended mount could not make is tried again now, with this move's folders; one
        // still unmade is held, which the new mount's health tells, until an opener's ask makes it.
        let carry = match carry {
            None => None,
            Some(WrittenCarry::Made(carry)) => (is_moved || carry.is_rename()).then_some(carry),
            Some(WrittenCarry::Unmade(unmade)) => {
                match self.packing.carries().make(&unmade).await {
                    Ok(carry) => carry,
                    Err(still_unmade) => {
                        tracing::warn!(
                            %new_repo_mount_id,
                            error = &still_unmade as &(dyn Error + 'static),
                            "a moved project's captures still cannot be carried; its capture folders \
                             open for no one until they can"
                        );
                        None
                    }
                }
            }
        };
        if let Some(carry) = &carry
            && let Err(failure) = self.carry_captures(new_repo_mount_id, carry).await
        {
            failures.push(RepoMountReattachFollowUpFailure::Captures(failure));
        }
        for (worktree_id, session_id) in written.retired_worktrees {
            let retired = self
                .worktree_events
                .emit_worktree_retired(
                    // The tree's own session, as a removal's event names it.
                    EmitWorktreeEventInput {
                        session_id,
                        worktree_id,
                        repo_mount_id: Some(repo_mount_id),
                        workspace_id: None,
                        actor: None,
                    },
                    None,
                    SessionEventLinkage::default(),
                )
                .await;
            if let Err(failure) = retired {
                failures.push(RepoMountReattachFollowUpFailure::Announcement(failure));
            }
        }
        for workspace_id in written.moved_workspaces {
            let hold = self.execution_roots.hold_preparation(workspace_id).await;
            if let Err(source) = self.prepare_moved_workspace_held(&hold).await {
                failures.push(RepoMountReattachFollowUpFailure::MovedWorkspace {
                    workspace_id,
                    source,
                });
            }
        }
        // The health pass is the one sender of the owed first verdict, so no other pass of the new
        // mount can send it beside this one.
        if let Err(failure) = self.health.reprobe_mount(new_repo_mount_id).await {
            failures.push(RepoMountReattachFollowUpFailure::FirstVerdict(failure));
        }

        let outcomes: Vec<Result<(), RepoMountReattachFollowUpFailure>> =
            failures.into_iter().map(Err).collect();
        settle_all(outcomes, FOLLOW_UP_OPERATION).map_err(|source| {
            RepoMountReattachError::FollowUpIncomplete {
                repo_mount_id: new_repo_mount_id,
                replaced_repo_mount_id: repo_mount_id,
                source: Box::new(source),
            }
        })?;
        Ok(RepoMountReattachResponse {
            repo_mount_id: new_repo_mount_id,
        })
    }

    // The mount's health now, read against its anchor; git that cannot answer refuses as the
    // resolver refused.
    async fn probe_health(
        &self,
        mount: &AttachedMount,
    ) -> Result<RepoMountHealth, RepoMountReattachError> {
        let health_row = RepoMountHealthRow {
            canonical_root: &mount.canonical_root,
            place: mount.place.as_ref(),
            common_dir_anchor: mount.common_folder_anchor.as_deref(),
        };
        match probe_repo_mount_health(&self.resolver, &health_row).await {
            Ok(health) => Ok(health),
            Err(MountHealthProbeError::GitUnanswered(refusal)) => Err(refusal.into()),
            Err(MountHealthProbeError::Projection(error)) => Err(error.into()),
        }
    }

    // The ids of the daemon's live trees on the mount whose folders git lists for the repository
    // at `root` now, as the JSON array the move binds.
    async fn read_listed_worktree_ids(
        &self,
        repo_mount_id: RepoMountId,
        root: &Path,
    ) -> Result<String, RepoMountReattachError> {
        let mut listed = HashSet::new();
        for root in self.resolver.list_working_trees(root).await? {
            listed.insert(
                canonical_folder_path(&root)
                    .await
                    .map_err(RepoMountReattachError::Folder)?,
            );
        }
        let live = self
            .reads
            .read(ReadLength::Short, move |connection| {
                read_live_worktrees(connection, repo_mount_id)
            })
            .await?;
        let mut listed_ids = Vec::new();
        for (worktree_id, fs_root) in live {
            let folder = canonical_folder_path(&fs_root)
                .await
                .map_err(RepoMountReattachError::Folder)?;
            if listed.contains(&folder) {
                listed_ids.push(worktree_id.text().as_str().to_owned());
            }
        }
        Ok(serde_json::Value::from(listed_ids).to_string())
    }

    // Refuses `reattachConflict` naming the session and the oldest run in the project.
    async fn refuse_running_run(
        &self,
        repo_mount_id: RepoMountId,
    ) -> Result<(), RepoMountReattachError> {
        let running = self
            .reads
            .read(ReadLength::Short, move |connection| {
                read_running_run(connection, repo_mount_id).map_err(RepoMountReattachError::from)
            })
            .await?;
        let Some(running) = running else {
            return Ok(());
        };
        let running_holder = self
            .holders
            .read_running_holder(&running.session_id, &running.run_id)
            .await?;
        Err(RepoRefusal::ReattachConflict {
            running_session_id: running.session_id,
            running_holder,
        }
        .into())
    }

    // Refuses `alreadyAttached` naming another attached mount of the folder's repository or of
    // its root, a chat's own workspace among them.
    async fn refuse_identity_holder(
        &self,
        repo_mount_id: RepoMountId,
        common_dir: Option<&str>,
        canonical_root: &str,
    ) -> Result<(), RepoMountReattachError> {
        let common_dir = common_dir.map(str::to_owned);
        let canonical_root = canonical_root.to_owned();
        let holder = self
            .reads
            .read(ReadLength::Short, move |connection| {
                read_identity_holder(
                    connection,
                    repo_mount_id,
                    common_dir.as_deref(),
                    &canonical_root,
                )
            })
            .await?;
        match holder {
            Some((conflicting_repo_mount_id, conflicting_project_id)) => {
                Err(RepoRefusal::AlreadyAttached {
                    conflicting_repo_mount_id,
                    conflicting_project_id,
                }
                .into())
            }
            None => Ok(()),
        }
    }

    // A refused write as the refusal its test stands for, read again now; the write kept nothing.
    // A refusal whose cause is gone by the read, or any other failure, is the write's own.
    async fn refusal_of_write(
        &self,
        error: WriteError,
        bindings: &ReattachBindings,
    ) -> RepoMountReattachError {
        let refusal = match error.refused_statement_index() {
            Some(RUNNING_RUN_STATEMENT) => self.refuse_running_run(bindings.repo_mount_id).await,
            Some(IDENTITY_HOLDER_STATEMENT) => {
                self.refuse_identity_holder(
                    bindings.repo_mount_id,
                    bindings.common_dir.as_deref(),
                    &bindings.canonical_root,
                )
                .await
            }
            // A detach or re-attach moved the mount since it was read.
            Some(DETACH_OLD_MOUNT_STATEMENT) => self
                .workspaces
                .require_attached_mount(bindings.repo_mount_id)
                .await
                .map(drop)
                .map_err(RepoMountReattachError::from),
            Some(_) | None => Ok(()),
        };
        match refusal {
            Err(refusal) => refusal,
            Ok(()) => error.into(),
        }
    }
}

impl From<RepoRefusal> for RepoMountReattachError {
    fn from(refusal: RepoRefusal) -> Self {
        Self::Refused(refusal.into())
    }
}

impl From<WorkspaceServiceError> for RepoMountReattachError {
    fn from(error: WorkspaceServiceError) -> Self {
        match error {
            WorkspaceServiceError::Refused(refusal) => Self::Refused(refusal),
            fault @ (WorkspaceServiceError::Invariant(_)
            | WorkspaceServiceError::Read(_)
            | WorkspaceServiceError::Row(_)
            | WorkspaceServiceError::HealthProjection(_)
            | WorkspaceServiceError::Append(_)
            | WorkspaceServiceError::Folder(_)) => Self::Workspace(fault),
        }
    }
}

impl From<RepoMountReattachError> for HandlerError {
    /// A refusal is answered with its code; every other failure, follow-ups a committed re-attach
    /// did not finish among them, is a fault, since no wire code names those.
    fn from(error: RepoMountReattachError) -> Self {
        match error {
            RepoMountReattachError::Refused(refusal) => Self::Refused(refusal),
            fault @ (RepoMountReattachError::Workspace(_)
            | RepoMountReattachError::Read(_)
            | RepoMountReattachError::Row(_)
            | RepoMountReattachError::Write(_)
            | RepoMountReattachError::HealthProjection(_)
            | RepoMountReattachError::Folder(_)
            | RepoMountReattachError::Holder(_)
            | RepoMountReattachError::FollowUpIncomplete { .. }) => Self::Internal(Box::new(fault)),
        }
    }
}

fn read_live_worktrees(
    connection: &Connection,
    repo_mount_id: RepoMountId,
) -> Result<Vec<(WorktreeId, PathBuf)>, RepoMountReattachError> {
    Ok(connection
        .prepare_cached(&SELECT_LIVE_WORKTREES_SQL)?
        .query_map(
            named_params! { "@repo_mount_id": repo_mount_id.text().as_str() },
            |row| {
                Ok((
                    text_column(row, 0, |text| WorktreeId::new(&text))?,
                    PathBuf::from(row.get::<_, String>(1)?),
                ))
            },
        )?
        .collect::<rusqlite::Result<_>>()?)
}

fn read_identity_holder(
    connection: &Connection,
    repo_mount_id: RepoMountId,
    common_dir: Option<&str>,
    canonical_root: &str,
) -> Result<Option<(RepoMountId, Option<ProjectId>)>, RepoMountReattachError> {
    Ok(connection
        .prepare_cached(&SELECT_IDENTITY_HOLDER_SQL)?
        .query_row(
            named_params! {
                "@repo_mount_id": repo_mount_id.text().as_str(),
                "@common_dir": common_dir,
                "@canonical_root": canonical_root,
            },
            |row| {
                Ok((
                    text_column(row, 0, |text| RepoMountId::new(&text))?,
                    optional_text_column(row, 1, |text| ProjectId::new(&text))?,
                ))
            },
        )
        .optional()?)
}

#[cfg(test)]
mod tests;
