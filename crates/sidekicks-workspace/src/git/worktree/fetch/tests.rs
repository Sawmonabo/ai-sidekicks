use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use rusqlite::params;
use sidekicks_contracts::repo::mount::RepoMountId;
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_platforms::WallClockTimer;
use sidekicks_std::file::real_location::resolve_real_path;
use sidekicks_std::scheduler::Scheduler;
use sidekicks_store::database::connection::read_pool::DatabaseReadPool;
use sidekicks_store::database::writer::test_file::TestDatabase;
use sidekicks_store::events::log_service::test_fixture::open_log;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpListener;
use tokio::time::timeout;

use super::{BackgroundFetch, BackgroundFetchDeps, FetchCounts};
use crate::git::process::environment::find_git_executable;
use crate::git::process::test_repository::{git_in, make_test_repository};
use crate::git::process::{GitRunner, test_git_runner_with_environment};
use crate::git::worktree::schema::schema_parts;
use crate::row_guards::COMMON_DIR_METADATA_PATH;
use crate::service::WORKSPACE_SERVICE_STATEMENT_CAPACITY;
use crate::test_rows::project_and_mount_rows;

const WAIT: Duration = Duration::from_secs(30);

struct Fixture {
    database: TestDatabase,
    git: GitRunner,
    mount: RepoMountId,
    repository: PathBuf,
    fetch: BackgroundFetch,
}

impl Fixture {
    // A mount whose checkout is a repository on `main` with one commit and no remote.
    async fn with_git(git: GitRunner, scratch: &Path) -> Self {
        let database = TestDatabase::new(schema_parts());
        let log = open_log(&database, None).await;
        let repository = make_test_repository(&git, scratch, "repository").await;
        let repository = resolve_real_path(&repository)
            .await
            .expect("the test repository resolves");
        let mount_id = mint_uuid_v7().to_string();
        let connection = database.reader();
        for row in project_and_mount_rows(&mount_id, None) {
            connection
                .execute_batch(&row)
                .expect("the project and its mount are stored");
        }
        connection
            .execute(
                "UPDATE repo_mounts
                    SET canonical_root = ?1, metadata = json_set(metadata, ?2, ?3)
                  WHERE id = ?4",
                params![
                    repository.to_str().expect("the checkout path is text"),
                    COMMON_DIR_METADATA_PATH,
                    repository
                        .join(".git")
                        .to_str()
                        .expect("the Git path is text"),
                    mount_id,
                ],
            )
            .expect("the mount points at the repository");
        let fetch = BackgroundFetch::new(BackgroundFetchDeps {
            git: git.clone(),
            reads: Arc::new(DatabaseReadPool::new(
                database.path(),
                WORKSPACE_SERVICE_STATEMENT_CAPACITY,
            )),
            writer: Arc::clone(&log.writer),
            scheduler: Arc::new(Scheduler::start(
                Arc::new(WallClockTimer::new().expect("the wall-clock timer is made")),
                None,
                tokio::sync::watch::channel(0).1,
            )),
        });
        Self {
            database,
            git,
            mount: RepoMountId::new(&mount_id).expect("a minted id is a mount id"),
            repository,
            fetch,
        }
    }

    // The mount's last success and last failure.
    fn recorded(&self) -> (Option<String>, Option<String>) {
        self.database
            .reader()
            .query_row(
                "SELECT fetched_at, fetch_failed_at FROM repo_mounts WHERE id = ?1",
                [self.mount.to_string()],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("the mount's row reads")
    }

    // Waits until `reached` holds for the fetch's counts.
    async fn wait_for(&self, reached: impl FnMut(&FetchCounts) -> bool) {
        timeout(WAIT, self.fetch.counts().wait_for(reached))
            .await
            .expect("the fetch reaches the count in time")
            .expect("the fetch is alive");
    }
}

// Kills the empty `GIT_ASKPASS` left out, which lets git run `SSH_ASKPASS` for a remote that asks
// for a password on every fetch.
#[tokio::test]
async fn a_fetch_asked_for_a_password_runs_no_askpass_program_and_records_its_failure() {
    let scratch = tempfile::tempdir().expect("a scratch folder");
    let trace = scratch.path().join("trace.json");
    let empty_config = scratch.path().join("empty.gitconfig");
    std::fs::write(&empty_config, "").expect("an empty config is written");
    let git_program = find_git_executable(&std::env::vars().collect::<Vec<_>>())
        .expect("the tests run where git is");
    let as_text = |path: &Path| path.to_str().expect("a scratch path is text").to_owned();
    let (trace_text, config_text, askpass_text) = (
        as_text(&trace),
        as_text(&empty_config),
        as_text(&git_program),
    );
    // The person's own credential helpers stay out of it; an askpass run shows in git's trace.
    let git = test_git_runner_with_environment(&[
        ("GIT_CONFIG_NOSYSTEM", "1"),
        ("GIT_CONFIG_GLOBAL", &config_text),
        ("SSH_ASKPASS", &askpass_text),
        ("GIT_TRACE2_EVENT", &trace_text),
    ]);
    let fixture = Fixture::with_git(git, scratch.path()).await;
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("a local listener binds");
    let address = listener.local_addr().expect("the listener's address reads");
    let challenged = Arc::new(AtomicBool::new(false));
    let answered = Arc::clone(&challenged);
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let mut request = [0_u8; 4096];
            if matches!(stream.read(&mut request).await, Ok(1..))
                && stream
                    .write_all(
                        b"HTTP/1.1 401 Unauthorized\r\nWWW-Authenticate: Basic realm=\"test\"\r\n\
                          Content-Length: 0\r\nConnection: close\r\n\r\n",
                    )
                    .await
                    .is_ok()
            {
                answered.store(true, Ordering::Release);
            }
        }
    });
    git_in(
        &fixture.git,
        &fixture.repository,
        &[
            "remote",
            "add",
            "origin",
            &format!("http://{address}/repository.git"),
        ],
    )
    .await;

    let _hold = fixture.fetch.keep_fresh(fixture.mount);
    fixture.wait_for(|counts| counts.ended == 1).await;

    let (fetched_at, failed_at) = fixture.recorded();
    assert_eq!(fetched_at, None);
    assert!(
        challenged.load(Ordering::Acquire) && failed_at.is_some(),
        "the remote asked for credentials and the failed fetch was recorded"
    );
    let trace = std::fs::read_to_string(&trace).expect("git's trace reads");
    assert!(
        !trace
            .lines()
            .any(|event| (event.contains(r#""event":"start""#)
                || event.contains(r#""event":"child_start""#))
                && event.contains("Username for")),
        "no askpass program was run"
    );
}
