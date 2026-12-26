//! A worktree the daemon made, moved while the service runs, followed to its new folder with no
//! notice, once the working-folder watch read where its folder went, or once a run's setup found
//! its folder gone and the tree standing elsewhere:
//!
//! - One follow of an old folder runs at a time, whoever found the move; a tree whose row left the
//!   old folder meanwhile was followed already and is passed over.
//! - A run's setup reads where the tree went through the watch's open handle on it, else from
//!   the one folder git names its branch checked out in, taken only where the tree git reads there
//!   is this one by git's id for it; a `git worktree move` is found so, and a tree the person made
//!   on the branch is never taken for it while git keeps the daemon tree's record.
//! - The preparation hold of each live workspace in the old folder, on any mount of the tree's
//!   repository, since another mount's workspace may bind the tree, is taken first, in id order,
//!   and kept to the end, so no run binds there, no other move takes one, and a rebuild of the old
//!   folder waits. Under the holds the old folder is read again: one standing there once more was
//!   rebuilt first, so the moved copy is left apart, as one moved while the service was closed.
//! - A move not followed, left apart or failed before the tree's row moved, has the old folder's
//!   watch armed again, so a tree standing there is watched and one that is gone goes on as a root
//!   that went.
//! - Git's record is repaired first. The tree, its active run paths and its
//!   workspaces move in one transaction. A workspace with a moved execution
//!   root waits for admission under its hold or by the next setup after a stop.
//! - A bound workspace keeps its mode and any subfolder below the checkout.
//!   Runs that outlive a workspace change keep following their own checkout.
//! - Pending moves into the old folder follow the tree to its new folder.

use std::borrow::Cow;
use std::error::Error;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};

use futures::future::BoxFuture;
use notify::{RecommendedWatcher, Watcher};
use rusqlite::named_params;
use rusqlite::{Connection, OptionalExtension};
use sidekicks_contracts::place::Place;
use sidekicks_contracts::repo::mount::{RepoMountId, RepoMountState, WorkspaceState};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::worktree::lifecycle::WorktreeId;
use sidekicks_std::keyed_lock::{KeyHold, KeyedLock};
use sidekicks_store::database::connection::read_pool::{
    DatabaseReadError, DatabaseReadPool, ReadLength,
};
use sidekicks_store::database::statement::{
    StatementBindings, StatementResult, WriteStatement, json_list_binding, nullable_text_binding,
    place_value, text_binding,
};
use sidekicks_store::database::stored_column::{
    optional_text_column, returned_parsed, text_column,
};
use sidekicks_store::database::writer::DatabaseWriter;
use tokio::sync::broadcast::{self, error::RecvError};
use tokio_util::sync::CancellationToken;

use crate::execution_root::{ExecutionRootService, WorkspacePreparationHold};
use crate::folder::absence::is_folder_gone;
use crate::folder::moved_path::{RebasedWorkspace, WORKSPACE_PATH_COLUMNS, WorkspacePaths};
use crate::git::process::GitRunner;
use crate::git::worktree::branch_standing::{BranchStanding, DaemonTree, read_branch_standing};
use crate::git::worktree::occupancy::repository_mounts_of;
use crate::git::worktree::rows::{available_move_target, made_worktree_state_predicate};
use crate::git::worktree::tree_records::hold_records_in;
use crate::git::worktree::tree_records::ownership::{
    RegisteredWorktree, RegistrationRead, TreeRegistration, read_registration,
};
use crate::git::worktree::tree_records::publication::IssuedLink;
use crate::git::worktree::watch::{MovedTree, WorkingFolderWatcher};
use crate::project::list_feed::ProjectListFeed;
use crate::repo::mount::reattach::RepoMountReattachService;
use crate::row_guards::{CHECKOUT_TREE_METADATA_PATH, COMMON_DIR_METADATA_PATH};
use crate::run_setup_gates::execution_root::run_workspace::RunWorkspace;
use crate::service::checkout::CheckoutOwner;
use crate::service::{WorkspaceService, WorkspaceServiceError};
use crate::trust_envelope::same_location;

mod recovery;
mod runs;

pub use recovery::CheckoutRecovery;

/// Statements for the live workspaces, active runs, original registration
/// and moves whose reciprocal Git links were being written at a stop.
pub const MOVED_TREE_STATEMENT_CAPACITY: usize = 4;

// Reused before repair and at publication. A rebuild or discard takes
// precedence over a late notification about its old checkout.
static MOVABLE: LazyLock<String> = LazyLock::new(|| {
    format!(
        "tree.id = @worktree_id AND tree.repo_mount_id = @repo_mount_id AND tree.fs_root = @old_root
         AND tree.git_registration IS NOT NULL AND tree.pending_rebuild IS NULL AND {}
         AND (tree.pending_link IS NULL OR
              json_extract(tree.pending_link, '$.checkout_move') = @checkout_root)
         AND mount.id = tree.repo_mount_id AND mount.state = '{}' AND mount.place IS @place
         AND NOT EXISTS (SELECT 1 FROM removed_worktrees
                          WHERE original_worktree_id = tree.id AND removed_at IS NULL)",
        made_worktree_state_predicate("tree"),
        <&'static str>::from(RepoMountState::Attached),
    )
});

static SELECT_TREE_AT_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT json_extract(mount.metadata, '{COMMON_DIR_METADATA_PATH}'), tree.git_registration,
                tree.pending_link
           FROM worktrees AS tree JOIN repo_mounts AS mount ON mount.id = tree.repo_mount_id
          WHERE {}",
        MOVABLE.as_str()
    )
});

static MOVE_TREE_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "UPDATE worktrees AS tree SET fs_root = @checkout_root, updated_at = @now,
            git_registration = @next, pending_link = NULL
           FROM repo_mounts AS mount WHERE {}
            AND tree.git_registration = @registration AND tree.pending_link IS @issued
            AND json_extract(mount.metadata, '{COMMON_DIR_METADATA_PATH}') = @common
            AND {available}",
        MOVABLE.as_str(),
        available = available_move_target(),
    )
});

// Only the current checkout owns these paths. A proposed creation can
// already have a preparing id while the stored path belongs to its source.
static SELECTED: LazyLock<String> = LazyLock::new(|| {
    format!(
        "repo_mount_id IN ({}) AND state <> '{}'
           AND json_extract(metadata, '{CHECKOUT_TREE_METADATA_PATH}') IS @tree",
        repository_mounts_of("@repo_mount_id"),
        <&'static str>::from(WorkspaceState::Archived),
    )
});

static SELECT_REPOSITORY_WORKSPACES_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT {} FROM workspaces WHERE {} ORDER BY id",
        WORKSPACE_PATH_COLUMNS.as_str(),
        SELECTED.as_str(),
    )
});

// An arriving or departing workspace invalidates this move even when its
// path is spelled differently. An unrelated checkout can reuse the old name.
static LEFT_BEHIND_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT 1 FROM workspaces WHERE ({}) <> (id IN (SELECT value FROM json_each(@ids)))
         LIMIT 1",
        SELECTED.as_str(),
    )
});

const MOVED_RUNS_STATEMENT: usize = 1;

/// A checkout's guarded transfer and the remaining session notices to commit with it.
pub struct TreeMoveWrite<'a> {
    /// The verified worktree whose name changed.
    pub tree: WorktreeId,
    /// The filesystem that owns the checkout.
    pub place: Option<&'a Place>,
    /// The tree's name before this verified move.
    pub old_root: &'a Path,
    /// The verified new name.
    pub new_root: &'a Path,
    /// Move the tree, workspaces and live runs before any pending move events.
    pub statements: Vec<WriteStatement>,
}

/// Results from the checkout move prelude, in statement order.
pub type TreeMoveResult = Result<Vec<StatementResult>, Box<dyn Error + Send + Sync>>;

/// The session owner adds the guarded pending moves and their notices.
pub trait PendingFolderMoves: Send + Sync {
    /// Commit the entire transfer or fail without publishing any of its rows.
    fn commit_tree_move<'a>(&'a self, change: TreeMoveWrite<'a>) -> BoxFuture<'a, TreeMoveResult>;
}

/// What the tree-move follower runs with; `W` is the worktree setup card's file watch.
pub struct MovedTreeFollowerDeps<W = RecommendedWatcher> {
    /// The writer that records each Git link before its rename.
    pub writer: Arc<DatabaseWriter>,
    /// The read pool, sized with [`MOVED_TREE_STATEMENT_CAPACITY`].
    pub reads: Arc<DatabaseReadPool>,
    /// The git that repairs the moved tree's record.
    pub git: GitRunner,
    /// The owner of workspace preparation holds.
    pub execution_roots: Arc<ExecutionRootService<W>>,
    /// The same admission used for workspaces following a moved repository.
    pub reattach: Arc<RepoMountReattachService<W>>,
    /// The live projects list, told when a run's folder moved without an event.
    pub list_feed: Arc<ProjectListFeed>,
    /// The sessions' pending moves the tree's move carries.
    pub pending_moves: Arc<dyn PendingFolderMoves>,
    /// The working-folder watch, which arms the old folder's watch again for a move not followed
    /// and reads where a tree it holds open went.
    pub folder_watch: Arc<WorkingFolderWatcher<W>>,
}

/// Follows each worktree moved while the service runs, as the working-folder watch or a run's
/// setup finds it.
pub struct MovedTreeFollower<W = RecommendedWatcher> {
    writer: Arc<DatabaseWriter>,
    reads: Arc<DatabaseReadPool>,
    git: GitRunner,
    execution_roots: Arc<ExecutionRootService<W>>,
    reattach: Arc<RepoMountReattachService<W>>,
    list_feed: Arc<ProjectListFeed>,
    pending_moves: Arc<dyn PendingFolderMoves>,
    folder_watch: Arc<WorkingFolderWatcher<W>>,
    // One follow of an old folder at a time, keyed by the folder as the tree's row stores it.
    follow_lock: KeyedLock<PathBuf>,
}

/// A daemon tree whose folder a run's setup found gone, as the run's workspace records it.
pub(crate) struct GoneTree {
    /// The tree.
    pub(crate) worktree_id: WorktreeId,
    /// The branch it is on.
    pub(crate) branch: String,
    /// The tree's verified registration, if one was established.
    pub(crate) registration: Option<TreeRegistration>,
    /// The workspace's mount.
    pub(crate) repo_mount_id: RepoMountId,
    /// Its folder as its row stores it, which is gone.
    pub(crate) old_root: PathBuf,
    /// The mount's folder, where git lists the repository's trees.
    pub(crate) repository: PathBuf,
    /// Where every git call on it runs.
    pub(crate) place: Option<Place>,
}

impl GoneTree {
    /// The exact tree a session was using or requested, including through another mount.
    pub(crate) fn registered(owner: CheckoutOwner, place: Option<Place>) -> Self {
        Self {
            worktree_id: owner.id,
            repo_mount_id: owner.mount,
            repository: owner.repository,
            old_root: owner.checkout,
            registration: Some(owner.registration),
            branch: owner.head_branch,
            place,
        }
    }

    /// Prefer a handle opened for this registration. A Git move can
    /// rewrite both links while still preserving the held checkout.
    pub(crate) async fn standing<W: Watcher + Send + 'static>(
        &self,
        git: &GitRunner,
        watcher: Option<&WorkingFolderWatcher<W>>,
    ) -> io::Result<BranchStanding> {
        let place = self.place.as_ref();
        if let (Some(watcher), Some(owner)) = (watcher, self.registration.as_ref())
            && let Some(moved) = watcher
                .locate_held_tree(
                    place,
                    &self.old_root,
                    self.repo_mount_id,
                    self.worktree_id,
                    owner,
                )
                .await
                .map_err(io::Error::other)?
        {
            return Ok(BranchStanding::InTree(moved.new_root));
        }
        read_branch_standing(
            git,
            place,
            &self.repository,
            DaemonTree {
                branch: &self.branch,
                folder: &self.old_root,
                registration: self.registration.as_ref(),
            },
        )
        .await
        .map_err(io::Error::other)
    }

    /// Locate the verified checkout elsewhere. A failed read is not proof
    /// of deletion.
    pub(crate) async fn locate<W: Watcher + Send + 'static>(
        &self,
        git: &GitRunner,
        watcher: &WorkingFolderWatcher<W>,
    ) -> io::Result<Option<MovedTree>> {
        let place = self.place.as_ref();
        let holder = self.standing(git, Some(watcher)).await?;
        let BranchStanding::InTree(holder) = holder else {
            return Ok(None);
        };
        let new_root = match crate::wsl::real_path(git, place, &holder).await {
            Ok(root) => root,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        };
        if same_location(place, &self.old_root, &new_root) {
            return Ok(None);
        }
        Ok(Some(MovedTree {
            worktree_id: self.worktree_id,
            repo_mount_id: self.repo_mount_id,
            old_root: self.old_root.clone(),
            new_root,
            place: self.place.clone(),
        }))
    }
}

/// Why a moved tree's row or the live workspaces in it could not be read.
#[derive(Debug, thiserror::Error)]
enum MovedTreeReadError {
    /// The database could not be read.
    #[error("the moved worktree's rows could not be read")]
    Read(#[from] DatabaseReadError),
    /// A stored row could not be read into its typed facts.
    #[error("a moved worktree's row could not be read")]
    Row(#[from] rusqlite::Error),
}

impl<W: Watcher + Send + 'static> MovedTreeFollower<W> {
    /// The follower over `deps`.
    pub fn new(deps: MovedTreeFollowerDeps<W>) -> Self {
        Self {
            writer: deps.writer,
            reads: deps.reads,
            git: deps.git,
            execution_roots: deps.execution_roots,
            reattach: deps.reattach,
            list_feed: deps.list_feed,
            pending_moves: deps.pending_moves,
            folder_watch: deps.folder_watch,
            follow_lock: KeyedLock::new(),
        }
    }

    /// Follows each tree move `moves` receives, one at a time, until `stop` is canceled or the
    /// watch stops; a move missed while it fell behind is logged, and that tree's workspaces read
    /// their folder as lost. `moves` is subscribed before the watch can send one.
    pub async fn run(
        self: Arc<Self>,
        mut moves: broadcast::Receiver<MovedTree>,
        stop: CancellationToken,
    ) {
        loop {
            let received = tokio::select! {
                biased;
                () = stop.cancelled() => return,
                received = moves.recv() => received,
            };
            match received {
                Ok(moved) => self.follow_once(&moved).await,
                Err(RecvError::Lagged(missed)) => tracing::warn!(
                    missed,
                    "moved worktrees were missed, so their workspaces read their folders as lost"
                ),
                Err(RecvError::Closed) => return,
            }
        }
    }

    /// Locate a selected or bound checkout by its recorded owner. Its mount
    /// can differ from the session's mount of the same repository.
    pub(crate) async fn follow_recorded_checkout(
        &self,
        service: &WorkspaceService,
        workspace: &RunWorkspace,
        tree: WorktreeId,
    ) -> Result<(), WorkspaceServiceError> {
        if let Some(owner) = service
            .recorded_checkout(workspace.repo_mount_id, tree)
            .await?
            && is_folder_gone(&self.git, workspace.place.as_ref(), &owner.checkout)
                .await
                .map_err(WorkspaceServiceError::Folder)?
        {
            service.assert_mount_healthy(workspace.id).await?;
            self.follow_gone_tree(&GoneTree::registered(owner, workspace.place.clone()))
                .await;
        }
        Ok(())
    }

    /// Follows `gone`, a tree whose folder a run's setup found gone, to where it stands now, and
    /// returns once that follow ends: where the working-folder watch's open handle on it reads it,
    /// else the folder git lists its branch checked out in, which stands. A follow of the old
    /// folder already under way is waited for first. A tree found nowhere is left as it is, and
    /// every failure is logged, so the run's setup goes on as it would have.
    async fn follow_gone_tree(&self, gone: &GoneTree) {
        let follow_hold = self.follow_lock.acquire(gone.old_root.clone()).await;
        let moved = match gone.locate(&self.git, &self.folder_watch).await {
            Ok(Some(moved)) => moved,
            Ok(None) => return,
            Err(error) => {
                tracing::warn!(
                    worktree_id = %gone.worktree_id,
                    error = &error as &(dyn Error + 'static),
                    "the moved worktree could not be located"
                );
                return;
            }
        };
        self.follow_unfollowed(&follow_hold, &moved).await;
    }

    // Follows `moved` once no other follow of its old folder is under way.
    async fn follow_once(&self, moved: &MovedTree) {
        let follow_hold = self.follow_lock.acquire(moved.old_root.clone()).await;
        self.follow_unfollowed(&follow_hold, moved).await;
    }

    // Follows `moved` as `follow` does under `_follow_hold`, the hold on its old folder, unless its
    // row left the old folder meanwhile, which a follow of it did.
    async fn follow_unfollowed(&self, _follow_hold: &KeyHold<'_, PathBuf>, moved: &MovedTree) {
        match self.registration(moved).await {
            Ok(Some((owner, _))) => self.follow(moved, &owner).await,
            Ok(None) => {}
            Err(error) => tracing::warn!(
                worktree_id = %moved.worktree_id,
                error = &error as &(dyn Error + 'static),
                "a moved worktree's row could not be read, so it is not followed"
            ),
        }
    }

    async fn registration(
        &self,
        moved: &MovedTree,
    ) -> Result<Option<(RegisteredWorktree, Option<IssuedLink>)>, MovedTreeReadError> {
        let moved = moved.clone();
        self.reads
            .read(ReadLength::Short, move |connection| {
                read_registration_at(connection, &moved)
            })
            .await
    }

    // Follows the tree as `follow_held` does, then arms the old folder's watch again where the
    // tree was not followed.
    async fn follow(&self, moved: &MovedTree, owner: &RegisteredWorktree) {
        if !self.follow_held(moved, owner).await {
            self.rearm_old_folder(moved).await;
        }
    }

    // Takes the holds of the live workspaces in the old folder, then, while the old folder is
    // still gone, repairs git's record and moves the tree's row, its runs' folders, the pending
    // moves into it and each held workspace still there, letting the holds go after the last.
    // Answers whether the tree's row moved.
    async fn follow_held(&self, moved: &MovedTree, owner: &RegisteredWorktree) -> bool {
        let read = match self.read_workspaces_in(moved).await {
            Ok(workspaces) => workspaces,
            Err(error) => {
                tracing::warn!(
                    worktree_id = %moved.worktree_id,
                    error = &error as &(dyn Error + 'static),
                    "a moved worktree's workspaces could not be read, so it is not followed"
                );
                return false;
            }
        };
        // Taken before anything else, so a rebuild of the old folder, which binds under these
        // holds, either ran first and is seen below or waits until every workspace has moved.
        // Each other holder takes one hold at a time, so the id order cannot wait on itself.
        let mut holds = Vec::with_capacity(read.len());
        for workspace in read {
            holds.push(self.execution_roots.hold_preparation(workspace.id()).await);
        }
        // A workspace may have moved out while its hold was awaited. Never
        // overwrite its newer choice or pick up a new arrival without a hold.
        let workspaces = match self.read_workspaces_in(moved).await {
            Ok(current)
                if current.iter().all(|row| {
                    holds
                        .binary_search_by_key(&row.id(), WorkspacePreparationHold::workspace_id)
                        .is_ok()
                }) =>
            {
                current
            }
            Ok(_) => return false,
            Err(error) => {
                tracing::warn!(
                    error = &error as &(dyn Error + 'static),
                    "the workspaces in a moved checkout could not be rechecked"
                );
                return false;
            }
        };
        let records = match hold_records_in(&self.git, moved.place.as_ref(), &owner.common).await {
            Ok(hold) => hold,
            Err(error) => {
                tracing::warn!(
                    error = &error as &(dyn Error + 'static),
                    "the moved worktree's repository could not be held"
                );
                return false;
            }
        };
        let Some((next, issued)) = self.repair_move(moved, owner).await else {
            return false;
        };
        let live = match runs::checked_moves(&self.git, &self.reads, moved, owner, &next).await {
            Ok(live) => live,
            Err(error) => {
                tracing::warn!(
                    error = &error as &(dyn Error + 'static),
                    "a run could not follow the moved worktree"
                );
                return false;
            }
        };
        let place = moved.place.as_ref();
        let (old, current) = tokio::join!(
            crate::wsl::entry_kind(&self.git, place, &moved.old_root),
            read_registration(&self.git, place, &moved.new_root, RegistrationRead::Check)
        );
        if !matches!(old, Ok(None)) || !matches!(current, Ok(Some(ref pair)) if pair == &next) {
            tracing::warn!(
                worktree_id = %moved.worktree_id,
                "the moved checkout could not be verified after checking its live runs"
            );
            return false;
        }
        let statements =
            tree_move_statements(moved, owner, &next, issued.as_ref(), &workspaces, live);
        let change = TreeMoveWrite {
            tree: moved.worktree_id,
            place,
            old_root: &moved.old_root,
            new_root: &moved.new_root,
            statements,
        };
        let results = match self.pending_moves.commit_tree_move(change).await {
            Ok(results) => results,
            Err(error) => {
                tracing::warn!(
                    worktree_id = %moved.worktree_id,
                    error = &*error as &(dyn Error + 'static),
                    "a moved worktree's row could not follow it, so its workspaces read their \
                     folder as lost"
                );
                return false;
            }
        };
        drop(records);
        let sessions = results
            .get(MOVED_RUNS_STATEMENT)
            .into_iter()
            .flat_map(|result| &result.rows)
            .map(|row| returned_parsed(row, 0, SessionId::new))
            .collect::<rusqlite::Result<Vec<_>>>();
        match sessions {
            Ok(ids) if !ids.is_empty() => self.list_feed.refresh_sessions(&ids),
            Ok(_) => {}
            Err(error) => tracing::warn!(
                error = &error as &(dyn Error + 'static),
                "the sessions of runs in a moved worktree could not be read"
            ),
        }
        self.admit_workspaces(&holds, &workspaces).await;
        true
    }

    // Arms the watch of the tree's old folder again: a tree standing there is watched, and one that
    // is gone goes on as a root that went.
    async fn rearm_old_folder(&self, moved: &MovedTree) {
        if let Err(error) = self
            .folder_watch
            .rearm_folder(moved.place.as_ref(), &moved.old_root)
            .await
        {
            tracing::warn!(
                worktree_id = %moved.worktree_id,
                error = &error as &(dyn Error + 'static),
                "the watch of a moved worktree's old folder could not be armed again"
            );
        }
    }

    // Each workspace keeps the rebased paths and mode in its own row. Its
    // setup gate can complete the same admission after a service restart.
    async fn admit_workspaces(
        &self,
        holds: &[WorkspacePreparationHold<'_>],
        moved: &[RebasedWorkspace],
    ) {
        for hold in holds {
            let workspace_id = hold.workspace_id();
            if moved
                .binary_search_by_key(&workspace_id, RebasedWorkspace::id)
                .is_err()
            {
                continue;
            }
            if let Err(error) = self.reattach.prepare_moved_workspace_held(hold).await {
                tracing::warn!(
                    %workspace_id,
                    error = &error as &(dyn Error + 'static),
                    "a workspace could not follow its moved worktree"
                );
            }
        }
    }

    async fn read_workspaces_in(
        &self,
        moved: &MovedTree,
    ) -> Result<Vec<RebasedWorkspace>, MovedTreeReadError> {
        let moved = moved.clone();
        self.reads
            .read(ReadLength::Short, move |connection| {
                let mut statement = connection.prepare_cached(&SELECT_REPOSITORY_WORKSPACES_SQL)?;
                let rows = statement.query_map(
                    named_params! {
                        "@repo_mount_id": moved.repo_mount_id.text().as_str(),
                        "@tree": moved.worktree_id.text().as_str(),
                    },
                    WorkspacePaths::read,
                )?;
                let mut workspaces = Vec::new();
                for row in rows {
                    let paths = row?;
                    let place = moved.place.as_ref();
                    if paths.has_checkout(place, &moved.old_root) {
                        workspaces.push(paths.rebase(place, &moved.old_root, &moved.new_root));
                    }
                }
                Ok(workspaces)
            })
            .await
    }
}

// Recheck the selected workspaces in the transfer's transaction.
fn tree_move_statements(
    moved: &MovedTree,
    owner: &RegisteredWorktree,
    next: &TreeRegistration,
    issued: Option<&IssuedLink>,
    workspaces: &[RebasedWorkspace],
    live: [WriteStatement; 2],
) -> Vec<WriteStatement> {
    let ids = workspaces
        .iter()
        .map(RebasedWorkspace::id)
        .collect::<Vec<_>>();
    let now = WireInstant::now();
    let mount = text_binding("@repo_mount_id", moved.repo_mount_id.text().as_str());
    let worktree = text_binding("@worktree_id", moved.worktree_id.text().as_str());
    let common = text_binding("@common", &owner.common.to_string_lossy());
    let mut statements = vec![WriteStatement {
        sql: Cow::Borrowed(MOVE_TREE_SQL.as_str()),
        bindings: StatementBindings::Named(vec![
            worktree,
            mount.clone(),
            (Cow::Borrowed("@place"), place_value(moved.place.as_ref())),
            common,
            text_binding("@registration", &owner.registration.text()),
            text_binding("@next", &next.text()),
            nullable_text_binding("@issued", issued.map(IssuedLink::text).as_deref()),
            text_binding("@old_root", &moved.old_root.to_string_lossy()),
            text_binding("@checkout_root", &moved.new_root.to_string_lossy()),
            text_binding("@now", now.as_str()),
        ]),
        expected_row_count: Some(1),
    }];
    statements.extend(live);
    statements.extend(workspaces.iter().map(|row| row.statement(None, &now)));
    statements.push(WriteStatement {
        sql: Cow::Borrowed(LEFT_BEHIND_SQL.as_str()),
        bindings: StatementBindings::Named(vec![
            mount,
            text_binding("@tree", moved.worktree_id.text().as_str()),
            json_list_binding("@ids", &ids),
        ]),
        expected_row_count: Some(0),
    });
    statements
}

// The registration only while its row and mount still stand at the original place.
fn read_registration_at(
    connection: &Connection,
    moved: &MovedTree,
) -> Result<Option<(RegisteredWorktree, Option<IssuedLink>)>, MovedTreeReadError> {
    Ok(connection
        .prepare_cached(&SELECT_TREE_AT_SQL)?
        .query_row(
            named_params! {
                "@worktree_id": moved.worktree_id.text().as_str(),
                "@repo_mount_id": moved.repo_mount_id.text().as_str(),
                "@place": place_value(moved.place.as_ref()),
                "@old_root": moved.old_root.to_string_lossy().as_ref(),
                "@checkout_root": moved.new_root.to_string_lossy().as_ref(),
            },
            |row| {
                Ok((
                    RegisteredWorktree {
                        common: PathBuf::from(row.get::<_, String>(0)?),
                        registration: text_column(row, 1, TreeRegistration::parse)?,
                    },
                    optional_text_column(row, 2, IssuedLink::parse)?,
                ))
            },
        )
        .optional()?)
}
