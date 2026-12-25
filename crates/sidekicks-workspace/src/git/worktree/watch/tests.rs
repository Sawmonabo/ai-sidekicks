use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use notify::event::{DataChange, ModifyKind};
use notify::{Event, EventHandler, EventKind, NullWatcher};
use rstest::rstest;
use rusqlite::params;
use sidekicks_contracts::repo::git_reads::{WorkingTreeChange, WorkingTreeChangeMode};
use sidekicks_contracts::repo::mount::{ExecutionMode, RepoMountId, VcsType, WorkspaceState};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_platforms::WallClockTimer;
use sidekicks_std::scheduler::Scheduler;
use sidekicks_store::database::connection::read_pool::DatabaseReadPool;
use sidekicks_store::database::schema::session_directory::insert_session_row;
use sidekicks_store::database::writer::test_file::{TestDatabase, test_session_id};
use sidekicks_store::events::log_service::test_fixture::open_log;
use tempfile::TempDir;
use tokio::sync::mpsc;
use tokio::sync::mpsc::error::TryRecvError;
use tokio::time::timeout;

use super::{
    ReadWatchCeiling, WatchTarget, WorkingFolderWatcher, WorkingFolderWatcherDeps,
    WorkingTreeChangeListener, no_ceiling,
};
use crate::file_watch::ChangeFeed;
use crate::folder::canonical_path::canonical_folder_path;
use crate::git::process::test_repository::{commit_empty, git_in, make_test_repository};
use crate::git::process::{GitRunner, test_git_runner};
use crate::git::worktree::event_emitter::WorktreeEventEmitter;
use crate::git::worktree::occupancy::MountOccupancyReader;
use crate::git::worktree::schema::schema_parts;
use crate::test_rows::{PARENT_ROWS_AT, project_and_mount_rows};

/// How long a wait runs before it fails naming what never came: short of nextest's two-minute
/// kill, so a hang names itself, and no passing test comes near it.
const WAIT: Duration = Duration::from_secs(110);

// Long enough for a change that would wrongly be sent to arrive.
const QUIET: Duration = Duration::from_millis(500);

const READ_STATEMENT_CAPACITY: usize = 16;

/// The feeds a folder's watches were started with, through which a test tells changes.
#[derive(Clone, Default)]
pub(super) struct FolderFeeds {
    /// The tree watch's feed.
    pub(super) tree: Option<ChangeFeed>,
    /// The git-folder watch's feed.
    pub(super) git_folder: Option<ChangeFeed>,
}

struct Fixture {
    database: TestDatabase,
    scratch: TempDir,
    git: GitRunner,
    mount: RepoMountId,
    watcher: WorkingFolderWatcher<NullWatcher>,
}

impl Fixture {
    async fn new(read_watch_ceiling: ReadWatchCeiling, slow_tick_interval: Duration) -> Self {
        let database = TestDatabase::new(schema_parts());
        let log = open_log(&database, None).await;
        let reads = Arc::new(DatabaseReadPool::new(
            database.path(),
            READ_STATEMENT_CAPACITY,
        ));
        let git = test_git_runner();
        let mount_id = mint_uuid_v7().to_string();
        let connection = database.reader();
        for row in project_and_mount_rows(&mount_id, None) {
            connection
                .execute_batch(&row)
                .expect("the project and its mount are stored");
        }
        let watcher = WorkingFolderWatcher::new(WorkingFolderWatcherDeps {
            git: git.clone(),
            reads: Arc::clone(&reads),
            occupancy: MountOccupancyReader::new(reads),
            writer: Arc::clone(&log.writer),
            events: Arc::new(WorktreeEventEmitter::new(Arc::clone(&log.service))),
            scheduler: Arc::new(Scheduler::start(
                Arc::new(WallClockTimer::new().expect("the wall-clock timer is made")),
                None,
                tokio::sync::watch::channel(0).1,
            )),
            read_watch_ceiling,
            slow_tick_interval,
        });
        Self {
            database,
            scratch: tempfile::tempdir().expect("a scratch folder"),
            git,
            mount: RepoMountId::new(&mount_id).expect("a minted id is a mount id"),
            watcher,
        }
    }

    // A repository on `main` whose second commit holds `src/lib.rs` and a `.gitignore` of `build/`.
    async fn repository(&self, name: &str) -> PathBuf {
        let folder = make_test_repository(&self.git, self.scratch.path(), name).await;
        std::fs::create_dir_all(folder.join("src")).expect("the folders are made");
        std::fs::write(folder.join("src").join("lib.rs"), "fn main() {}\n").expect("written");
        std::fs::write(folder.join(".gitignore"), "build/\n").expect("written");
        git_in(&self.git, &folder, &["add", "."]).await;
        commit_empty(&self.git, &folder, "first").await;
        folder
    }

    // A session on `branch` standing in `folder`, or in none.
    fn session(&self, folder: Option<&Path>, branch: &str) -> SessionId {
        let session_id = test_session_id();
        let connection = self.database.reader();
        insert_session_row(&connection, session_id.text().as_str(), None, None);
        connection
            .execute(
                "UPDATE sessions SET branch = ?1 WHERE id = ?2",
                params![branch, session_id.text().as_str()],
            )
            .expect("the branch is recorded");
        if let Some(folder) = folder {
            self.stand_in(&session_id, folder);
        }
        session_id
    }

    fn stand_in(&self, session_id: &SessionId, folder: &Path) {
        self.database
            .reader()
            .execute(
                "INSERT INTO workspaces (id, session_id, repo_mount_id, execution_mode, fs_root, \
                 state, created_at, updated_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?7)",
                params![
                    mint_uuid_v7().to_string(),
                    session_id.text().as_str(),
                    self.mount.to_string(),
                    <&'static str>::from(ExecutionMode::ProvisionedWorktree),
                    folder.to_string_lossy(),
                    <&'static str>::from(WorkspaceState::Ready),
                    PARENT_ROWS_AT,
                ],
            )
            .expect("the workspace is stored");
    }

    fn target(&self, folder: &Path) -> WatchTarget {
        WatchTarget {
            vcs_type: VcsType::Git,
            folder: folder.to_path_buf(),
            repo_mount_id: self.mount,
            place: None,
        }
    }

    async fn feeds(&self, folder: &Path) -> FolderFeeds {
        let key = canonical_folder_path(folder)
            .await
            .expect("the folder resolves");
        self.watcher
            .shared
            .lock_state()
            .folders
            .get(&key)
            .and_then(|root| root.mounts.get(&self.mount))
            .map(|entry| entry.feeds.clone())
            .expect("the folder is watched")
    }

    fn watched_folder_count(&self) -> usize {
        self.watcher.shared.lock_state().folders.len()
    }

    fn tree_watch_starts(&self) -> u64 {
        self.watcher.shared.lock_state().tree_watch_starts
    }

    // Waits until `count` more slow ticks ended their pass than had when it was called.
    async fn pass_slow_ticks(&self, count: u64) {
        let mut ended = self
            .watcher
            .shared
            .lock_state()
            .slow_ticks_ended
            .subscribe();
        let target = *ended.borrow_and_update() + count;
        timeout(WAIT, ended.wait_for(|ended| *ended >= target))
            .await
            .unwrap_or_else(|_elapsed| panic!("waited {WAIT:?} for {count} slow ticks to end"))
            .expect("the ticks' count lives with the watcher");
    }
}

// Kills a watch per hold, and a release that ignores the count or never ends the watch.
#[tokio::test]
async fn holds_on_one_folder_share_one_watch_until_the_last_release() {
    let fixture = Fixture::new(no_ceiling, Duration::from_secs(180)).await;
    let folder = fixture.repository("one").await;
    let target = fixture.target(&folder);

    let first = fixture
        .watcher
        .hold(&target)
        .await
        .expect("the folder is held");
    let second = fixture
        .watcher
        .hold(&target)
        .await
        .expect("the folder is held");
    assert_eq!(fixture.tree_watch_starts(), 1);
    drop(first);
    assert_eq!(
        fixture.watched_folder_count(),
        1,
        "one hold keeps the watch"
    );
    drop(second);
    assert_eq!(
        fixture.watched_folder_count(),
        0,
        "the last release ends it"
    );

    let _third = fixture
        .watcher
        .hold(&target)
        .await
        .expect("the folder is held");
    assert_eq!(
        fixture.tree_watch_starts(),
        2,
        "a later hold starts a new watch"
    );
}

// Kills the ignored paths left out of the filter, and one change sent per notice.
#[tokio::test]
async fn a_burst_raises_once_and_an_ignored_write_raises_nothing() {
    let fixture = Fixture::new(no_ceiling, Duration::from_secs(180)).await;
    let folder = fixture.repository("one").await;
    std::fs::create_dir_all(folder.join("build")).expect("the build folder is made");
    std::fs::write(folder.join("build").join("out.o"), "object").expect("written");
    let session_id = fixture.session(Some(&folder), "main");
    let (on_change, mut changes) = listener();
    let _subscription = fixture
        .watcher
        .subscribe(&session_id, on_change)
        .await
        .expect("the session is subscribed");
    let root = canonical_folder_path(&folder)
        .await
        .expect("the folder resolves");
    let mut tree = fixture
        .feeds(&folder)
        .await
        .tree
        .expect("the tree is watched");

    tree.handle_event(Ok(written([root.join("build").join("out.o")])));
    assert_quiet(&mut changes).await;

    // More paths than one notice carries, so the burst reaches the folder as two notices.
    for index in 0..300 {
        tree.handle_event(Ok(written([root.join("src").join(format!("f{index}.rs"))])));
    }
    let change = next_change(&mut changes).await;
    assert_eq!(change.session_id, session_id);
    assert_eq!(change.mode, WorkingTreeChangeMode::Watch);
    assert_quiet(&mut changes).await;
}

// The tree keeps two folders, its root and `src`, and its git folder four more, itself, `refs`,
// `refs/heads` and `refs/tags`: six. Kills the count ignored or compared with `>=`, the ref folders
// left out of it, a first tick that raises, and a reading that leaves the modified time out.
#[rstest]
#[case::fits(ceiling_of_six, WorkingTreeChangeMode::Watch)]
#[case::over(ceiling_of_five, WorkingTreeChangeMode::SlowTick)]
#[tokio::test]
async fn a_folder_past_the_watch_limit_is_checked_on_the_slow_tick(
    #[case] ceiling: ReadWatchCeiling,
    #[case] expected: WorkingTreeChangeMode,
) {
    let fixture = Fixture::new(ceiling, Duration::from_millis(100)).await;
    let folder = fixture.repository("one").await;
    let untracked = folder.join("src").join("new.rs");
    std::fs::write(&untracked, "aaaa").expect("written");
    let session_id = fixture.session(Some(&folder), "main");
    let (on_change, mut changes) = listener();
    let _subscription = fixture
        .watcher
        .subscribe(&session_id, on_change)
        .await
        .expect("subscribed");

    fixture
        .watcher
        .raise_staleness(&session_id)
        .await
        .expect("raised");
    assert_eq!(next_change(&mut changes).await.mode, expected);
    if expected == WorkingTreeChangeMode::Watch {
        return;
    }

    // Three more ticks end, so at least two compare the unchanged folder with the baseline; a
    // change a tick raised goes out before the next tick is taken.
    fixture.pass_slow_ticks(3).await;
    assert!(
        matches!(changes.try_recv(), Err(TryRecvError::Empty)),
        "no change is sent over an unchanged folder"
    );
    // The same length, so only the modified time moves.
    std::fs::write(&untracked, "bbbb").expect("written");
    assert_eq!(
        next_change(&mut changes).await.mode,
        WorkingTreeChangeMode::SlowTick
    );
}

fn listener() -> (
    WorkingTreeChangeListener,
    mpsc::UnboundedReceiver<WorkingTreeChange>,
) {
    let (sender, changes) = mpsc::unbounded_channel();
    let listener: WorkingTreeChangeListener = Arc::new(move |change| {
        sender.send(change).expect("the test reads every change");
    });
    (listener, changes)
}

async fn next_change(
    changes: &mut mpsc::UnboundedReceiver<WorkingTreeChange>,
) -> WorkingTreeChange {
    timeout(WAIT, changes.recv())
        .await
        .unwrap_or_else(|_elapsed| panic!("waited {WAIT:?} for a change that never came"))
        .expect("the listener is held")
}

async fn assert_quiet(changes: &mut mpsc::UnboundedReceiver<WorkingTreeChange>) {
    assert!(
        timeout(QUIET, changes.recv()).await.is_err(),
        "no change is sent"
    );
}

fn written(paths: impl IntoIterator<Item = PathBuf>) -> Event {
    paths.into_iter().fold(
        Event::new(EventKind::Modify(ModifyKind::Data(DataChange::Content))),
        Event::add_path,
    )
}

#[expect(
    clippy::unnecessary_wraps,
    reason = "it stands in for the machine's ceiling read, which can fail"
)]
fn ceiling_of_six() -> io::Result<Option<u64>> {
    Ok(Some(6))
}

#[expect(
    clippy::unnecessary_wraps,
    reason = "it stands in for the machine's ceiling read, which can fail"
)]
fn ceiling_of_five() -> io::Result<Option<u64>> {
    Ok(Some(5))
}
