//! What several of the integration tests' behaviors share: the daemon's own program, the spawner
//! its modes start on, and its service run on a home of the test's.

use std::path::{Path, PathBuf};
use std::process::{Output, Stdio};
use std::time::Duration;

use sidekicks_contracts::daemon::lifecycle::DAEMON_READY_LINE;
use sidekicks_platforms::{
    DaemonInstance, DaemonRunFolder, ISOLATED_SERVICE_MODE, PathRules, Spawner,
    create_new_private_folder, short_socket_folder,
};
use tokio::io::{AsyncBufReadExt as _, BufReader};
use tokio::process::Child;
use tokio::runtime::Handle;
use tokio::task::JoinHandle;

/// The path of the daemon's own program, whose modes the tests run.
pub(crate) const DAEMON_PROGRAM: &str = env!("CARGO_BIN_EXE_sidekicks-daemon");

/// The longest a service the tests run may take to start or to end.
pub(crate) const SERVICE_RUN_BOUND: Duration = Duration::from_secs(60);

/// A temporary service home with a private endpoint.
pub(crate) struct ServiceHome {
    instance: DaemonInstance,
    _root: tempfile::TempDir,
}

impl ServiceHome {
    /// Makes a private home under a temporary path short enough for the daemon's sockets.
    pub(crate) fn new() -> Self {
        let root = short_socket_folder().expect("a short temporary folder is made");
        let home = root.path().join("home");
        create_new_private_folder(&home).expect("the private home is made");
        let instance = DaemonInstance::isolated(&home).expect("the service home is private");
        Self {
            instance,
            _root: root,
        }
    }

    /// The canonical home the service uses.
    pub(crate) fn path(&self) -> &Path {
        self.instance
            .isolated_home()
            .expect("the service has a home")
    }

    /// The service's local socket, token and status file.
    pub(crate) fn run_folder(&self) -> DaemonRunFolder {
        self.instance
            .run_folder()
            .expect("the service run folder resolves")
    }
}

/// The daemon's own program, as the path a mode's start takes.
pub(crate) fn daemon_program() -> PathBuf {
    PathBuf::from(DAEMON_PROGRAM)
}

/// A spawner on the test's runtime. Panics when its thread does not start.
pub(crate) fn spawner() -> Spawner {
    Spawner::new(Handle::current()).expect("the spawner thread starts")
}

/// Starts the daemon's program as the service on `home`, its data and run folders there, apart
/// from the account: it runs no login shell and keeps its secrets in the plain items file there,
/// never the account's keychain. Its standard output and standard error are piped; the process is
/// killed when the child is dropped. Panics when the program does not start.
fn start_service(home: &ServiceHome) -> Child {
    tokio::process::Command::new(DAEMON_PROGRAM)
        .arg(ISOLATED_SERVICE_MODE)
        .arg(home.path())
        .env(PathRules::NATIVE.home_environment_name(), home.path())
        .env_remove("XDG_RUNTIME_DIR")
        // zsh reads its startup files from the test's home, never the person's own `ZDOTDIR`.
        .env_remove("ZDOTDIR")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .expect("the service's program runs")
}

/// Runs the daemon's program as the service on `home`, as [`start_service`] starts it, and answers
/// how it ended. Panics when it runs past its bound, the process killed.
pub(crate) async fn run_service(home: &ServiceHome) -> Output {
    tokio::time::timeout(SERVICE_RUN_BOUND, start_service(home).wait_with_output())
        .await
        .expect("the service ends within its bound")
        .expect("the service's output reads")
}

/// Starts the service on `home` as [`start_service`] does and waits for its ready line; answers
/// the service with its whole standard error, read to its end on a task of its own so no write of
/// it blocks. Panics when the service ends before it is ready or is not ready within its bound.
pub(crate) async fn start_ready_service(home: &ServiceHome) -> (Child, JoinHandle<String>) {
    let mut service = start_service(home);
    let mut lines = BufReader::new(service.stderr.take().expect("standard error is piped")).lines();
    let mut start_lines = String::new();
    let is_ready = tokio::time::timeout(SERVICE_RUN_BOUND, async {
        while let Some(line) = lines.next_line().await.expect("standard error reads") {
            start_lines.push_str(&line);
            start_lines.push('\n');
            if line.contains(DAEMON_READY_LINE) {
                return true;
            }
        }
        false
    })
    .await
    .expect("the service is ready within its bound");
    assert!(
        is_ready,
        "the service ended before it was ready: {start_lines}"
    );
    let standard_error = tokio::spawn(async move {
        let mut whole = start_lines;
        while let Some(line) = lines.next_line().await.expect("standard error reads") {
            whole.push_str(&line);
            whole.push('\n');
        }
        whole
    });
    (service, standard_error)
}
