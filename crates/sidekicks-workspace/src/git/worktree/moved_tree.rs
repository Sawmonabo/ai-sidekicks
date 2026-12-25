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
//! - git's record of the tree is repaired in its new folder, then the tree's row moves in one
//!   write that reads, in the same transaction, its runs still under way.
//! - Each such run's folders move with it, so its end captures, releases and reprobes the tree
//!   where it stands; the run's provider goes on in the folder it has open, which moved with it.
//! - Every session's pending move into the old folder is rewritten to the new one.
//! - Each held workspace still in the old folder moves into the tree through the one move every
//!   caller takes, which appends its preparation's events, so its session's folder and watch
//!   follow.
//! - A failure is logged and the rest goes on; a workspace left behind reads its folder as lost.

use std::borrow::Cow;
use std::error::Error;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};

use futures::future::BoxFuture;
use notify::{RecommendedWatcher, Watcher};
use rusqlite::named_params;
use rusqlite::types::Value;
use rusqlite::{Connection, OptionalExtension};
use sidekicks_contracts::place::Place;
use sidekicks_contracts::repo::mount::{RepoMountId, RepoMountState, WorkspaceId, WorkspaceState};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::worktree::lifecycle::WorktreeId;
use sidekicks_std::keyed_lock::{KeyHold, KeyedLock};
use sidekicks_store::database::connection::read_pool::{
    DatabaseReadError, DatabaseReadPool, ReadLength,
};
use sidekicks_store::database::statement::{
    StatementBindings, WriteStatement, place_value, text_binding,
};
use sidekicks_store::database::stored_column::{returned_parsed, returned_text, text_column};
use sidekicks_store::database::writer::DatabaseWriter;
use tokio::sync::broadcast::{self, error::RecvError};
use tokio_util::sync::CancellationToken;

use crate::execution_root::{ExecutionRootService, WorkspacePreparationHold};
use crate::folder::absence::is_folder_gone;
use crate::folder::canonical_path::folder_key;
use crate::folder::moved_path::rebased_path;
use crate::git::process::GitRunner;
use crate::git::worktree::branch_standing::{BranchStanding, DaemonTree, read_branch_standing};
use crate::git::worktree::occupancy::repository_mounts_of;
use crate::git::worktree::rows::standing_worktree_state_predicate;
use crate::git::worktree::tree_records::hold_records_in;
use crate::git::worktree::tree_records::ownership::{RegisteredWorktree, TreeRegistration};
use crate::git::worktree::watch::{MovedTree, WorkingFolderWatcher};
use crate::project::list_feed::ProjectListFeed;
use crate::row_guards::{CHECKOUT_ROOT_METADATA_PATH, COMMON_DIR_METADATA_PATH};
use crate::trust_envelope::is_contained_within;

/// The statements the tree-move follower keeps prepared on each read connection: its repository's
/// live workspaces, and whether a tree's row still stands at its old folder.
pub const MOVED_TREE_STATEMENT_CAPACITY: usize = 2;

// Reused before repair and at publication. A rebuild or discard takes
// precedence over a late notification about its old checkout.
static MOVABLE: LazyLock<String> = LazyLock::new(|| {
    format!(
        "tree.id = @worktree_id AND tree.repo_mount_id = @mount AND tree.fs_root = @old_root
         AND tree.git_registration IS NOT NULL AND tree.pending_rebuild IS NULL AND {}
         AND mount.id = tree.repo_mount_id AND mount.state = '{}' AND mount.place IS @place
         AND NOT EXISTS (SELECT 1 FROM removed_worktrees
                          WHERE original_worktree_id = tree.id AND removed_at IS NULL)",
        standing_worktree_state_predicate("tree"),
        <&'static str>::from(RepoMountState::Attached),
    )
});

static SELECT_TREE_AT_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT json_extract(mount.metadata, '{COMMON_DIR_METADATA_PATH}'), tree.git_registration
           FROM worktrees AS tree JOIN repo_mounts AS mount ON mount.id = tree.repo_mount_id
          WHERE {}",
        MOVABLE.as_str()
    )
});

static MOVE_TREE_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "UPDATE worktrees AS tree SET fs_root = @new_root, updated_at = @now,
            git_registration = @next
           FROM repo_mounts AS mount WHERE {}
            AND tree.git_registration = @registration
            AND json_extract(mount.metadata, '{COMMON_DIR_METADATA_PATH}') = @common",
        MOVABLE.as_str()
    )
});

// The tree's runs still under way, with the folders each works in.
const SELECT_LIVE_TREE_RUNS_SQL: &str = "SELECT run_id, session_id, execution_root, checkout_root
   FROM run_execution_contexts
  WHERE worktree_id = @worktree_id AND released_at IS NULL
  ORDER BY created_at ASC, run_id ASC";

// The stored folders of the live workspaces on every mount of the mount's repository, in the
// order their holds are taken.
static SELECT_REPOSITORY_WORKSPACES_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT id, fs_root, json_extract(metadata, '{CHECKOUT_ROOT_METADATA_PATH}')
   FROM workspaces
  WHERE repo_mount_id IN ({mounts}) AND state <> '{archived}'
  ORDER BY id",
        mounts = repository_mounts_of("@repo_mount_id"),
        archived = <&'static str>::from(WorkspaceState::Archived),
    )
});

// One run's folders carried to the tree's new folder, while the run is under way and its folders
// are still the ones read.
const MOVE_RUN_SQL: &str = "UPDATE run_execution_contexts
    SET execution_root = @execution_root, checkout_root = @checkout_root
  WHERE run_id = @run_id AND released_at IS NULL AND execution_root = @read_execution_root
    AND checkout_root = @read_checkout_root";

// The position of the runs' read in the row's write.
const TREE_RUNS_STATEMENT: usize = 1;

/// The sessions' pending working-folder moves a tree's move carries, which the session crate
/// implements. Fails with the implementation's own failure.
pub trait PendingFolderMoves: Send + Sync {
    /// Rewrites every session's pending move into `old_root`, the whole tree, to `new_root`, each
    /// with the event saying so.
    fn follow_tree_move<'a>(
        &'a self,
        place: Option<&'a Place>,
        old_root: &'a Path,
        new_root: &'a Path,
    ) -> BoxFuture<'a, Result<(), Box<dyn Error + Send + Sync>>>;
}

/// What the tree-move follower runs with; `W` is the worktree setup card's file watch.
pub struct MovedTreeFollowerDeps<W = RecommendedWatcher> {
    /// The read pool, sized with [`MOVED_TREE_STATEMENT_CAPACITY`].
    pub reads: Arc<DatabaseReadPool>,
    /// The writer the rows move through.
    pub writer: Arc<DatabaseWriter>,
    /// The git that repairs the moved tree's record.
    pub git: GitRunner,
    /// The one move a workspace takes into a tree its repository has.
    pub execution_roots: Arc<ExecutionRootService<W>>,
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
    reads: Arc<DatabaseReadPool>,
    writer: Arc<DatabaseWriter>,
    git: GitRunner,
    execution_roots: Arc<ExecutionRootService<W>>,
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

// One run under way in the moved tree, as read.
struct LiveTreeRun {
    run_id: String,
    session_id: SessionId,
    execution_root: String,
    checkout_root: String,
}

impl<W: Watcher + Send + 'static> MovedTreeFollower<W> {
    /// The follower over `deps`.
    pub fn new(deps: MovedTreeFollowerDeps<W>) -> Self {
        Self {
            reads: deps.reads,
            writer: deps.writer,
            git: deps.git,
            execution_roots: deps.execution_roots,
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

    /// Follows `gone`, a tree whose folder a run's setup found gone, to where it stands now, and
    /// returns once that follow ends: where the working-folder watch's open handle on it reads it,
    /// else the folder git lists its branch checked out in, which stands. A follow of the old
    /// folder already under way is waited for first. A tree found nowhere is left as it is, and
    /// every failure is logged, so the run's setup goes on as it would have.
    pub(crate) async fn follow_gone_tree(&self, gone: &GoneTree) {
        let follow_hold = self.follow_lock.acquire(gone.old_root.clone()).await;
        let held = match self
            .folder_watch
            .locate_held_tree(gone.place.as_ref(), &gone.old_root, gone.repo_mount_id)
            .await
        {
            Ok(held) => held,
            Err(error) => {
                tracing::warn!(
                    worktree_id = %gone.worktree_id,
                    error = &error as &(dyn Error + 'static),
                    "where the watch holds a gone worktree could not be read"
                );
                None
            }
        };
        let moved = match held {
            Some(moved) => moved,
            None => match self.find_branch_tree(gone).await {
                Some(moved) => moved,
                None => return,
            },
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
            Ok(Some(owner)) => self.follow(moved, &owner).await,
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
    ) -> Result<Option<RegisteredWorktree>, MovedTreeReadError> {
        let moved = moved.clone();
        self.reads
            .read(ReadLength::Short, move |connection| {
                read_registration_at(connection, &moved)
            })
            .await
    }

    // The move of `gone` to the folder git lists its branch checked out in, where the tree git
    // reads there is `gone` itself by git's id for it; `None` when the branch stands anywhere else,
    // and on a failure, which is logged.
    async fn find_branch_tree(&self, gone: &GoneTree) -> Option<MovedTree> {
        let standing = read_branch_standing(
            &self.git,
            gone.place.as_ref(),
            &gone.repository,
            DaemonTree {
                branch: &gone.branch,
                folder: &gone.old_root,
                registration: gone.registration.as_ref(),
            },
        )
        .await;
        let holder = match standing {
            Ok(BranchStanding::InTree(holder)) => holder,
            Ok(BranchStanding::Gone | BranchStanding::Free | BranchStanding::Elsewhere(_)) => {
                return None;
            }
            Err(error) => {
                tracing::warn!(
                    worktree_id = %gone.worktree_id,
                    error = &error as &(dyn Error + 'static),
                    "where a gone worktree's branch stands could not be read to find the worktree"
                );
                return None;
            }
        };
        // A folder gone since git named it does not stand; any other failure to resolve it is
        // logged.
        let new_root = match crate::wsl::real_path(&self.git, gone.place.as_ref(), &holder).await {
            Ok(new_root) => new_root,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return None,
            Err(error) => {
                tracing::warn!(
                    worktree_id = %gone.worktree_id,
                    error = &error as &(dyn Error + 'static),
                    "the folder a gone worktree's branch is checked out in could not be resolved"
                );
                return None;
            }
        };
        let (old_key, new_key) = (
            folder_key(&self.git, gone.place.as_ref(), &gone.old_root).await,
            folder_key(&self.git, gone.place.as_ref(), &new_root).await,
        );
        match (old_key, new_key) {
            (Ok(old_key), Ok(new_key)) if old_key != new_key => Some(MovedTree {
                worktree_id: gone.worktree_id,
                repo_mount_id: gone.repo_mount_id,
                old_root: gone.old_root.clone(),
                new_root,
                place: gone.place.clone(),
            }),
            (Ok(_), Ok(_)) => None,
            (Err(error), _) | (_, Err(error)) => {
                tracing::warn!(
                    worktree_id = %gone.worktree_id,
                    error = &error as &(dyn Error + 'static),
                    "a gone worktree's folders could not be resolved to compare them"
                );
                None
            }
        }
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
        for workspace_id in read {
            holds.push(self.execution_roots.hold_preparation(workspace_id).await);
        }
        // One standing there again was rebuilt before the holds were taken, so the moved copy is
        // left apart, as is everything when the folder cannot be read within the read ceiling.
        match is_folder_gone(&self.git, moved.place.as_ref(), &moved.old_root).await {
            Ok(true) => {}
            Ok(false) => {
                tracing::info!(
                    worktree_id = %moved.worktree_id,
                    "a moved worktree's old folder was made again first, so the moved copy is \
                     left apart"
                );
                return false;
            }
            Err(error) => {
                tracing::warn!(
                    worktree_id = %moved.worktree_id,
                    error = &error as &(dyn Error + 'static),
                    "a moved worktree's old folder could not be read, so the moved copy is left \
                     apart"
                );
                return false;
            }
        }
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
        let held = match self
            .folder_watch
            .move_proof(moved, &owner.registration)
            .await
        {
            Ok(held) => held,
            Err(error) => {
                tracing::warn!(
                    error = &error as &(dyn Error + 'static),
                    "the moved worktree's handle could not be located"
                );
                return false;
            }
        };
        match self.registration(moved).await {
            Ok(Some(now)) if &now == owner => {}
            Ok(_) => return false,
            Err(error) => {
                tracing::warn!(
                    error = &error as &(dyn Error + 'static),
                    "the moved worktree's registration could not be rechecked"
                );
                return false;
            }
        }
        let next = match owner
            .follow(
                &self.git,
                moved.place.as_ref(),
                &moved.old_root,
                &moved.new_root,
                held.as_deref(),
            )
            .await
        {
            Ok(next) => next,
            Err(error) => {
                tracing::warn!(
                    worktree_id = %moved.worktree_id,
                    error = &error as &(dyn Error + 'static),
                    "the moved worktree could not be verified or repaired"
                );
                return false;
            }
        };
        let statements = tree_move_statements(moved, owner, &next);
        let results = match self.writer.write(statements).await {
            Ok(results) => results,
            Err(error) => {
                tracing::warn!(
                    worktree_id = %moved.worktree_id,
                    error = &error as &(dyn Error + 'static),
                    "a moved worktree's row could not follow it, so its workspaces read their \
                     folder as lost"
                );
                return false;
            }
        };
        drop(records);
        let rows = results
            .get(TREE_RUNS_STATEMENT)
            .map_or(&[][..], |result| result.rows.as_slice());
        match read_live_tree_runs(rows) {
            Ok(runs) => self.move_runs(moved, runs).await,
            Err(error) => tracing::warn!(
                error = &error as &(dyn Error + 'static),
                "a moved worktree's runs could not be read, so their folders are not moved"
            ),
        }
        if let Err(error) = self
            .pending_moves
            .follow_tree_move(moved.place.as_ref(), &moved.old_root, &moved.new_root)
            .await
        {
            tracing::warn!(
                worktree_id = %moved.worktree_id,
                error = &*error as &(dyn Error + 'static),
                "the pending moves into a moved worktree could not follow it"
            );
        }
        self.move_workspaces(moved, &holds).await;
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

    // Moves each held workspace still in the old folder into the tree, read again under the holds,
    // so one that moved out before its hold was taken stays where it went.
    async fn move_workspaces(&self, moved: &MovedTree, holds: &[WorkspacePreparationHold<'_>]) {
        let standing = match self.read_workspaces_in(moved).await {
            Ok(standing) => standing,
            Err(error) => {
                tracing::warn!(
                    worktree_id = %moved.worktree_id,
                    error = &error as &(dyn Error + 'static),
                    "a moved worktree's workspaces could not be read, so they read their folder \
                     as lost"
                );
                return;
            }
        };
        for hold in holds {
            let workspace_id = hold.workspace_id();
            if !standing.contains(&workspace_id) {
                continue;
            }
            if let Err(error) = self
                .execution_roots
                .move_to_folder_held(hold, &moved.new_root)
                .await
            {
                tracing::warn!(
                    %workspace_id,
                    error = &error as &(dyn Error + 'static),
                    "a workspace could not follow its moved worktree"
                );
            }
        }
    }

    // The live workspaces on any mount of the tree's repository whose root or checkout sits in its
    // old folder, by id.
    async fn read_workspaces_in(
        &self,
        moved: &MovedTree,
    ) -> Result<Vec<WorkspaceId>, MovedTreeReadError> {
        let repo_mount_id = moved.repo_mount_id;
        let old_root = moved.old_root.clone();
        let place = moved.place.clone();
        self.reads
            .read(ReadLength::Short, move |connection| {
                let mut statement = connection.prepare_cached(&SELECT_REPOSITORY_WORKSPACES_SQL)?;
                let rows = statement.query_map(
                    named_params! { "@repo_mount_id": repo_mount_id.text().as_str() },
                    |row| {
                        Ok((
                            text_column(row, 0, |text| WorkspaceId::new(&text))?,
                            row.get::<_, Option<String>>(1)?,
                            row.get::<_, Option<String>>(2)?,
                        ))
                    },
                )?;
                let is_in_tree = |folder: Option<&String>| {
                    folder.is_some_and(|folder| match place.as_ref() {
                        Some(Place::Wsl(_)) => {
                            crate::trust_envelope::linux_suffix(folder, &old_root.to_string_lossy())
                                .is_some()
                        }
                        _ => is_contained_within(Path::new(folder), &old_root),
                    })
                };
                let mut workspaces = Vec::new();
                for row in rows {
                    let (workspace_id, root, checkout) = row?;
                    if is_in_tree(root.as_ref()) || is_in_tree(checkout.as_ref()) {
                        workspaces.push(workspace_id);
                    }
                }
                Ok(workspaces)
            })
            .await
    }

    // Carries each run's folders into the new folder, then tells the projects list of the
    // sessions whose run moved.
    async fn move_runs(&self, moved: &MovedTree, runs: Vec<LiveTreeRun>) {
        let rebase = |path: &str| {
            rebased_path(
                moved.place.as_ref(),
                Path::new(path),
                &moved.old_root,
                &moved.new_root,
            )
        };
        let mut statements = Vec::with_capacity(runs.len());
        let mut sessions = Vec::with_capacity(runs.len());
        for run in runs {
            let (Some(execution_root), Some(checkout_root)) =
                (rebase(&run.execution_root), rebase(&run.checkout_root))
            else {
                continue;
            };
            statements.push(WriteStatement {
                sql: Cow::Borrowed(MOVE_RUN_SQL),
                bindings: StatementBindings::Named(vec![
                    text_binding("@run_id", &run.run_id),
                    text_binding("@execution_root", &execution_root),
                    text_binding("@checkout_root", &checkout_root),
                    text_binding("@read_execution_root", &run.execution_root),
                    text_binding("@read_checkout_root", &run.checkout_root),
                ]),
                // A run that ended meanwhile is passed over.
                expected_row_count: None,
            });
            sessions.push(run.session_id);
        }
        if statements.is_empty() {
            return;
        }
        match self.writer.write(statements).await {
            Ok(results) => {
                let moved_sessions: Vec<SessionId> = results
                    .iter()
                    .zip(sessions)
                    .filter(|(result, _)| result.row_count > 0)
                    .map(|(_, session_id)| session_id)
                    .collect();
                self.list_feed.refresh_sessions(&moved_sessions);
            }
            Err(error) => tracing::warn!(
                worktree_id = %moved.worktree_id,
                error = &error as &(dyn Error + 'static),
                "the folders of a moved worktree's runs could not follow it"
            ),
        }
    }
}

// The row's write: the tree's row moved, then its runs read.
fn tree_move_statements(
    moved: &MovedTree,
    owner: &RegisteredWorktree,
    next: &TreeRegistration,
) -> Vec<WriteStatement> {
    let worktree_id = text_binding("@worktree_id", moved.worktree_id.text().as_str());
    let statement = |sql: Cow<'static, str>, bindings, expected_row_count| WriteStatement {
        sql,
        bindings: StatementBindings::Named(bindings),
        expected_row_count,
    };
    vec![
        statement(
            Cow::Borrowed(MOVE_TREE_SQL.as_str()),
            vec![
                worktree_id.clone(),
                text_binding("@mount", moved.repo_mount_id.text().as_str()),
                (Cow::Borrowed("@place"), place_value(moved.place.as_ref())),
                text_binding("@common", &owner.common.to_string_lossy()),
                text_binding("@registration", &owner.registration.text()),
                text_binding("@next", &next.text()),
                text_binding("@old_root", &moved.old_root.to_string_lossy()),
                text_binding("@new_root", &moved.new_root.to_string_lossy()),
                text_binding("@now", WireInstant::now().as_str()),
            ],
            Some(1),
        ),
        statement(
            Cow::Borrowed(SELECT_LIVE_TREE_RUNS_SQL),
            vec![worktree_id],
            None,
        ),
    ]
}

// The registration only while its row and mount still stand at the original place.
fn read_registration_at(
    connection: &Connection,
    moved: &MovedTree,
) -> Result<Option<RegisteredWorktree>, MovedTreeReadError> {
    Ok(connection
        .prepare_cached(&SELECT_TREE_AT_SQL)?
        .query_row(
            named_params! {
                "@worktree_id": moved.worktree_id.text().as_str(),
                "@mount": moved.repo_mount_id.text().as_str(),
                "@place": place_value(moved.place.as_ref()),
                "@old_root": moved.old_root.to_string_lossy().as_ref(),
            },
            |row| {
                Ok(RegisteredWorktree {
                    common: PathBuf::from(row.get::<_, String>(0)?),
                    registration: text_column(row, 1, TreeRegistration::parse)?,
                })
            },
        )
        .optional()?)
}

fn read_live_tree_runs(rows: &[Vec<Value>]) -> rusqlite::Result<Vec<LiveTreeRun>> {
    rows.iter()
        .map(|row| {
            Ok(LiveTreeRun {
                run_id: returned_text(row, 0)?.to_owned(),
                session_id: returned_parsed(row, 1, SessionId::new)?,
                execution_root: returned_text(row, 2)?.to_owned(),
                checkout_root: returned_text(row, 3)?.to_owned(),
            })
        })
        .collect()
}
