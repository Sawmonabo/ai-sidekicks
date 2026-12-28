//! The execution roots: where a workspace's runs work. A prepare makes the root for the workspace:
//! a new worktree when it names a branch or a run's tail, otherwise the folder its bind admitted. A
//! move roots the workspace in another tree its repository already has. A deleted tree is rebuilt
//! on its branch at its next run's setup. All run inside the preparation bracket, and this is the
//! one writer of `branch_contexts`.
//!
//! - Every preparation of one workspace runs under its preparation hold, which only
//!   [`ExecutionRootService::hold_preparation`] hands out. The work takes the hold, never the lock,
//!   so a holder's nested call cannot wait on itself. The preparation lock comes before the
//!   checkout lock a carry takes, never after.
//! - Every refusal a caller can avoid fires before the bracket opens. A failure inside it parks the
//!   workspace `rootLost` with why, and undoes a tree this call made.
//! - A move to a tree deleted outside the app is refused `worktreeRemoved` while the daemon's rows
//!   or git's list still name its folder.
//! - A `boundRoot` root is read, never changed: no command that moves a checkout runs in it. Its
//!   branch contexts accumulate, one per preparation, since refreshing one in place would lose the
//!   branches of the binding before.

use std::error::Error;
use std::io;
use std::marker::PhantomData;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};

use notify::{RecommendedWatcher, Watcher};
use rusqlite::named_params;
use serde_json::{Value, json};
use sidekicks_contracts::git::shared::GitRefName;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::place::Place;
use sidekicks_contracts::repo::folders::{
    RepoMountOutsideTrustEnvelopeDetails, RepoMountOutsideTrustEnvelopeReason,
};
use sidekicks_contracts::repo::mount::{ExecutionMode, WorkspaceId, WorkspaceState};
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::wire::text::TextError;
use sidekicks_contracts::worktree::lifecycle::{
    BranchContextId, WorkspaceExecutionRootPrepareRequest, WorkspaceExecutionRootPrepareResponse,
    WorktreeId,
};
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_ipc::registry::HandlerError;
use sidekicks_std::cleanup_failures::CleanupFailures;
use sidekicks_std::keyed_lock::{KeyHold, KeyedLock};
use sidekicks_store::database::connection::read_pool::{
    DatabaseReadError, DatabaseReadPool, ReadLength,
};
use sidekicks_store::database::statement::{StatementBindings, WriteStatement, text_binding};
use sidekicks_store::database::writer::{DatabaseWriter, WriteError};
use sidekicks_store::events::log_service::admission::AppendCancellation;

use self::bind::{NewWorktree, RootMaterialization};
use self::bracket::BracketGate;
use crate::errors::{WorkspaceRefusal, WorkspaceServiceInvariantError};
use crate::folder::absence::is_folder_gone;
use crate::folder::canonical_path::folder_key;
use crate::git::process::{GitError, GitRunner};
use crate::git::turn_snapshot::service::TurnSnapshotService;
use crate::git::worktree::creation::rebuild::TreeRebuildError;
use crate::git::worktree::creation::{
    NameCollision, WorktreeCreationError, WorktreeCreator, WorktreeNameRequest,
};
use crate::git::worktree::errors::WorktreeRefusal;
use crate::git::worktree::moved_tree::GoneTree;
use crate::git::worktree::occupancy::repository_mounts_of;
use crate::git::worktree::reads::{LinkedTreeRecordError, read_listed_worktrees};
use crate::git::worktree::rows::reserved_tree_roots;
use crate::git::worktree::service::{WorktreeService, WorktreeServiceError};
use crate::git::worktree::setup::WorktreeSetupRunner;
use crate::git::worktree::watch::WorkingFolderWatcher;
use crate::repo::errors::RepoRefusal;
use crate::repo::root_resolver::RepoRootResolver;
use crate::service::checkout::{BOUND_OWNER_GUARD, CheckoutOwner, owner_bindings};
use crate::service::{
    AttachedMount, WorkspaceRow, WorkspaceService, WorkspaceServiceError, wire_path,
};
use crate::trust_envelope::{is_contained_within, same_location};

mod bind;
mod bracket;
mod rebuild;
#[cfg(any(test, feature = "test-support"))]
pub mod test_fixture;

pub use self::bind::SessionStartCapture;
pub(crate) use self::bind::last_error_detail;

/// The reservation and repository tree reads, and the base and prior runs of a rebuilt tree.
pub const EXECUTION_ROOT_SERVICE_STATEMENT_CAPACITY: usize = 4;

// The folder of every tree the daemon made on any mount of the mount's repository, in any state.
static SELECT_REPOSITORY_TREE_ROOTS_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT fs_root FROM worktrees WHERE repo_mount_id IN ({})",
        repository_mounts_of("@repo_mount_id")
    )
});

/// Why preparing or moving an execution root failed: a refusal the wire carries, or a failure
/// inside the daemon. A failure after the bracket opened keeps the workspace it parked `rootLost`.
#[derive(Debug, thiserror::Error)]
pub enum ExecutionRootError {
    /// The call was refused with its code.
    #[error(transparent)]
    Refused(#[from] DomainError),
    /// The workspace service failed inside the daemon.
    #[error(transparent)]
    Workspace(WorkspaceServiceError),
    /// The worktree could not be made, for a cause no refusal names.
    #[error(transparent)]
    Creation(WorktreeCreationError),
    /// A deleted worktree could not be made again.
    #[error(transparent)]
    Rebuild(TreeRebuildError),
    /// A rebuilt worktree's uncommitted work was not put back.
    #[error("the rebuilt worktree's uncommitted work was not put back")]
    WorkPutBack(#[source] Box<dyn Error + Send + Sync>),
    /// A stored row or git's answer broke what a preparation holds.
    #[error(transparent)]
    Invariant(#[from] WorkspaceServiceInvariantError),
    /// The worktree rows did not reach the database.
    #[error("the worktree rows did not reach the database")]
    Read(#[from] DatabaseReadError),
    /// The worktree rows could not be read.
    #[error("the worktree rows could not be read")]
    Row(#[from] rusqlite::Error),
    /// The branch context was not written.
    #[error("the branch context was not written")]
    Write(#[from] WriteError),
    /// A rebuilt worktree's registration was not written to its row.
    #[error("the worktree's git record was not written to its row")]
    Stamp(#[source] WriteError),
    /// A folder could not be resolved to compare it with a worktree's.
    #[error("a folder could not be resolved to compare it with a worktree's")]
    Folder(#[source] io::Error),
    /// git could not list the repository's worktrees.
    #[error("git could not list the repository's worktrees")]
    TreeList(#[source] GitError),
    /// git's record of a worktree could not be read.
    #[error("git's record of a worktree could not be read")]
    TreeRecord(#[source] LinkedTreeRecordError),
    /// The prepared root is no path the wire takes.
    #[error("the prepared execution root cannot be sent")]
    RootText(#[source] TextError),
    /// The failure, beside the failures of cleaning up after it.
    #[error(transparent)]
    Undone(Box<CleanupFailures<ExecutionRootError, Box<dyn Error + Send + Sync>>>),
    /// The preparation failed after its bracket opened, which parked the workspace `rootLost`.
    #[error("{failure}")]
    Preparation {
        /// The workspace being prepared.
        workspace_id: WorkspaceId,
        /// Why.
        #[source]
        failure: Box<ExecutionRootError>,
    },
}

/// A root a preparation made or a move bound, as the bracket completed it `ready`.
#[derive(Clone, Debug)]
pub struct PreparedExecutionRoot {
    /// The workspace.
    pub workspace_id: WorkspaceId,
    /// The mode the root was made in.
    pub execution_mode: ExecutionMode,
    /// The folder the run works in.
    pub execution_root: PathBuf,
    /// The top level of the working tree the root sits in.
    pub checkout_root: PathBuf,
    /// The worktree, for a `provisionedWorktree` root only.
    pub worktree_id: Option<WorktreeId>,
    /// The branch context the preparation wrote or refreshed.
    pub branch_context_id: BranchContextId,
}

/// One workspace's preparation hold: every preparation of the workspace runs under it, and the
/// work reads the workspace from it. Only [`ExecutionRootService::hold_preparation`] makes one;
/// dropping it lets the next preparation of the workspace in.
pub struct WorkspacePreparationHold<'lock> {
    hold: KeyHold<'lock, WorkspaceId>,
}

impl WorkspacePreparationHold<'_> {
    /// The workspace held.
    pub fn workspace_id(&self) -> WorkspaceId {
        *self.hold.key()
    }
}

/// A move target admitted for a held workspace, which
/// [`ExecutionRootService::move_admitted`] moves the workspace into while the hold it was admitted
/// under is still taken.
pub struct AdmittedMove<'hold> {
    workspace: WorkspaceRow,
    mount: AttachedMount,
    materialization: RootMaterialization,
    // Borrows the hold for as long as the admission stands, so the move runs under it.
    hold: PhantomData<&'hold ()>,
}

impl AdmittedMove<'_> {
    fn owner(&self) -> Option<&CheckoutOwner> {
        match &self.materialization {
            RootMaterialization::ExistingWorktree(owner)
            | RootMaterialization::MovedBoundRoot(_, Some(owner)) => Some(owner),
            RootMaterialization::StoredBoundRoot
            | RootMaterialization::MovedBoundRoot(_, None)
            | RootMaterialization::NewWorktree(_)
            | RootMaterialization::RebuiltWorktree(_) => None,
        }
    }

    /// The checkout named by this request, even across another mount of this repository.
    pub fn worktree_id(&self) -> Option<WorktreeId> {
        self.owner().map(|owner| owner.id)
    }

    /// A delayed request must still target the registered checkout at the time it is stored.
    pub fn pending_guard(&self) -> WriteStatement {
        let mut bindings = Vec::from(owner_bindings(self.owner()));
        bindings.extend([
            text_binding("@repo_mount_id", self.mount.id.text().as_str()),
            text_binding("@workspace_id", self.workspace.id.text().as_str()),
        ]);
        WriteStatement {
            sql: format!(
                "SELECT 1 FROM workspaces WHERE id = @workspace_id
                   AND repo_mount_id = @repo_mount_id AND state <> '{}' AND {}",
                <&'static str>::from(WorkspaceState::Archived),
                BOUND_OWNER_GUARD.as_str(),
            )
            .into(),
            bindings: StatementBindings::Named(bindings),
            expected_row_count: Some(1),
        }
    }
}

/// What the execution roots run with; `W` is the worktree setup card's file watch.
pub struct ExecutionRootServiceDeps<W = RecommendedWatcher> {
    /// The writer the branch contexts go through.
    pub writer: Arc<DatabaseWriter>,
    /// The read pool, sized with [`EXECUTION_ROOT_SERVICE_STATEMENT_CAPACITY`].
    pub reads: Arc<DatabaseReadPool>,
    /// The daemon's git, which reads a bound folder's branch and working tree.
    pub git: GitRunner,
    /// The workspace lifecycle, the one writer of `workspaces`.
    pub workspaces: Arc<WorkspaceService>,
    /// The retirement of a tree this service made and could not hand over.
    pub worktrees: Arc<WorktreeService>,
    /// Makes the worktrees.
    pub creator: Arc<WorktreeCreator<W>>,
    /// Forgets the setup card of a tree once its retirement is written.
    pub setup: Arc<WorktreeSetupRunner<W>>,
    /// Records a plain project's initial files and opens a rebuilt tree's saved changes.
    pub snapshots: Arc<TurnSnapshotService>,
    /// The daemon's data folder, which holds each session's capture folders.
    pub data_folder: PathBuf,
    /// The working-folder watch, which watches a rebuilt tree's folder again.
    pub folder_watch: Arc<WorkingFolderWatcher<W>>,
    /// Each workspace's preparation hold, which a send's lost-folder check also tries.
    pub preparation_lock: Arc<KeyedLock<WorkspaceId>>,
}

/// Prepares a workspace's execution root, and moves a workspace into a tree its repository
/// already has.
pub struct ExecutionRootService<W = RecommendedWatcher> {
    writer: Arc<DatabaseWriter>,
    reads: Arc<DatabaseReadPool>,
    git: GitRunner,
    resolver: RepoRootResolver,
    workspaces: Arc<WorkspaceService>,
    worktrees: Arc<WorktreeService>,
    creator: Arc<WorktreeCreator<W>>,
    setup: Arc<WorktreeSetupRunner<W>>,
    snapshots: Arc<TurnSnapshotService>,
    data_folder: PathBuf,
    folder_watch: Arc<WorkingFolderWatcher<W>>,
    preparation_lock: Arc<KeyedLock<WorkspaceId>>,
}

/// How a prepare names the tree it makes, and what a taken name does.
struct WorktreeNameChoice {
    request: WorktreeNameRequest,
    on_collision: NameCollision,
}

/// What a prepare asks for beside its workspace.
struct RootRequest {
    cancel: Option<AppendCancellation>,
    name: Option<WorktreeNameChoice>,
    base_ref: Option<GitRefName>,
    run_id: Option<RunId>,
    carry_uncommitted: bool,
}

impl<W: Watcher + Send + 'static> ExecutionRootService<W> {
    /// The service over `deps`.
    pub fn new(deps: ExecutionRootServiceDeps<W>) -> Self {
        Self {
            writer: deps.writer,
            reads: deps.reads,
            resolver: RepoRootResolver::new(deps.git.clone()),
            git: deps.git,
            workspaces: deps.workspaces,
            worktrees: deps.worktrees,
            creator: deps.creator,
            setup: deps.setup,
            snapshots: deps.snapshots,
            data_folder: deps.data_folder,
            folder_watch: deps.folder_watch,
            preparation_lock: deps.preparation_lock,
        }
    }

    /// Waits for and takes `workspace_id`'s preparation hold, the one way into a preparation.
    /// Where a session's append hold is also wanted, this hold is taken first: no path waits on
    /// it while holding a session's appends, so the two can never wait on each other. A send's
    /// lost-folder check only tries the hold and never waits on it.
    pub async fn hold_preparation(
        &self,
        workspace_id: WorkspaceId,
    ) -> WorkspacePreparationHold<'_> {
        WorkspacePreparationHold {
            hold: self.preparation_lock.acquire(workspace_id).await,
        }
    }

    /// The wire's prepare of the held workspace; the request's workspace id is the one the caller
    /// took the hold for. A named branch makes a worktree, refusing a taken name; no branch
    /// prepares the stored mode, refusing `workspace.branchNameRequired` before any git call for a
    /// `provisionedWorktree` workspace. Also refuses `workspace.notFound`, `repoMount.notFound`,
    /// `workspace.modeUnsupported`, `workspace.rootUnavailable`, `repoMount.rootResolutionFailed`
    /// and the worktree creation's refusals; a failure inside the bracket parks the workspace
    /// `rootLost`.
    pub async fn prepare_held(
        &self,
        hold: &WorkspacePreparationHold<'_>,
        request: &WorkspaceExecutionRootPrepareRequest,
    ) -> Result<WorkspaceExecutionRootPrepareResponse, ExecutionRootError> {
        let name = request
            .branch_name
            .as_ref()
            .map(|branch| branch.as_str().trim())
            .filter(|branch| !branch.is_empty())
            .map(|branch| WorktreeNameChoice {
                request: WorktreeNameRequest::BranchName(branch.to_owned()),
                on_collision: NameCollision::Refuse,
            });
        let prepared = self
            .prepare(
                hold,
                RootRequest {
                    cancel: None,
                    name,
                    base_ref: request.base_ref.clone(),
                    run_id: None,
                    carry_uncommitted: request.carry_uncommitted == Some(true),
                },
            )
            .await?;
        Ok(WorkspaceExecutionRootPrepareResponse {
            execution_root: wire_path(&prepared.execution_root)
                .map_err(ExecutionRootError::RootText)?,
            state: WorkspaceState::Ready,
            worktree_id: prepared.worktree_id,
            branch_context_id: prepared.branch_context_id,
        })
    }

    /// The run setup gate's prepare of the held workspace for a run: a non-blank `tail` makes a
    /// worktree named from it, taking the first free ordinal, which records `agent_run_id` as its
    /// creator where the run is an agent's; none prepares the stored mode. Fails as
    /// [`ExecutionRootService::prepare_held`] does.
    pub(crate) async fn prepare_for_run_held(
        &self,
        hold: &WorkspacePreparationHold<'_>,
        agent_run_id: Option<RunId>,
        tail: Option<String>,
        base_ref: Option<GitRefName>,
        cancel: Option<AppendCancellation>,
    ) -> Result<PreparedExecutionRoot, ExecutionRootError> {
        let name = tail
            .as_deref()
            .map(str::trim)
            .filter(|tail| !tail.is_empty())
            .map(|tail| WorktreeNameChoice {
                request: WorktreeNameRequest::Tail(tail.to_owned()),
                on_collision: NameCollision::Suffix,
            });
        self.prepare(
            hold,
            RootRequest {
                cancel,
                name,
                base_ref,
                run_id: agent_run_id,
                carry_uncommitted: false,
            },
        )
        .await
    }

    /// Moves the held workspace into `folder`: its admission, then its move. Refuses and fails as
    /// [`ExecutionRootService::admit_move_held`] and [`ExecutionRootService::move_admitted`] do.
    pub async fn move_to_folder_held(
        &self,
        hold: &WorkspacePreparationHold<'_>,
        folder: &Path,
    ) -> Result<PreparedExecutionRoot, ExecutionRootError> {
        let admitted = self.admit_move_held(hold, folder).await?;
        // The sweep records its own return to the checkout, with the removed tree's id.
        Box::pin(self.run_bracket(
            &admitted.workspace,
            &admitted.mount,
            BracketGate::Ungated,
            admitted.materialization,
        ))
        .await
    }

    /// Admits `folder`, any tree git lists for the held workspace's repository, as the move's
    /// target: a tree the daemon made becomes its `provisionedWorktree` root and keeps that tree's
    /// branches; any other, the repository's own checkout and a tree the person made included,
    /// binds as a `boundRoot` checkout. Refuses a missing or unavailable mount,
    /// a folder outside its repository or a removed or reserved checkout.
    pub async fn admit_move_held<'hold>(
        &self,
        hold: &'hold WorkspacePreparationHold<'_>,
        folder: &Path,
    ) -> Result<AdmittedMove<'hold>, ExecutionRootError> {
        let workspace = self
            .workspaces
            .require_workspace_row(hold.workspace_id())
            .await?;
        let mount = self
            .workspaces
            .require_attached_mount(workspace.repo_mount_id)
            .await?;
        let tree_root = self.require_listed_tree_of(&workspace, folder).await?;
        let owner = self
            .workspaces
            .bound_checkout(mount.id, workspace.place.as_ref(), &tree_root, None)
            .await?
            .map(Box::new);
        let materialization = match owner {
            Some(tree) if tree.mount == mount.id => RootMaterialization::ExistingWorktree(tree),
            other => RootMaterialization::MovedBoundRoot(tree_root, other),
        };
        Ok(AdmittedMove {
            workspace,
            mount,
            materialization,
            hold: PhantomData,
        })
    }

    /// Moves the workspace into the tree `admitted` names, inside the bracket. Ungated, since a
    /// move is how a `rootLost` workspace leaves a folder that went away; a failure inside the
    /// bracket parks the workspace `rootLost`. Cancellation only applies until the selection
    /// is recorded at the start of preparation.
    pub async fn move_admitted(
        &self,
        admitted: AdmittedMove<'_>,
        cancel_before_queue: Option<AppendCancellation>,
    ) -> Result<PreparedExecutionRoot, ExecutionRootError> {
        Box::pin(self.run_bracket(
            &admitted.workspace,
            &admitted.mount,
            BracketGate::Move(cancel_before_queue),
            admitted.materialization,
        ))
        .await
    }

    /// A registered pending move continues to name the selected checkout even
    /// if the requested alias has disappeared. An unfinished transfer holds
    /// both names and leaves the request available for a retry.
    pub async fn pending_checkout(
        &self,
        hold: &WorkspacePreparationHold<'_>,
        tree: WorktreeId,
    ) -> Result<PathBuf, ExecutionRootError> {
        self.pending_owner(hold, tree)
            .await?
            .map(|owner| owner.checkout)
            .ok_or_else(|| {
                outside_trust_envelope(RepoMountOutsideTrustEnvelopeReason::WorktreeRemoved)
            })
    }

    async fn pending_owner(
        &self,
        hold: &WorkspacePreparationHold<'_>,
        tree: WorktreeId,
    ) -> Result<Option<CheckoutOwner>, ExecutionRootError> {
        let workspace_id = hold.workspace_id();
        let row = self.workspaces.require_workspace_row(workspace_id).await?;
        let owner = self
            .workspaces
            .recorded_checkout(row.repo_mount_id, tree)
            .await?;
        if owner.is_none() {
            let pending = self
                .reads
                .read(ReadLength::Short, move |connection| {
                    connection
                        .query_row(
                            "SELECT EXISTS (SELECT 1 FROM worktrees WHERE id = ? AND
                                      (pending_link IS NOT NULL OR pending_rebuild IS NOT NULL))",
                            [tree.text().as_str()],
                            |row| row.get::<_, bool>(0),
                        )
                        .map_err(ExecutionRootError::from)
                })
                .await?;
            if pending {
                return Err(ExecutionRootError::unavailable(workspace_id));
            }
        }
        Ok(owner)
    }

    /// Before dropping a request whose folder is gone, distinguish a deleted
    /// checkout from one that moved or was reoccupied during admission.
    /// A failed lookup or a detected move preserves the request.
    pub async fn confirm_removal(
        &self,
        hold: &WorkspacePreparationHold<'_>,
        tree: WorktreeId,
    ) -> Result<(), ExecutionRootError> {
        let Some(owner) = self.pending_owner(hold, tree).await? else {
            return Ok(());
        };
        let workspace_id = hold.workspace_id();
        let row = self.workspaces.require_workspace_row(workspace_id).await?;
        if !is_folder_gone(&self.git, row.place.as_ref(), &owner.checkout)
            .await
            .map_err(ExecutionRootError::Folder)?
            || GoneTree::registered(owner, row.place)
                .locate(&self.git, &self.folder_watch)
                .await
                .map_err(ExecutionRootError::Folder)?
                .is_some()
        {
            return Err(ExecutionRootError::unavailable(workspace_id));
        }
        Ok(())
    }

    /// The Git runner used when resolving folders in this execution root's place.
    pub fn git(&self) -> &GitRunner {
        &self.git
    }

    async fn prepare(
        &self,
        hold: &WorkspacePreparationHold<'_>,
        root: RootRequest,
    ) -> Result<PreparedExecutionRoot, ExecutionRootError> {
        let workspace = self
            .workspaces
            .require_workspace_row(hold.workspace_id())
            .await?;
        let materialization = match (root.name, workspace.execution_mode) {
            (Some(name), _) => RootMaterialization::NewWorktree(NewWorktree {
                name: name.request,
                on_collision: name.on_collision,
                base_ref: root.base_ref,
                run_id: root.run_id,
                carry_uncommitted: root.carry_uncommitted,
            }),
            (None, ExecutionMode::BoundRoot) => RootMaterialization::StoredBoundRoot,
            (None, ExecutionMode::ProvisionedWorktree) => {
                return Err(WorktreeRefusal::BranchNameRequired {
                    workspace_id: workspace.id,
                }
                .into());
            }
        };
        let mount = self
            .workspaces
            .require_attached_mount(workspace.repo_mount_id)
            .await?;
        Box::pin(self.run_bracket(
            &workspace,
            &mount,
            BracketGate::Gated(root.cancel),
            materialization,
        ))
        .await
    }

    // The tree's top level, each link resolved, which the workspace then roots at.
    async fn require_listed_tree_of(
        &self,
        workspace: &WorkspaceRow,
        folder: &Path,
    ) -> Result<PathBuf, ExecutionRootError> {
        let admitted = match self.workspaces.admit_folder(workspace.id, folder).await {
            Ok(admitted) => admitted,
            Err(refusal) => return Err(self.name_removed_tree(workspace, folder, refusal).await),
        };
        // A move names a whole tree; a folder inside one is a bind's pick, not a move.
        if !same_location(
            workspace.place.as_ref(),
            &admitted.execution_root,
            &admitted.checkout_root,
        ) {
            return Err(outside_trust_envelope(
                RepoMountOutsideTrustEnvelopeReason::OutsideProject,
            ));
        }
        // Creation, rebuilding, put-back and discard all hold a checkout
        // against use, including through another mount or a nested project.
        let target = folder_key(
            &self.git,
            workspace.place.as_ref(),
            &admitted.execution_root,
        )
        .await
        .map_err(ExecutionRootError::Folder)?;
        let mount_id = workspace.repo_mount_id;
        let blocked = self
            .reads
            .read(ReadLength::Short, move |connection| {
                reserved_tree_roots(connection, mount_id).map_err(ExecutionRootError::from)
            })
            .await?;
        for path in blocked {
            let key = folder_key(&self.git, workspace.place.as_ref(), &path)
                .await
                .map_err(ExecutionRootError::Folder)?;
            if is_contained_within(&target, &key) {
                return Err(outside_trust_envelope(
                    RepoMountOutsideTrustEnvelopeReason::WorktreeRemoved,
                ));
            }
        }
        Ok(admitted.execution_root)
    }

    // `refusal` of a move to `folder`, named `worktreeRemoved` when the folder is gone and was a
    // tree's: one the daemon made on a mount of the repository, in any state, or one git still
    // lists, so a tree deleted outside the app reads as removed, not as outside the project.
    async fn name_removed_tree(
        &self,
        workspace: &WorkspaceRow,
        folder: &Path,
        refusal: WorkspaceServiceError,
    ) -> ExecutionRootError {
        let refusal = ExecutionRootError::from(refusal);
        let is_outside = refusal
            .refusal()
            .is_some_and(|refused| refused.code == RefusalCode::RepoMountOutsideTrustEnvelope);
        if !is_outside {
            return refusal;
        }
        match is_folder_gone(&self.git, workspace.place.as_ref(), folder).await {
            Ok(true) => {}
            Ok(false) => return refusal,
            Err(error) => {
                tracing::warn!(
                    workspace_id = %workspace.id,
                    error = &error as &(dyn Error + 'static),
                    "a folder a move was refused into could not be read, so it is not named a \
                     removed worktree"
                );
                return refusal;
            }
        }
        match self.was_tree_at(workspace, folder).await {
            Ok(true) => {
                outside_trust_envelope(RepoMountOutsideTrustEnvelopeReason::WorktreeRemoved)
            }
            Ok(false) => refusal,
            Err(failure) => failure,
        }
    }

    // Whether a tree of `workspace`'s repository stood at the gone `folder`: one the daemon made
    // on any of its mounts, in any state, or one git still lists.
    async fn was_tree_at(
        &self,
        workspace: &WorkspaceRow,
        folder: &Path,
    ) -> Result<bool, ExecutionRootError> {
        let target = folder_key(&self.git, workspace.place.as_ref(), folder)
            .await
            .map_err(ExecutionRootError::Folder)?;
        let repo_mount_id = workspace.repo_mount_id;
        let daemon_roots = self
            .reads
            .read(ReadLength::Short, move |connection| {
                connection
                    .prepare_cached(&SELECT_REPOSITORY_TREE_ROOTS_SQL)?
                    .query_map(
                        named_params! { "@repo_mount_id": repo_mount_id.text().as_str() },
                        |row| row.get::<_, String>(0).map(PathBuf::from),
                    )?
                    .collect::<rusqlite::Result<Vec<_>>>()
                    .map_err(ExecutionRootError::from)
            })
            .await?;
        if is_any_at(&self.git, workspace.place.as_ref(), &daemon_roots, &target).await? {
            return Ok(true);
        }
        let mount = self
            .workspaces
            .require_attached_mount(workspace.repo_mount_id)
            .await?;
        let listed_roots: Vec<PathBuf> = read_listed_worktrees(
            &self.git,
            workspace.place.as_ref(),
            &mount.canonical_root,
            None,
        )
        .await
        .map_err(ExecutionRootError::TreeList)?
        .into_iter()
        .filter(|tree| !tree.is_main_checkout && !tree.is_bare)
        .map(|tree| tree.path)
        .collect();
        is_any_at(&self.git, workspace.place.as_ref(), &listed_roots, &target).await
    }
}

impl ExecutionRootError {
    /// A pending move cannot prove the checkout still matches the original
    /// request. Preserve it for a later attempt at the same workspace.
    pub fn unavailable(workspace_id: WorkspaceId) -> Self {
        WorkspaceRefusal::RootUnavailable {
            workspace_id: Some(workspace_id),
        }
        .into()
    }

    /// Whether this is a move's refusal, before any preparation began, of a tree that was removed
    /// or deleted since: the `worktreeRemoved` reason of `repoMount.outsideTrustEnvelope`. A
    /// failure inside a preparation, which parks its workspace, never reads so.
    pub fn is_tree_removed(&self) -> bool {
        let Self::Refused(refused) = self else {
            return false;
        };
        refused.code == RefusalCode::RepoMountOutsideTrustEnvelope
            && refused.detail.as_deref().is_some_and(|detail| {
                serde_json::from_value::<RepoMountOutsideTrustEnvelopeDetails>(Value::Object(
                    detail.clone(),
                ))
                .is_ok_and(|details| {
                    details.reason == RepoMountOutsideTrustEnvelopeReason::WorktreeRemoved
                })
            })
    }

    /// The refusal this failure answers with, inside any cleanup or bracket it is wrapped in.
    fn refusal(&self) -> Option<&DomainError> {
        match self {
            Self::Refused(refusal) => Some(refusal),
            Self::Undone(undone) => undone.original().refusal(),
            Self::Preparation { failure, .. } => failure.refusal(),
            Self::Workspace(_)
            | Self::Creation(_)
            | Self::Rebuild(_)
            | Self::WorkPutBack(_)
            | Self::Invariant(_)
            | Self::Read(_)
            | Self::Row(_)
            | Self::Write(_)
            | Self::Stamp(_)
            | Self::Folder(_)
            | Self::TreeList(_)
            | Self::TreeRecord(_)
            | Self::RootText(_) => None,
        }
    }
}

impl From<WorkspaceServiceError> for ExecutionRootError {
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

impl From<WorktreeCreationError> for ExecutionRootError {
    /// A refusal keeps its code, the failures of undoing the tree beside it.
    fn from(error: WorktreeCreationError) -> Self {
        match error {
            WorktreeCreationError::Refused(refusal) => Self::Refused(refusal.into()),
            WorktreeCreationError::Mount(WorktreeServiceError::MountRefused(refusal)) => {
                Self::Refused(refusal.into())
            }
            WorktreeCreationError::Undone(undone) => {
                let (original, failures, operation) = undone.into_parts();
                Self::Undone(Box::new(CleanupFailures::new(
                    original.into(),
                    failures,
                    operation,
                )))
            }
            fault @ (WorktreeCreationError::Mount(_)
            | WorktreeCreationError::Naming(_)
            | WorktreeCreationError::LiveRunFolders(_)
            | WorktreeCreationError::Pool(_)
            | WorktreeCreationError::Database(_)
            | WorktreeCreationError::Folder(_)
            | WorktreeCreationError::TreeFolder(_)
            | WorktreeCreationError::FolderText(_)
            | WorktreeCreationError::Record(_)
            | WorktreeCreationError::RowWrite(_)
            | WorktreeCreationError::RowMoved(_)
            | WorktreeCreationError::Ready(_)
            | WorktreeCreationError::Setup(_)
            | WorktreeCreationError::SuggestionText(_)) => Self::Creation(fault),
        }
    }
}

impl From<WorkspaceRefusal> for ExecutionRootError {
    fn from(refusal: WorkspaceRefusal) -> Self {
        Self::Refused(refusal.into())
    }
}

impl From<WorktreeRefusal> for ExecutionRootError {
    fn from(refusal: WorktreeRefusal) -> Self {
        Self::Refused(refusal.into())
    }
}

impl From<RepoRefusal> for ExecutionRootError {
    fn from(refusal: RepoRefusal) -> Self {
        Self::Refused(refusal.into())
    }
}

impl From<ExecutionRootError> for HandlerError {
    /// A refusal is answered with its code, wherever it is wrapped; a preparation that failed for
    /// any other cause is `workspace.preparationFailed`; every other failure is a fault.
    fn from(error: ExecutionRootError) -> Self {
        if let ExecutionRootError::Refused(refusal) = error {
            return Self::Refused(refusal);
        }
        if let Some(refusal) = error.refusal() {
            let answer = DomainError {
                message: refusal.message.clone(),
                code: refusal.code,
                detail: refusal.detail.clone(),
                source: None,
            };
            return Self::Refused(answer.with_source(error));
        }
        if let ExecutionRootError::Preparation { workspace_id, .. } = &error {
            let answer = DomainError::new(
                format!("preparing workspace {workspace_id} failed inside the daemon"),
                RefusalCode::WorkspacePreparationFailed,
            )
            .with_detail(json!({ "workspaceId": workspace_id }));
            return Self::Refused(answer.with_source(error));
        }
        Self::Internal(Box::new(error))
    }
}

// Whether any of `roots`, resolved, is the resolved folder `target`.
async fn is_any_at(
    git: &GitRunner,
    place: Option<&Place>,
    roots: &[PathBuf],
    target: &Path,
) -> Result<bool, ExecutionRootError> {
    for root in roots {
        if folder_key(git, place, root)
            .await
            .map_err(ExecutionRootError::Folder)?
            == target
        {
            return Ok(true);
        }
    }
    Ok(false)
}

fn outside_trust_envelope(reason: RepoMountOutsideTrustEnvelopeReason) -> ExecutionRootError {
    RepoRefusal::OutsideTrustEnvelope { reason }.into()
}

#[cfg(test)]
mod tests;
