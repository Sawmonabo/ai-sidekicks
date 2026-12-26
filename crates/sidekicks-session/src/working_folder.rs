//! A project session's working folder: moving it into any tree its repository has, at once while no
//! agent run of the session is live, or as a pending move on the session's own row that the run's
//! next boundary applies; a workflow run holds no move, its steps staying on its recorded root.
//! The row holds at most one, so a later request replaces it, and a request for the folder the
//! session already works in clears it. A removed tree's sessions are swept back to the
//! repository's own checkout; one with a run still bound in that tree, an agent run or a workflow
//! run, keeps its folder until that run is released, and is swept at that run's end. A move that
//! completes sweeps its session again, so one that landed in a tree removed meanwhile goes home. A
//! tree whose folder was deleted outside the app is no removed tree: its session keeps it, its next
//! run's setup rebuilds it, a move to its folder is refused as a removed tree's, and a move to the
//! repository's own checkout takes the session there. A pending move into a tree removed or deleted
//! since is cleared at the run's boundary, its clear naming the move, and the run goes on where the
//! session works.
//!
//! - Each move takes one workspace's preparation hold at a time, and a move at a run's boundary
//!   runs under the hold the gate gives it, never taking it again.
//! - A move or a sweep runs with no hold of a session's appends, so each event it appends takes
//!   that hold itself.
//! - A move ends in `workspace.prepared` and a sweep in `session.sweptToCheckout`, so the session's
//!   live folder follows either.
//! - Every change to the pending move appends `session.pendingWorkingFolder.changed` in the same
//!   write, so every window of the session follows the move that waits.

use std::error::Error;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};

use futures::FutureExt as _;
use futures::future::BoxFuture;
use notify::{RecommendedWatcher, Watcher};
use rusqlite::{Connection, OptionalExtension, named_params};
use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::place::Place;
use sidekicks_contracts::repo::folders::RepoMountRootResolutionReason;
use sidekicks_contracts::repo::mount::{RepoMountId, WorkspaceId, WorkspaceState};
use sidekicks_contracts::session::directory::{
    SessionWorkingFolderDisposition, SessionWorkingFolderUpdateRequest,
    SessionWorkingFolderUpdateResponse,
};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::worktree::lifecycle::WorktreeId;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_ipc::not_found::session::session_not_found;
use sidekicks_ipc::registry::HandlerError;
#[cfg(test)]
use sidekicks_std::pause_point::PausePoint;
use sidekicks_std::settle_all::SettleFailures;
use sidekicks_store::database::connection::read_pool::{
    DatabaseReadError, DatabaseReadPool, ReadLength,
};
use sidekicks_store::database::stored_column::{
    closed_word, optional_text_column, place_column, text_column,
};
use sidekicks_store::database::writer::{DatabaseWriter, WriteError};
use sidekicks_store::events::log_service::EventLogService;
use sidekicks_store::events::log_service::admission::AppendCancellation;
use sidekicks_store::events::session::appender::{SessionEventAppender, SessionEventEmitError};
use sidekicks_store::events::session::version::SESSION_EVENT_VERSION;
use sidekicks_workspace::execution_root::{
    ExecutionRootError, ExecutionRootService, WorkspacePreparationHold,
};
use sidekicks_workspace::folder::canonical_path::folder_key;
use sidekicks_workspace::git::process::{GitError, GitRunner};
use sidekicks_workspace::git::worktree::event_emitter::WorktreeEventEmitter;
use sidekicks_workspace::git::worktree::moved_tree::{
    PendingFolderMoves, TreeMoveResult, TreeMoveWrite,
};
use sidekicks_workspace::git::worktree::occupancy::{
    REPOSITORY_STANDING_STATEMENT_CAPACITY, standing_folder, workspace_tree_id,
};
use sidekicks_workspace::git::worktree::reads::read_current_branch;
use sidekicks_workspace::git::worktree::rows::UNRELEASED_RUNS_STATEMENT_CAPACITY;
use sidekicks_workspace::repo::errors::RepoRefusal;
use sidekicks_workspace::row_guards::assert_absolute_execution_root;
use sidekicks_workspace::run_setup_gates::execution_root::SessionFolderMoves;
use sidekicks_workspace::schema::MountOrigin;

use crate::refusals::working_folder_missing;
use crate::run::transitions::RUN_TERMINAL_STATES_SQL;
use crate::working_folder::pending::{PendingClearCause, PendingMove};

mod pending;
mod sweep;

/// The statements the working folders' reads keep prepared on each read connection: a session's
/// pending move, every pending move, a session's workspace, a session's live run, the removed tree
/// it works in, its mount’s place, the standing reads a sweep makes through the occupancy's statements, and the
/// unreleased runs a sweep reads, a read the worktree service shares.
pub const SESSION_WORKING_FOLDERS_STATEMENT_CAPACITY: usize =
    7 + REPOSITORY_STANDING_STATEMENT_CAPACITY + UNRELEASED_RUNS_STATEMENT_CAPACITY;

// Why a session with no working folder cannot move.
const CANNOT_MOVE: &str = "The session works in no folder any more, so it cannot move.";

// A move selects a checkout. A bound session in a subfolder can cancel
// a pending move by choosing that checkout without losing its subfolder.
static SELECT_SESSION_WORKSPACE_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT workspace.id, workspace.state, workspace.repo_mount_id,
        mount.origin = '{attached}', {checkout}, mount.place, {owner}
   FROM workspaces AS workspace
   JOIN repo_mounts AS mount ON mount.id = workspace.repo_mount_id
  WHERE workspace.session_id = @session_id AND workspace.state <> '{archived}'
    AND workspace.workflow_run_id IS NULL
  ORDER BY workspace.created_at DESC, workspace.id DESC
  LIMIT 1",
        checkout = standing_folder("workspace"),
        owner = workspace_tree_id("workspace"),
        attached = <&'static str>::from(MountOrigin::Attached),
        archived = <&'static str>::from(WorkspaceState::Archived),
    )
});

// An agent run of the session is live: one not yet ended, queued and starting included, or one
// whose context its end has not released yet. A workflow run holds no move: its steps stay on the
// root its context records.
static SELECT_LIVE_RUN_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT EXISTS (SELECT 1 FROM runs
                 WHERE session_id = @session_id AND state NOT IN ({terminal}))
     OR EXISTS (SELECT 1 FROM run_execution_contexts
                 WHERE session_id = @session_id AND released_at IS NULL
                   AND run_id IN (SELECT run_id FROM runs WHERE session_id = @session_id))",
        terminal = RUN_TERMINAL_STATES_SQL.as_str(),
    )
});

/// What the working folders run with; `W` is the worktree setup card's file watch.
pub struct SessionWorkingFoldersDeps<W = RecommendedWatcher> {
    /// The read pool, sized with [`SESSION_WORKING_FOLDERS_STATEMENT_CAPACITY`].
    pub reads: Arc<DatabaseReadPool>,
    /// The event log each change to a pending move is written to with its event.
    pub event_log: Arc<EventLogService>,
    /// The writer of a change to a pending move's workspace alone, which no event carries.
    pub writer: Arc<DatabaseWriter>,
    /// The owner of every workspace's preparation hold, which makes each move.
    pub execution_roots: Arc<ExecutionRootService<W>>,
    /// Appends each swept session's `session.sweptToCheckout`.
    pub worktree_events: Arc<WorktreeEventEmitter>,
}

/// Moves project sessions between the trees of their repository, and sweeps them out of a removed
/// one. See the module doc.
pub struct SessionWorkingFolders<W = RecommendedWatcher> {
    reads: Arc<DatabaseReadPool>,
    appender: SessionEventAppender,
    writer: Arc<DatabaseWriter>,
    execution_roots: Arc<ExecutionRootService<W>>,
    worktree_events: Arc<WorktreeEventEmitter>,
    /// Where a test holds a take of the pending move between its read and its clear.
    #[cfg(test)]
    pub(crate) pending_take_pause: PausePoint,
}

/// Why a working-folder move or sweep failed.
#[derive(Debug, thiserror::Error)]
pub enum SessionWorkingFolderError {
    /// A refusal sent with its code: `session.notFound`, `session.workingFolder.missing`,
    /// `repoMount.managed` or `repoMount.rootResolutionFailed`.
    #[error(transparent)]
    Refused(#[from] DomainError),
    /// The move was refused or failed, boxed to keep the error small.
    #[error(transparent)]
    Root(Box<ExecutionRootError>),
    /// The database could not be read.
    #[error("the session's working-folder rows could not be read")]
    Read(#[from] DatabaseReadError),
    /// A stored row could not be read into its typed facts.
    #[error("a session's working-folder row could not be read")]
    Row(#[from] rusqlite::Error),
    /// A folder could not be resolved for comparison.
    #[error("a working folder could not be resolved")]
    Folder(#[source] io::Error),
    /// Git could not verify the branch selected for the first message.
    #[error("the selected branch could not be read")]
    Branch(#[source] GitError),
    /// A change to the pending move, or a sweep's `session.sweptToCheckout`, was not written.
    #[error("the session's pending move or sweep could not be written")]
    Append(#[from] SessionEventEmitError),
    /// The workspace of a move to the folder already waiting was not written.
    #[error("the workspace of the session's pending move could not be written")]
    Write(#[from] WriteError),
    /// One or more sessions of a sweep could not be swept; every other session was.
    #[error(transparent)]
    Sweep(#[from] SettleFailures<SessionSweepFailure>),
}

/// One session a sweep could not move or record.
#[derive(Debug, thiserror::Error)]
#[error("session {session_id} could not be swept out of the removed worktree")]
pub struct SessionSweepFailure {
    /// The session.
    pub session_id: SessionId,
    /// Why.
    #[source]
    pub failure: Box<SessionWorkingFolderError>,
}

impl From<SessionWorkingFolderError> for HandlerError {
    /// A refusal answers its code, a move's refusal as the execution roots answer it; anything
    /// else is a fault in the daemon.
    fn from(error: SessionWorkingFolderError) -> Self {
        match error {
            SessionWorkingFolderError::Refused(refusal) => Self::Refused(refusal),
            SessionWorkingFolderError::Root(root) => (*root).into(),
            fault @ (SessionWorkingFolderError::Read(_)
            | SessionWorkingFolderError::Row(_)
            | SessionWorkingFolderError::Folder(_)
            | SessionWorkingFolderError::Branch(_)
            | SessionWorkingFolderError::Append(_)
            | SessionWorkingFolderError::Write(_)
            | SessionWorkingFolderError::Sweep(_)) => Self::Internal(Box::new(fault)),
        }
    }
}

impl From<ExecutionRootError> for SessionWorkingFolderError {
    fn from(error: ExecutionRootError) -> Self {
        Self::Root(Box::new(error))
    }
}

/// The session's live workspace, as a move reads it.
#[derive(Clone, Debug)]
struct SessionWorkspace {
    place: Option<Place>,
    id: WorkspaceId,
    state: WorkspaceState,
    folder: Option<PathBuf>,
    tree: Option<WorktreeId>,
}

/// What taking a pending move found.
enum PendingTake {
    /// The move was admitted and adopted under the hold.
    Moved,
    /// Nothing left to make: another caller took or replaced it first, or the session already
    /// works in its folder.
    Done,
    /// The session works in another workspace now, or the hold is another workspace's, so the
    /// move was dropped.
    Dropped,
}

impl<W: Watcher + Send + Sync + 'static> SessionWorkingFolders<W> {
    /// The working folders over `deps`.
    pub fn new(deps: SessionWorkingFoldersDeps<W>) -> Self {
        Self {
            reads: deps.reads,
            appender: SessionEventAppender::new(deps.event_log, SESSION_EVENT_VERSION.clone()),
            writer: deps.writer,
            execution_roots: deps.execution_roots,
            worktree_events: deps.worktree_events,
            #[cfg(test)]
            pending_take_pause: PausePoint::default(),
        }
    }

    /// `session.workingFolder.update`: moves the session now when no run of it is live, else holds
    /// the move on its row for the run's end; the folder it already works in clears a held move.
    /// A move the session's own run end makes first answers `applied`, and one dropped because the
    /// session moved to another workspace before it was made answers `dropped`. Refuses
    /// `session.notFound`, `repoMount.rootResolutionFailed` (`notAbsolute`) for a relative path,
    /// `session.workingFolder.missing` for a session that works in no folder, `repoMount.managed`
    /// for a chat, and as the execution roots refuse a move. The caller may cancel until the
    /// first write records the pending move or starts preparing the selected checkout.
    pub async fn set(
        &self,
        request: &SessionWorkingFolderUpdateRequest,
        mut cancel_before_queue: Option<AppendCancellation>,
    ) -> Result<SessionWorkingFolderUpdateResponse, SessionWorkingFolderError> {
        let session_id = request.session_id;
        if self.read_pending(session_id).await?.is_none() {
            return Err(session_not_found(&session_id).into());
        }
        // A relative path would be completed from the daemon's own state into a wrong folder.
        let workspace = self.require_project_workspace(session_id).await?;
        let folder = Path::new(request.path.as_str());
        if assert_absolute_execution_root(folder, workspace.id, workspace.place.as_ref()).is_err() {
            return Err(DomainError::from(RepoRefusal::RootResolutionFailed {
                reason: RepoMountRootResolutionReason::NotAbsolute,
                detail: None,
            })
            .into());
        }
        let response = |disposition| SessionWorkingFolderUpdateResponse {
            session_id,
            disposition,
            path: request.path.clone(),
        };
        // Serialize every change, including canceling a move by choosing
        // the current folder, with adoption at a run boundary.
        let hold = self.execution_roots.hold_preparation(workspace.id).await;
        let workspace = self.require_project_workspace(session_id).await?;
        if workspace.id != hold.workspace_id() {
            return Ok(response(SessionWorkingFolderDisposition::Dropped));
        }
        let target = self.execution_roots.admit_move_held(&hold, folder).await?;
        if workspace.tree == target.worktree_id()
            && is_working_in(self.execution_roots.git(), &workspace, folder).await?
        {
            self.store_pending(session_id, None, cancel_before_queue)
                .await?;
            return Ok(response(SessionWorkingFolderDisposition::Applied));
        }
        let live = self.is_run_live(session_id).await?;
        // Replace an older intent before changing the workspace. Once recorded, the pending
        // move owns preparation and cleanup even if the caller goes away.
        let record = live || self.read_pending(session_id).await?.flatten().is_some();
        if record {
            self.store_pending(
                session_id,
                Some((&request.path, workspace.id, &target)),
                cancel_before_queue.take(),
            )
            .await?;
        }
        if live {
            drop(hold);
            // A run that ended while the tree was checked found no move to apply, so it is
            // made now. A tree removed meanwhile is told by the refusal alone.
            return Ok(response(
                self.apply_pending_unheld(session_id, PendingClearCause::Unnamed)
                    .await?,
            ));
        }
        self.execution_roots
            .move_admitted(target, cancel_before_queue)
            .await?;
        if record {
            self.store_pending(session_id, None, None).await?;
        }
        drop(hold);
        self.sweep_session_from_removed_tree(session_id, None)
            .await?;
        Ok(response(SessionWorkingFolderDisposition::Applied))
    }

    /// Recheck a selected checkout after a wait. A sweep or a newer selection can
    /// have superseded even an applied move. Leaves pending choices unchanged. Fails
    /// if the project workspace, its canonical folder or its Git branch cannot be read.
    /// A detached HEAD matches only a selection made while detached.
    pub async fn disposition(
        &self,
        request: &SessionWorkingFolderUpdateRequest,
        expected_branch: Option<&str>,
        expected_tree: Option<WorktreeId>,
    ) -> Result<SessionWorkingFolderDisposition, SessionWorkingFolderError> {
        let session = request.session_id;
        let workspace = self.require_project_workspace(session).await?;
        let hold = self.execution_roots.hold_preparation(workspace.id).await;
        let workspace = self.require_project_workspace(session).await?;
        if workspace.id != hold.workspace_id()
            || expected_tree.is_some_and(|tree| workspace.tree != Some(tree))
        {
            return Ok(SessionWorkingFolderDisposition::Dropped);
        }
        if let Some(pending) = self
            .read_pending(session)
            .await?
            .ok_or_else(|| session_not_found(&session))?
        {
            return Ok(
                if pending.workspace_id == workspace.id && pending.path == request.path {
                    SessionWorkingFolderDisposition::Pending
                } else {
                    SessionWorkingFolderDisposition::Dropped
                },
            );
        }
        let folder = Path::new(request.path.as_str());
        // The initial binding records its checkout before the first run prepares its root.
        let git = self.execution_roots.git();
        if !matches!(
            workspace.state,
            WorkspaceState::Preparing | WorkspaceState::Ready
        ) || !same_checkout(git, &workspace, folder).await?
        {
            return Ok(SessionWorkingFolderDisposition::Dropped);
        }
        let current = read_current_branch(git, workspace.place.as_ref(), folder)
            .await
            .map_err(SessionWorkingFolderError::Branch)?;
        Ok(if current.as_deref() == expected_branch {
            SessionWorkingFolderDisposition::Applied
        } else {
            SessionWorkingFolderDisposition::Dropped
        })
    }

    // Applies the session's pending move under the hold of the workspace it was asked for:
    // `pending` while a live run keeps it, `dropped` when the session works in another workspace
    // now, else `applied`; a clear because its tree was removed gives `removed_tree_cause`. The
    // live run is read under the hold, which a run's gate holds while it binds the run, so a run
    // bound before it keeps the move for that run's own end.
    async fn apply_pending_unheld(
        &self,
        session_id: SessionId,
        removed_tree_cause: PendingClearCause,
    ) -> Result<SessionWorkingFolderDisposition, SessionWorkingFolderError> {
        let Some(Some(pending)) = self.read_pending(session_id).await? else {
            return Ok(SessionWorkingFolderDisposition::Applied);
        };
        let hold = self
            .execution_roots
            .hold_preparation(pending.workspace_id)
            .await;
        if self.is_run_live(session_id).await? {
            return Ok(SessionWorkingFolderDisposition::Pending);
        }
        // A move replaced since the read is left to the request that replaced it.
        match self
            .take_pending(session_id, pending, &hold, removed_tree_cause)
            .await?
        {
            PendingTake::Moved => {
                // The sweep takes the hold itself.
                drop(hold);
                self.sweep_session_from_removed_tree(session_id, None)
                    .await?;
                Ok(SessionWorkingFolderDisposition::Applied)
            }
            PendingTake::Done => Ok(SessionWorkingFolderDisposition::Applied),
            PendingTake::Dropped => Ok(SessionWorkingFolderDisposition::Dropped),
        }
    }

    // Keep the durable request until adoption. Another applier may have
    // finished while this caller waited, or the same tree may have been
    // transferred, with the new name and its notice already committed.
    async fn take_pending(
        &self,
        session_id: SessionId,
        original: PendingMove,
        hold: &WorkspacePreparationHold<'_>,
        removed_tree_cause: PendingClearCause,
    ) -> Result<PendingTake, SessionWorkingFolderError> {
        #[cfg(test)]
        self.pending_take_pause.pass().await;
        let Some(Some(pending)) = self.read_pending(session_id).await? else {
            return Ok(PendingTake::Done);
        };
        if pending.workspace_id != hold.workspace_id()
            || pending.workspace_id != original.workspace_id
            || pending.tree != original.tree
            || (pending.tree.is_none() && pending.path != original.path)
        {
            return Ok(PendingTake::Dropped);
        }
        let take = self.adopt_pending(session_id, &pending, hold).await;
        let cause = match &take {
            Err(SessionWorkingFolderError::Root(refused)) if refused.is_tree_removed() => {
                if let Some(id) = pending.tree {
                    self.execution_roots.confirm_removal(hold, id).await?;
                }
                removed_tree_cause
            }
            // A registered tree can move between admission and the write.
            // Keep its intent on any inconclusive failure, even after restart.
            Err(_) if pending.tree.is_some() => return take,
            Ok(_) | Err(_) => PendingClearCause::Unnamed,
        };
        if !self.clear_pending(session_id, &pending, cause).await? {
            // Never start a run in the previous folder after a concurrent
            // transfer of the same request. Setup will retry its new name.
            if pending.tree.is_some()
                && let Some(Some(current)) = self.read_pending(session_id).await?
                && current.tree == pending.tree
                && current.workspace_id == pending.workspace_id
            {
                return Err(ExecutionRootError::unavailable(hold.workspace_id()).into());
            }
            return Ok(PendingTake::Done);
        }
        take
    }

    // What `pending` comes to under `hold`: dropped when the session works in another workspace now,
    // done when it already works in the folder, else the move
    // with its target admitted.
    async fn adopt_pending(
        &self,
        session_id: SessionId,
        pending: &PendingMove,
        hold: &WorkspacePreparationHold<'_>,
    ) -> Result<PendingTake, SessionWorkingFolderError> {
        let workspace = self.require_project_workspace(session_id).await?;
        if workspace.id != pending.workspace_id {
            tracing::info!(
                session_id = session_id.text().as_str(),
                pending_workspace_id = %pending.workspace_id,
                live_workspace_id = %workspace.id,
                "a pending move for a workspace the session no longer works in was dropped"
            );
            return Ok(PendingTake::Dropped);
        }
        let checkout;
        let folder = match pending.tree {
            Some(id) => {
                checkout = self.execution_roots.pending_checkout(hold, id).await?;
                checkout.as_path()
            }
            None => Path::new(pending.path.as_str()),
        };
        let target = self.execution_roots.admit_move_held(hold, folder).await?;
        if pending.tree != target.worktree_id() {
            return Err(ExecutionRootError::unavailable(hold.workspace_id()).into());
        }
        if workspace.tree == target.worktree_id()
            && is_working_in(self.execution_roots.git(), &workspace, folder).await?
        {
            return Ok(PendingTake::Done);
        }
        self.execution_roots.move_admitted(target, None).await?;
        Ok(PendingTake::Moved)
    }

    async fn require_project_workspace(
        &self,
        session_id: SessionId,
    ) -> Result<SessionWorkspace, SessionWorkingFolderError> {
        let read = self
            .reads
            .read(ReadLength::Short, move |connection| {
                read_session_workspace(connection, session_id)
            })
            .await?;
        let Some((workspace, repo_mount_id, is_project)) = read else {
            return Err(working_folder_missing(&session_id, CANNOT_MOVE).into());
        };
        if !is_project {
            return Err(DomainError::from(RepoRefusal::MountManaged { repo_mount_id }).into());
        }
        Ok(workspace)
    }

    async fn is_run_live(&self, session_id: SessionId) -> Result<bool, SessionWorkingFolderError> {
        self.reads
            .read(ReadLength::Short, move |connection| {
                Ok(connection
                    .prepare_cached(SELECT_LIVE_RUN_SQL.as_str())?
                    .query_row(
                        named_params! { "@session_id": session_id.text().as_str() },
                        |row| row.get::<_, bool>(0),
                    )?)
            })
            .await
    }
}

impl<W: Watcher + Send + Sync + 'static> SessionFolderMoves for SessionWorkingFolders<W> {
    /// Applies the session's pending move under the gate's hold of the workspace it moves. A move
    /// asked for another workspace than the hold's, or for one the session no longer works in, is
    /// dropped; one into a tree removed or deleted since is cleared, its clear naming the move.
    fn apply_pending_held<'a>(
        &'a self,
        session_id: &'a SessionId,
        hold: &'a WorkspacePreparationHold<'_>,
    ) -> BoxFuture<'a, Result<(), Box<dyn Error + Send + Sync>>> {
        async move {
            let Some(Some(pending)) = self.read_pending(*session_id).await? else {
                return Ok(());
            };
            let take = self
                .take_pending(*session_id, pending, hold, PendingClearCause::TreeRemoved)
                .await;
            match take {
                Ok(PendingTake::Moved) => {}
                Ok(PendingTake::Done | PendingTake::Dropped) => return Ok(()),
                // Taking the move cleared it, naming the move, so the session stays where it works.
                Err(SessionWorkingFolderError::Root(refused)) if refused.is_tree_removed() => {
                    tracing::info!(
                        session_id = session_id.text().as_str(),
                        "a pending move into a tree removed since was cleared"
                    );
                    return Ok(());
                }
                Err(failure) => return Err(failure.into()),
            };
            self.sweep_session_from_removed_tree(*session_id, Some(hold))
                .await?;
            Ok(())
        }
        .boxed()
    }

    /// Applies the session's pending move at its run's end; one into a tree removed or deleted
    /// since stays cleared, as taking it left it, its clear naming the move.
    fn apply_pending<'a>(
        &'a self,
        session_id: &'a SessionId,
    ) -> BoxFuture<'a, Result<(), Box<dyn Error + Send + Sync>>> {
        async move {
            // Only the pending move targets a tree here; a sweep after it moves to the checkout.
            match self
                .apply_pending_unheld(*session_id, PendingClearCause::TreeRemoved)
                .await
            {
                Ok(_) => Ok(()),
                Err(SessionWorkingFolderError::Root(refused)) if refused.is_tree_removed() => {
                    tracing::info!(
                        session_id = session_id.text().as_str(),
                        "a pending move into a tree removed since was cleared"
                    );
                    Ok(())
                }
                Err(failure) => Err(failure.into()),
            }
        }
        .boxed()
    }

    /// Sweeps the session out of a removed tree it still works in: the sweep its removal passed
    /// over while a run of it was bound there. A session in no removed tree is left as it is.
    fn sweep_from_removed_tree<'a>(
        &'a self,
        session_id: &'a SessionId,
    ) -> BoxFuture<'a, Result<(), Box<dyn Error + Send + Sync>>> {
        async move {
            self.sweep_session_from_removed_tree(*session_id, None)
                .await?;
            Ok(())
        }
        .boxed()
    }
}

impl<W: Watcher + Send + Sync + 'static> PendingFolderMoves for SessionWorkingFolders<W> {
    fn commit_tree_move<'a>(&'a self, change: TreeMoveWrite<'a>) -> BoxFuture<'a, TreeMoveResult> {
        async move {
            let path = FilesystemPath::new(change.new_root.to_string_lossy().into_owned())?;
            let checkpoint = crate::checkpoints::store::relocation::move_tree_versions(&change);
            let mut statements = change.statements;
            statements.push(checkpoint);
            Ok(self.commit_move(change.tree, &path, statements).await?)
        }
        .boxed()
    }
}

// The session's live workspace with its mount and whether that mount is a project's.
fn read_session_workspace(
    connection: &Connection,
    session_id: SessionId,
) -> Result<Option<(SessionWorkspace, RepoMountId, bool)>, SessionWorkingFolderError> {
    Ok(connection
        .prepare_cached(&SELECT_SESSION_WORKSPACE_SQL)?
        .query_row(
            named_params! { "@session_id": session_id.text().as_str() },
            |row| {
                Ok((
                    SessionWorkspace {
                        place: place_column(row, 5)?,
                        id: text_column(row, 0, |text| WorkspaceId::new(&text))?,
                        state: text_column(row, 1, closed_word)?,
                        folder: row.get::<_, Option<String>>(4)?.map(PathBuf::from),
                        tree: optional_text_column(row, 6, |text| WorktreeId::new(&text))?,
                    },
                    text_column(row, 2, |text| RepoMountId::new(&text))?,
                    row.get::<_, bool>(3)?,
                ))
            },
        )
        .optional()?)
}

// A `preparing` or `rootLost` workspace is not yet working in its folder, so asking for it again
// moves it there, which repairs it.
async fn is_working_in(
    git: &GitRunner,
    workspace: &SessionWorkspace,
    requested: &Path,
) -> Result<bool, SessionWorkingFolderError> {
    Ok(
        workspace.state == WorkspaceState::Ready
            && same_checkout(git, workspace, requested).await?,
    )
}

async fn same_checkout(
    git: &GitRunner,
    workspace: &SessionWorkspace,
    requested: &Path,
) -> Result<bool, SessionWorkingFolderError> {
    let Some(folder) = &workspace.folder else {
        return Ok(false);
    };
    Ok(canonical(git, workspace.place.as_ref(), folder).await?
        == canonical(git, workspace.place.as_ref(), requested).await?)
}

async fn canonical(
    git: &GitRunner,
    place: Option<&Place>,
    folder: &Path,
) -> Result<PathBuf, SessionWorkingFolderError> {
    folder_key(git, place, folder)
        .await
        .map_err(SessionWorkingFolderError::Folder)
}

#[cfg(test)]
mod tests;
