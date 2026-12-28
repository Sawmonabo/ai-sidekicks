//! The run setup gate that binds a run to its session's working folder before the provider starts
//! it: it applies a move the session held for this boundary, makes the first root of a workspace
//! still `preparing` (a worktree named from the session's title, or the bound folder), and writes
//! the run's execution context: the folder, the working tree around it and the repository's git
//! folder, which outlives a removed tree. Nothing holds the workspace while a run works in it, so
//! two sessions' runs may work in one folder. The run's end stamps the context released, sweeps the
//! session out of a removed tree and applies a move held during the run.
//!
//! - The run's workspace is the one its send named, else its parent's for a helper the provider
//!   started, else the session's newest; a named one the session no longer holds live refuses the
//!   run `workspace.notFound` rather than placing it elsewhere.
//! - A helper is no run boundary: it applies no held move and sweeps nothing, and binds at the
//!   root its own parent run's live context holds, since it works in its parent's folder; a helper
//!   whose parent is bound in no workspace binds nothing.
//! - A workspace a re-attach moved waits `preparing` with its root kept; the gate admits it again
//!   first, so a run never binds the old repository's root.
//! - A worktree workspace whose tree folder is gone has its tree followed first where it stands at
//!   another folder, as the working-folder watch reads it or git lists its branch, before any hold
//!   is taken, since the follow takes every hold in the old folder; a tree only moved is never
//!   rebuilt. One deleted outside the app, `ready` or `rootLost`, gets the tree back on its branch
//!   at the same folder before the run starts, with one `worktreeRebuilt` notice; any other root
//!   out of reach refuses the run, the workspace parked `rootLost`. A send whose tree is in place
//!   reads its folder once more for it.
//! - A worktree workspace a stop left `preparing` with no root, with the daemon's standing tree at
//!   the checkout it recorded, is settled `rootLost` at that tree's folder first, under its hold,
//!   so the send binds or rebuilds that tree rather than making a new one.
//! - Only the binding holds the workspace's preparation hold, and everything it calls takes that
//!   hold, never the lock. The context write also holds the checkout's lock, taken second, so a
//!   carry out of that checkout never stashes between its last check and its stash while a run is
//!   bound there.
//! - A new run binds a ready workspace on its attached mount. A child stays in its live
//!   parent's checked context even if the session chose a different folder. Both writes
//!   refuse a detached mount, a changed registration or a checkout reserved for removal.
//! - A run folder whose git folder is not the mount's repository is refused, so a run never works
//!   in another repository's checkout. A chat's run writes no context: its folder is no project's
//!   checkout.
//! - A workflow run started in a project session binds the same way, then answers its context row
//!   for the start's own write, which holds the checkout's lock around it; a tree its binding makes
//!   names no agent run as its creator.
//! - A workflow run started on a named project binds a workspace of its own, a bound folder at the
//!   project's root that the session's reads leave out, with no sweep and no held move, since the
//!   session's own workspace is not the one it works in.

use std::error::Error;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};

use futures::future::BoxFuture;
use notify::{RecommendedWatcher, Watcher};
use rusqlite::{OptionalExtension, named_params};
use sidekicks_contracts::repo::mount::{ExecutionMode, VcsType, WorkspaceId, WorkspaceState};
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_contracts::workflow::run::id::WorkflowRunId;
use sidekicks_contracts::worktree::lifecycle::{BranchContextId, WorktreeId};
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_ipc::registry::HandlerError;
use sidekicks_std::keyed_lock::KeyedLock;
#[cfg(test)]
use sidekicks_std::pause_point::PausePoint;
use sidekicks_store::database::connection::read_pool::{DatabaseReadPool, ReadLength};
use sidekicks_store::database::stored_column::{closed_word, optional_text_column, text_column};
use sidekicks_store::database::writer::DatabaseWriter;
use sidekicks_store::events::log_service::admission::AppendCancellation;

use self::context::{
    RunContextBinding, context_statement, release_run_context_statement, run_context_binding,
};
pub use self::run_workspace::pending_request_head;
use self::run_workspace::{
    RunBindingReadError, RunWorkspace, read_run_workspace, read_tree_branch,
};
use super::{
    ChildPostureSource, RunSetupContext, RunSetupGate, RunSetupGateError, RunTerminalContext,
};
use crate::errors::{
    WorkspaceRefusal, WorkspaceServiceInvariantError, WorkspaceServiceInvariantKind,
};
use crate::execution_root::{
    ExecutionRootError, ExecutionRootService, SessionStartCapture, WorkspacePreparationHold,
};
use crate::git::process::GitRunner;
use crate::git::turn_snapshot::source::{CheckoutIdentity, SessionStart};
use crate::git::worktree::errors::WorktreeRefusal;
use crate::git::worktree::moved_tree::MovedTreeFollower;
use crate::git::worktree::naming::{derive_run_tail, suggest_tail_for};
use crate::git::worktree::rows::standing_worktree_state_predicate;
use crate::git::worktree::tree_records::ownership::TreeRegistration;
use crate::project::list_feed::ProjectListFeed;
use crate::repo::mount::reattach::RepoMountReattachService;
use crate::service::list::RootCheck;
use crate::service::{WorkspaceService, root_mismatch};
use crate::trust_envelope::same_location;

pub mod context;
mod cut_preparation;
pub(crate) mod run_workspace;

/// The statements the gate's reads keep prepared on each read connection: the run's workspace,
/// the session's newest workspace of any state, the session's title, the root's ids, a helper's
/// parent's context and the standing tree by id or by the workspace's checkout and mount.
pub const EXECUTION_ROOT_SETUP_GATE_STATEMENT_CAPACITY: usize = 7;

// The session's newest workspace of its own, archived ones included, which a start finding none
// live names.
const SELECT_NEWEST_WORKSPACE_SQL: &str = "SELECT id FROM workspaces
  WHERE session_id = @session_id AND workflow_run_id IS NULL
  ORDER BY created_at DESC, id DESC
  LIMIT 1";

const SELECT_SESSION_TITLE_SQL: &str =
    "SELECT name, first_message_preview FROM sessions WHERE id = @session_id";

// The daemon's standing tree at a `provisionedWorktree` root, and the workspace's newest context
// for it; for a `boundRoot` root, its newest context with no tree.
static SELECT_RUN_ROOT_IDS_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT tree.id,
        (SELECT context.id FROM branch_contexts AS context
          WHERE context.workspace_id = @workspace_id AND context.worktree_id IS tree.id
          ORDER BY context.updated_at DESC, context.id DESC
          LIMIT 1), tree.git_registration
   FROM (SELECT 1) AS anchor
   LEFT JOIN worktrees AS tree
     ON @execution_mode = '{provisioned}' AND tree.fs_root = @execution_root
    AND tree.id = @tree AND tree.repo_mount_id = @mount AND tree.git_registration IS NOT NULL
    AND tree.pending_rebuild IS NULL AND {standing}
    AND NOT EXISTS (SELECT 1 FROM worktrees AS other
                     WHERE other.repo_mount_id = @mount AND other.fs_root = @execution_root
                       AND other.id <> tree.id AND {another})",
        provisioned = <&'static str>::from(ExecutionMode::ProvisionedWorktree),
        standing = standing_worktree_state_predicate("tree"),
        another = standing_worktree_state_predicate("other"),
    )
});

// New helpers need a live parent. A held helper can reclaim only its own released checkout.
const SELECT_PARENT_CONTEXT_SQL: &str = "SELECT execution_mode, execution_root, checkout_root,
        git_common_dir, worktree_id, branch_context_id, bound_worktree_id,
        checkout_identity
   FROM run_execution_contexts
  WHERE run_id = @parent_run_id AND session_id = @session_id AND workspace_id = @workspace_id
    AND (released_at IS NOT NULL) = @retained";

/// The session's working-folder moves the gate drives at a run's boundaries, which the session
/// crate implements. Each fails with the implementation's own failure.
pub trait SessionFolderMoves: Send + Sync {
    /// Applies the move `session_id` held for the run's boundary, under the caller's hold of the
    /// workspace it moves; does nothing when none is held.
    fn apply_pending_held<'a>(
        &'a self,
        session_id: &'a SessionId,
        hold: &'a WorkspacePreparationHold<'_>,
    ) -> BoxFuture<'a, Result<(), Box<dyn Error + Send + Sync>>>;

    /// Applies the move `session_id` held during a run that has ended, taking the workspace's hold
    /// itself; does nothing when none is held. The caller holds no session's appends.
    fn apply_pending<'a>(
        &'a self,
        session_id: &'a SessionId,
    ) -> BoxFuture<'a, Result<(), Box<dyn Error + Send + Sync>>>;

    /// Moves `session_id` out of a tree removed under it, back to its repository's checkout,
    /// taking each swept workspace's hold itself; does nothing while it works in no removed tree.
    /// The caller holds no session's appends.
    fn sweep_from_removed_tree<'a>(
        &'a self,
        session_id: &'a SessionId,
    ) -> BoxFuture<'a, Result<(), Box<dyn Error + Send + Sync>>>;
}

/// What the gate runs with; `W` is the worktree setup card's file watch.
pub struct ExecutionRootSetupGateDeps<W = RecommendedWatcher> {
    /// The writer the run contexts go through.
    pub writer: Arc<DatabaseWriter>,
    /// The read pool, sized with [`EXECUTION_ROOT_SETUP_GATE_STATEMENT_CAPACITY`].
    pub reads: Arc<DatabaseReadPool>,
    /// The daemon's git, which names the run folder's repository.
    pub git: GitRunner,
    /// The workspace lifecycle, whose write gate a ready workspace passes.
    pub workspaces: Arc<WorkspaceService>,
    /// The owner of every workspace's preparation hold, which makes a first root.
    pub execution_roots: Arc<ExecutionRootService<W>>,
    /// Admits again a workspace a re-attach moved, when a run reaches it first; built over the
    /// same `execution_roots`.
    pub reattach: Arc<RepoMountReattachService<W>>,
    /// The session's working-folder moves.
    pub moves: Arc<dyn SessionFolderMoves>,
    /// The worktree creator's per-checkout lock, keyed by the canonical folder, held around the
    /// context write.
    pub checkout_lock: Arc<KeyedLock<PathBuf>>,
    /// The projects list, told when a run's held root changes.
    pub list_feed: Arc<ProjectListFeed>,
    /// Follows a tree whose folder a run's setup finds gone to where it stands now.
    pub tree_moves: Arc<MovedTreeFollower<W>>,
}

/// Binds each repository-bound run to its working folder; registered on the run engine's setup
/// gates. See the module doc.
pub struct ExecutionRootSetupGate<W = RecommendedWatcher> {
    writer: Arc<DatabaseWriter>,
    reads: Arc<DatabaseReadPool>,
    git: GitRunner,
    workspaces: Arc<WorkspaceService>,
    execution_roots: Arc<ExecutionRootService<W>>,
    reattach: Arc<RepoMountReattachService<W>>,
    moves: Arc<dyn SessionFolderMoves>,
    checkout_lock: Arc<KeyedLock<PathBuf>>,
    list_feed: Arc<ProjectListFeed>,
    tree_moves: Arc<MovedTreeFollower<W>>,
    /// Where a test holds a binding between its root's read and its context write.
    #[cfg(test)]
    write_pause: PausePoint,
}

/// Why the run's workspace could not be found where the binding looked.
#[derive(Debug, thiserror::Error)]
enum RunWorkspaceAbsence {
    /// The session's workspace went while its run was set up.
    #[error("session {0} lost its workspace while its run was set up")]
    Lost(SessionId),
    /// The checkout is no longer available for this admission.
    #[error("run {0} has no matching checkout in workspace {1}")]
    ParentReleased(RunId, WorkspaceId),
    /// The session works in a chat's own folder, whose runs take no context.
    #[error("session {0} works in a chat's own folder, which takes no run context")]
    Managed(SessionId),
    /// A run started outside the run engine found the session holding no live workspace.
    #[error("session {0} holds no live workspace")]
    NoLiveWorkspace(SessionId),
}

/// The run a binding places: the id its context row is written under, the agent run that is a
/// tree's creator where the run is one, the words a worktree's first root is named from before
/// the session has a title, the workspace it names, and the workflow run whose own workspace it
/// binds in, `None` binding in the session's own.
struct RunToBind<'a> {
    session_id: SessionId,
    run_id: &'a str,
    agent_run_id: Option<RunId>,
    opening_words: Option<&'a str>,
    workspace_id: Option<WorkspaceId>,
    workflow_run_id: Option<WorkflowRunId>,
}

/// What a context row records of its root: read from the root itself, or copied from a helper's
/// parent's live context.
struct RootFacts {
    parent_identity: Option<Box<CheckoutIdentity>>,
    source: Option<(RunId, bool)>,
    execution_mode: ExecutionMode,
    execution_root: PathBuf,
    checkout_root: PathBuf,
    common_folder: Option<PathBuf>,
    worktree_id: Option<WorktreeId>,
    bound_tree: Option<WorktreeId>,
    registration: Option<TreeRegistration>,
    branch_context_id: BranchContextId,
}

impl<W: Watcher + Send + 'static> ExecutionRootSetupGate<W> {
    /// The gate over `deps`.
    pub fn new(deps: ExecutionRootSetupGateDeps<W>) -> Self {
        Self {
            writer: deps.writer,
            reads: deps.reads,
            git: deps.git,
            workspaces: deps.workspaces,
            execution_roots: deps.execution_roots,
            reattach: deps.reattach,
            moves: deps.moves,
            checkout_lock: deps.checkout_lock,
            list_feed: deps.list_feed,
            tree_moves: deps.tree_moves,
            #[cfg(test)]
            write_pause: PausePoint::default(),
        }
    }

    // Binds `run` in `before`'s workspace: the sweep, the settling of a preparation a stop cut
    // short and the follow of a tree that moved, then under the hold the pending move and the
    // binding of the held workspace, answered with the hold still held. Every failure is the cause
    // the gate wraps.
    async fn bind_run(
        &self,
        run: &RunToBind<'_>,
        before: &RunWorkspace,
        cancel: &mut Option<AppendCancellation>,
    ) -> Result<(Option<RunContextBinding>, WorkspacePreparationHold<'_>), RunSetupGateError> {
        // Before the hold: a sweep takes each swept workspace's own hold, one at a time. A run's
        // setup holds no session.
        self.moves
            .sweep_from_removed_tree(&run.session_id)
            .await
            .map_err(RunSetupGateError::Failed)?;
        let mut before = self.settle_cut_preparation(run, before).await?;
        // A workflow keeps the current folder even while an active agent
        // has a move waiting for the end of its turn.
        if run.agent_run_id.is_none() {
            before.pending_target = None;
        }
        // Before the hold too: the follow takes the hold of every workspace in the old folder.
        self.follow_moved_tree(&before).await?;
        let hold = self.execution_roots.hold_preparation(before.id).await;
        if run.agent_run_id.is_some() {
            self.moves
                .apply_pending_held(&run.session_id, &hold)
                .await
                .map_err(RunSetupGateError::Failed)?;
        }
        let binding = self.bind_held(run, &hold, cancel).await?;
        Ok((binding, hold))
    }

    // Binds `run` in the workspace `hold` holds: the root, then the context's facts; no facts for
    // a chat's own folder, which takes no context. Every failure is the cause the gate wraps.
    async fn bind_held(
        &self,
        run: &RunToBind<'_>,
        hold: &WorkspacePreparationHold<'_>,
        cancel: &mut Option<AppendCancellation>,
    ) -> Result<Option<RunContextBinding>, RunSetupGateError> {
        let mut workspace = self.require_workspace(run).await?;
        // A project workflow may enter here directly, or a move may have
        // interrupted another preparation since the follow.
        if self.settle_held(hold, &workspace).await? {
            workspace = self.require_workspace(run).await?;
        }
        // A re-attach moved it with its root kept: admitted again before anything binds there.
        if (workspace.state == WorkspaceState::Preparing && workspace.fs_root.is_some())
            || (workspace.state == WorkspaceState::RootLost
                && workspace.execution_mode == ExecutionMode::BoundRoot)
        {
            self.reattach
                .prepare_moved_workspace_held(hold)
                .await
                .map_err(cause_of_root)?;
            workspace = self.require_workspace(run).await?;
        }
        let base = workspace.reviewed_base(&self.workspaces).await?;
        if workspace.state == WorkspaceState::Preparing {
            // Only a worktree's first root takes a name; a bound folder makes nothing.
            let tail = match workspace.execution_mode {
                ExecutionMode::ProvisionedWorktree => Some(self.derive_tail(run).await?),
                ExecutionMode::BoundRoot => None,
            };
            let reservation = tail.as_ref().and_then(|_| cancel.take());
            self.execution_roots
                .prepare_for_run_held(hold, run.agent_run_id, tail, base, reservation)
                .await
                .map_err(cause_of_root)?;
        } else if let RootCheck::Unreached(unreached) = self
            .workspaces
            .check_writable(workspace.id)
            .await
            .map_err(|error| cause_of_root(error.into()))?
        {
            let tree = self
                .reads
                .read(ReadLength::Short, move |connection| {
                    read_tree_branch(connection, &workspace)
                })
                .await
                .map_err(failed)?;
            self.execution_roots
                .rebuild_or_refuse_held(hold, unreached, tree)
                .await
                .map_err(cause_of_root)?;
        }
        let workspace = self.require_workspace(run).await?;
        if workspace.is_managed {
            return Ok(None);
        }
        let binding = self.resolve_run_context(run, &workspace).await?;
        if run.agent_run_id.is_some() {
            self.execution_roots
                .capture_session_start(
                    run.session_id,
                    workspace.repo_mount_id,
                    SessionStart::Run(binding.capture_source()),
                )
                .await
                .map_err(failed)?;
        }
        Ok(Some(binding))
    }

    // A bound subfolder, provisioned tree and pending target all follow
    // the same registration before this gate takes the workspace hold.
    async fn follow_moved_tree(&self, workspace: &RunWorkspace) -> Result<(), RunSetupGateError> {
        for tree in [workspace.checkout_tree, workspace.pending_target]
            .into_iter()
            .flatten()
        {
            self.tree_moves
                .follow_recorded_checkout(&self.workspaces, workspace, tree)
                .await
                .map_err(|error| cause_of_root(error.into()))?;
        }
        Ok(())
    }

    // The tail the session's title, or before it has one its first message (what a message of
    // files alone carries, `attached-image`) or the run's opening words, gives the tree;
    // `run-<run short id>` when no usable words remain.
    async fn derive_tail(&self, run: &RunToBind<'_>) -> Result<String, RunSetupGateError> {
        let session_id = run.session_id;
        let title = self
            .reads
            .read(ReadLength::Short, move |connection| {
                Ok::<_, RunBindingReadError>(
                    connection
                        .prepare_cached(SELECT_SESSION_TITLE_SQL)?
                        .query_row(
                            named_params! { "@session_id": session_id.text().as_str() },
                            |row| {
                                Ok((
                                    row.get::<_, Option<String>>(0)?,
                                    row.get::<_, Option<String>>(1)?,
                                ))
                            },
                        )
                        .optional()?,
                )
            })
            .await
            .map_err(failed)?;
        let (name, first_message_preview) = title.unwrap_or_default();
        let title_words = name
            .or(first_message_preview)
            .or_else(|| run.opening_words.map(str::to_owned))
            .unwrap_or_default();
        derive_run_tail(&suggest_tail_for(&title_words), Some(run.run_id))
            .map_err(|refusal| RunSetupGateError::Refused(refusal.into()))
    }

    // The run's context: the root's repository checked against the mount's, then the root's ids.
    async fn resolve_run_context(
        &self,
        run: &RunToBind<'_>,
        workspace: &RunWorkspace,
    ) -> Result<RunContextBinding, RunSetupGateError> {
        let (Some(execution_root), Some(checkout_root)) =
            (&workspace.fs_root, &workspace.checkout_root)
        else {
            return Err(failed(WorkspaceServiceInvariantError {
                message: format!(
                    "workspace \"{}\" is ready with no root or checkout recorded",
                    workspace.id
                ),
                kind: WorkspaceServiceInvariantKind::WorkspaceRowUnprojectable,
                workspace_id: Some(workspace.id),
                source: None,
            }));
        };
        let common_folder = if workspace.vcs_type == VcsType::None {
            if workspace.execution_mode != ExecutionMode::BoundRoot
                || !same_location(
                    workspace.place.as_ref(),
                    execution_root,
                    &workspace.canonical_root,
                )
                || !same_location(
                    workspace.place.as_ref(),
                    checkout_root,
                    &workspace.canonical_root,
                )
            {
                return Err(RunSetupGateError::Refused(root_mismatch().into()));
            }
            None
        } else {
            Some(
                workspace
                    .mount_common_folder
                    .clone()
                    .ok_or_else(|| RunSetupGateError::Refused(root_mismatch().into()))?,
            )
        };
        let (worktree_id, branch_context_id, registration) =
            self.read_root_ids(workspace, execution_root).await?;
        let is_tree_gone =
            workspace.execution_mode == ExecutionMode::ProvisionedWorktree && worktree_id.is_none();
        if is_tree_gone {
            return Err(RunSetupGateError::Refused(
                WorkspaceRefusal::RootUnavailable {
                    workspace_id: Some(workspace.id),
                }
                .into(),
            ));
        }
        let Some(branch_context_id) = branch_context_id else {
            return Err(failed(WorkspaceServiceInvariantError {
                message: format!(
                    "workspace \"{}\" is ready with no branch context for its root",
                    workspace.id
                ),
                kind: WorkspaceServiceInvariantKind::BranchContextMissing,
                workspace_id: Some(workspace.id),
                source: None,
            }));
        };
        let binding = run_context_binding(
            &self.git,
            &self.workspaces,
            run,
            workspace,
            RootFacts {
                source: None,
                parent_identity: None,
                bound_tree: workspace.bound_tree(),
                execution_mode: workspace.execution_mode,
                execution_root: execution_root.clone(),
                checkout_root: checkout_root.clone(),
                common_folder,
                worktree_id,
                registration: registration.clone(),
                branch_context_id,
            },
        )
        .await?;
        if let (Some(metadata), Some(tree), Some(owner)) = (
            &workspace.carry_metadata,
            worktree_id,
            registration.as_ref(),
        ) && workspace.state == WorkspaceState::Ready
            && workspace.execution_mode == ExecutionMode::ProvisionedWorktree
            && workspace.checkout_tree == Some(tree)
            && workspace.preparing_worktree_id.is_none()
            && let Some(carried) = crate::git::worktree::carry::CarriedStash::adopted(
                metadata,
                workspace.repo_mount_id,
                tree,
                checkout_root,
                owner,
            )
        {
            self.workspaces
                .release_adopted_carry(
                    workspace.id,
                    workspace.place.as_ref(),
                    &carried,
                    Some(metadata),
                )
                .await;
        }
        Ok(binding)
    }

    // A provider helper already runs in the checkout. Never prepare a new one or follow
    // a folder move here, even if its original parent has since finished.
    async fn bind_helper(
        &self,
        run: &RunToBind<'_>,
        source_run_id: RunId,
        retained: bool,
        workspace: &RunWorkspace,
    ) -> Result<RunContextBinding, RunSetupGateError> {
        let parent = self
            .read_parent_context(run.session_id, source_run_id, workspace.id, retained)
            .await?;
        run_context_binding(&self.git, &self.workspaces, run, workspace, parent).await
    }

    // The upsert under the checkout's lock with its in-write guards.
    async fn write_context_row(
        &self,
        binding: &RunContextBinding,
    ) -> Result<(), RunSetupGateError> {
        let _checkout_hold = self.lock_checkout(binding).await?;
        match self
            .writer
            .write(vec![context_statement(binding, &WireInstant::now())])
            .await
        {
            Ok(_) => Ok(()),
            Err(error) if error.refused_statement_index() == Some(0) => {
                Err(root_unavailable(binding.workspace_id, error))
            }
            Err(error) => Err(failed(error)),
        }
    }

    // Read the inherited or retained identity. The context write checks it again.
    async fn read_parent_context(
        &self,
        session_id: SessionId,
        parent_run_id: RunId,
        workspace_id: WorkspaceId,
        retained: bool,
    ) -> Result<RootFacts, RunSetupGateError> {
        self.reads
            .read(ReadLength::Short, move |connection| {
                Ok::<_, RunBindingReadError>(
                    connection
                        .prepare_cached(SELECT_PARENT_CONTEXT_SQL)?
                        .query_row(
                            named_params! {
                                "@parent_run_id": parent_run_id.text().as_str(),
                                "@retained": retained,
                                "@session_id": session_id.text().as_str(),
                                "@workspace_id": workspace_id.text().as_str(),
                            },
                            |row| {
                                Ok(RootFacts {
                                    source: Some((parent_run_id, retained)),
                                    execution_mode: text_column(row, 0, closed_word)?,
                                    execution_root: PathBuf::from(row.get::<_, String>(1)?),
                                    checkout_root: PathBuf::from(row.get::<_, String>(2)?),
                                    common_folder: row
                                        .get::<_, Option<String>>(3)?
                                        .map(PathBuf::from),
                                    worktree_id: optional_text_column(row, 4, |text| {
                                        WorktreeId::new(&text)
                                    })?,
                                    bound_tree: optional_text_column(row, 6, |text| {
                                        WorktreeId::new(&text)
                                    })?,
                                    registration: None,
                                    parent_identity: Some(Box::new(text_column(
                                        row,
                                        7,
                                        CheckoutIdentity::parse,
                                    )?)),
                                    branch_context_id: text_column(row, 5, |text| {
                                        BranchContextId::new(&text)
                                    })?,
                                })
                            },
                        )
                        .optional()?,
                )
            })
            .await
            .map_err(failed)?
            .ok_or_else(|| {
                failed(RunWorkspaceAbsence::ParentReleased(
                    parent_run_id,
                    workspace_id,
                ))
            })
    }

    // The daemon's standing tree at the root and the context to bind, each `None` when absent.
    async fn read_root_ids(
        &self,
        workspace: &RunWorkspace,
        execution_root: &Path,
    ) -> Result<
        (
            Option<WorktreeId>,
            Option<BranchContextId>,
            Option<TreeRegistration>,
        ),
        RunSetupGateError,
    > {
        let workspace_id = workspace.id;
        let execution_mode = workspace.execution_mode;
        let mount_id = workspace.repo_mount_id;
        let owner = workspace.checkout_tree.map(|id| id.text());
        let execution_root = execution_root.to_string_lossy().into_owned();
        self.reads
            .read(ReadLength::Short, move |connection| {
                Ok::<_, RunBindingReadError>(
                    connection
                        .prepare_cached(&SELECT_RUN_ROOT_IDS_SQL)?
                        .query_row(
                            named_params! {
                                "@workspace_id": workspace_id.text().as_str(),
                                "@mount": mount_id.text().as_str(),
                                "@tree": owner.as_ref().map(|id| id.as_str()),
                                "@execution_mode": <&'static str>::from(execution_mode),
                                "@execution_root": execution_root,
                            },
                            |row| {
                                Ok((
                                    optional_text_column(row, 0, |text| WorktreeId::new(&text))?,
                                    optional_text_column(row, 1, |text| {
                                        BranchContextId::new(&text)
                                    })?,
                                    optional_text_column(row, 2, TreeRegistration::parse)?,
                                ))
                            },
                        )?,
                )
            })
            .await
            .map_err(failed)
    }

    async fn read_workspace(
        &self,
        run: &RunToBind<'_>,
    ) -> Result<Option<RunWorkspace>, RunSetupGateError> {
        let (session_id, named, workflow_run_id) =
            (run.session_id, run.workspace_id, run.workflow_run_id);
        self.reads
            .read(ReadLength::Short, move |connection| {
                read_run_workspace(connection, session_id, named, workflow_run_id)
            })
            .await
            .map_err(failed)
    }

    // Why a run started outside the run engine finds `session_id` holding no live workspace: the
    // cause `workspace.notFound` naming its newest workspace, or a fault for a session that never
    // held one.
    async fn refuse_no_live_workspace(&self, session_id: SessionId) -> RunSetupGateError {
        let newest = self
            .reads
            .read(ReadLength::Short, move |connection| {
                Ok::<_, RunBindingReadError>(
                    connection
                        .prepare_cached(SELECT_NEWEST_WORKSPACE_SQL)?
                        .query_row(
                            named_params! { "@session_id": session_id.text().as_str() },
                            |row| text_column(row, 0, |text| WorkspaceId::new(&text)),
                        )
                        .optional()?,
                )
            })
            .await;
        let absence = RunWorkspaceAbsence::NoLiveWorkspace(session_id);
        match newest {
            Ok(Some(workspace_id)) => unresolved(
                workspace_id,
                RunSetupGateError::Refused(
                    DomainError::from(WorkspaceRefusal::NotFound { workspace_id })
                        .with_source(absence),
                ),
            ),
            Ok(None) => failed(absence),
            Err(error) => failed(error),
        }
    }

    async fn require_workspace(
        &self,
        run: &RunToBind<'_>,
    ) -> Result<RunWorkspace, RunSetupGateError> {
        self.read_workspace(run)
            .await?
            .ok_or_else(|| failed(RunWorkspaceAbsence::Lost(run.session_id)))
    }
}

impl<W: Watcher + Send + Sync + 'static> RunSetupGate for ExecutionRootSetupGate<W> {
    /// Binds the run, refusing `workspace.executionRoot.unresolved` wrapping why it could not,
    /// which ends the run `failed`; a send that named, or a helper whose parent is bound in, a
    /// workspace the session does not hold live is refused so with the cause `workspace.notFound`,
    /// never placed in the newest. A session bound to no repository, and a helper whose parent is
    /// bound in no workspace, have nothing to bind.
    fn assert_run_ready<'a>(
        &'a self,
        context: &'a RunSetupContext,
    ) -> BoxFuture<'a, Result<(), RunSetupGateError>> {
        Box::pin(async move {
            let run_id = context.run_id.text();
            let run = RunToBind {
                session_id: context.session_id,
                run_id: run_id.as_str(),
                agent_run_id: Some(context.run_id),
                opening_words: context.opening_words.as_ref().map(FreeFormText::as_str),
                workspace_id: named_workspace(context),
                workflow_run_id: context.parent_run.and_then(|parent| parent.workflow_run_id),
            };
            if let Some(parent) = context
                .parent_run
                .filter(|parent| parent.workspace_id.is_none())
            {
                // A retry of an unbound helper cannot silently enter a project.
                if matches!(
                    parent.posture_source,
                    ChildPostureSource::Retained(source) if source != context.run_id
                ) && let Some(workspace) = self.read_workspace(&run).await?
                    && !workspace.is_managed
                {
                    return Err(unresolved(
                        workspace.id,
                        RunSetupGateError::Refused(root_mismatch().into()),
                    ));
                }
                return Ok(());
            }
            let Some(before) = self.read_workspace(&run).await? else {
                return match run.workspace_id {
                    Some(workspace_id) => Err(unresolved(
                        workspace_id,
                        RunSetupGateError::Refused(
                            WorkspaceRefusal::NotFound { workspace_id }.into(),
                        ),
                    )),
                    None => self.allow_unbound_run(run.session_id).await,
                };
            };
            let bound = match context.parent_run {
                Some(parent) => {
                    let (source, retained) = match parent.posture_source {
                        ChildPostureSource::Retained(run) => (run, true),
                        ChildPostureSource::Parent | ChildPostureSource::Agent => {
                            (parent.run_id, false)
                        }
                    };
                    match self.bind_helper(&run, source, retained, &before).await {
                        Ok(binding) => self.write_context_row(&binding).await,
                        Err(cause) => Err(cause),
                    }
                }
                None => match self.bind_run(&run, &before, &mut None).await {
                    // Written under the preparation hold the binding took.
                    Ok((Some(binding), _hold)) => self.write_context_row(&binding).await,
                    Ok((None, _hold)) => Ok(()),
                    Err(cause) => Err(cause),
                },
            };
            bound.map_err(|cause| unresolved(before.id, cause))?;
            // The run's held root changed without an event.
            self.list_feed.refresh_sessions(&[context.session_id]);
            Ok(())
        })
    }

    /// Stamps the run's context released, sweeps the session out of a tree removed while the run
    /// was bound there, then applies a move the session held during the run.
    fn on_run_terminal<'a>(
        &'a self,
        context: &'a RunTerminalContext,
    ) -> BoxFuture<'a, Result<(), RunSetupGateError>> {
        Box::pin(async move {
            self.writer
                .write(vec![release_run_context_statement(
                    context.run_id.text().as_str(),
                    &WireInstant::now(),
                )])
                .await
                .map_err(failed)?;
            self.moves
                .sweep_from_removed_tree(&context.session_id)
                .await
                .map_err(RunSetupGateError::Failed)?;
            self.moves
                .apply_pending(&context.session_id)
                .await
                .map_err(RunSetupGateError::Failed)?;
            self.list_feed.refresh_sessions(&[context.session_id]);
            Ok(())
        })
    }
}

// The workspace the run names: the one its send named, else a helper's parent's; `None` takes the
// session's newest.
fn named_workspace(context: &RunSetupContext) -> Option<WorkspaceId> {
    context
        .workspace_id
        .or(context.parent_run.and_then(|parent| parent.workspace_id))
}

// A preparation's failure as the gate's cause: a refusal keeps its code wherever it is wrapped.
fn cause_of_root(error: ExecutionRootError) -> RunSetupGateError {
    match HandlerError::from(error) {
        HandlerError::Refused(refusal) => RunSetupGateError::Refused(refusal),
        HandlerError::Internal(fault) => RunSetupGateError::Failed(fault),
        canceled @ HandlerError::Canceled => failed(canceled),
    }
}

// The workspace or parent context changed, or the mount or checkout became
// unavailable after the binding read them.
fn root_unavailable(
    workspace_id: WorkspaceId,
    source: impl Error + Send + Sync + 'static,
) -> RunSetupGateError {
    RunSetupGateError::Refused(
        DomainError::from(WorkspaceRefusal::RootUnavailable {
            workspace_id: Some(workspace_id),
        })
        .with_source(source),
    )
}

fn failed(error: impl Error + Send + Sync + 'static) -> RunSetupGateError {
    RunSetupGateError::Failed(Box::new(error))
}

// The refusal that ends the run `failed`: the workspace, and why it could not be bound.
fn unresolved(workspace_id: WorkspaceId, cause: RunSetupGateError) -> RunSetupGateError {
    RunSetupGateError::Refused(
        WorktreeRefusal::ExecutionRootUnresolved {
            workspace_id,
            cause: Box::new(cause),
        }
        .into(),
    )
}

#[cfg(test)]
mod tests;
