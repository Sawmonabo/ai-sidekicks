//! The built CLI and daemon, a private home for an isolated service, and the ending of the
//! service a test starts there.

use std::env::consts::EXE_SUFFIX;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::Duration;

use serde::Deserialize;
use sidekicks_contracts::process_identity::ProcessIdentity;
use sidekicks_platforms::{
    ISOLATED_HOME_OPTION, PathRules, create_new_private_folder, pin_identified_process,
    prepare_windowless_command, short_socket_folder,
};
use tempfile::TempDir;

const STOP_GRACE: Duration = Duration::from_secs(5);

/// A home whose files and local service belong to one test.
pub(crate) struct PrivateFolders {
    home: PathBuf,
    programs: PathBuf,
    temporary: PathBuf,
    _root: TempDir,
}

/// Ends the daemon these folders run, the one `daemon status --json` names, when it drops, so the
/// test leaves no daemon behind on any path.
pub(crate) struct DaemonEnding<'a> {
    folders: &'a PrivateFolders,
}

impl PrivateFolders {
    /// Makes an owner-private home under a short temporary path for the daemon's sockets.
    pub(crate) fn new() -> Self {
        let root = short_socket_folder().expect("a short temporary folder is made");
        let home = root.path().join("h");
        let programs = home.join("bin");
        let temporary = home.join("tmp");
        create_new_private_folder(&home).expect("the private home is made");
        create_new_private_folder(&programs).expect("the private search path is made");
        create_new_private_folder(&temporary).expect("the private temporary folder is made");
        Self {
            home,
            programs,
            temporary,
            _root: root,
        }
    }

    /// This test's private home.
    pub(crate) fn home(&self) -> &Path {
        &self.home
    }

    /// Runs the isolated CLI command and answers how it ended.
    pub(crate) fn run_sidekicks(&self, arguments: &[&str]) -> Output {
        isolated_command(self, &self.home, arguments)
            .output()
            .expect("the program runs")
    }
}

impl<'a> DaemonEnding<'a> {
    /// The ending of whichever daemon `folders` run when it drops.
    pub(crate) fn new(folders: &'a PrivateFolders) -> Self {
        Self { folders }
    }
}

impl Drop for DaemonEnding<'_> {
    fn drop(&mut self) {
        let Some(identity) = read_process_identity(self.folders) else {
            return;
        };
        if let Some(process) =
            pin_identified_process(&identity).expect("the daemon's process reads")
        {
            process.stop(STOP_GRACE).expect("the daemon is stopped");
        }
    }
}

/// The built CLI with an explicit `home`, `arguments` and only the fixture's environment.
pub(crate) fn isolated_command(
    folders: &PrivateFolders,
    home: &Path,
    arguments: &[&str],
) -> Command {
    let mut command = Command::new(cli_program());
    command
        .arg(ISOLATED_HOME_OPTION)
        .arg(home)
        .args(arguments)
        .current_dir(folders.home())
        .env_clear()
        .env(PathRules::NATIVE.home_environment_name(), folders.home())
        .env("PATH", &folders.programs)
        .env("TMPDIR", &folders.temporary)
        .env("TEMP", &folders.temporary)
        .env("TMP", &folders.temporary)
        .env("NO_COLOR", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(system_root) = std::env::var_os("SystemRoot") {
        command.env("SystemRoot", system_root);
    }
    prepare_windowless_command(&mut command);
    command
}

/// The process the daemon these folders run names in `daemon status --json`, or `None` when no
/// status reads.
pub(crate) fn read_process_identity(folders: &PrivateFolders) -> Option<ProcessIdentity> {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct StatusProcess {
        process_identity: ProcessIdentity,
    }

    let status = folders.run_sidekicks(&["daemon", "status", "--json"]);
    serde_json::from_slice::<StatusProcess>(&status.stdout)
        .ok()
        .map(|status| status.process_identity)
}

/// The built CLI executable the test runner names. Panics when the runner omits its path.
pub(crate) fn cli_program() -> PathBuf {
    PathBuf::from(std::env::var_os("CARGO_BIN_EXE_sidekicks").expect("the runner names the CLI"))
}

/// The built daemon executable beside the built CLI. Panics when it is missing.
pub(crate) fn built_daemon_program() -> PathBuf {
    let program = cli_program().with_file_name(format!("sidekicks-daemon{EXE_SUFFIX}"));
    assert!(
        program.is_file(),
        "{} is missing: run `mbx test-cli-daemon` to build both programs",
        program.display()
    );
    program
}

/// `bytes` as text, which the program's output always is.
pub(crate) fn text(bytes: &[u8]) -> &str {
    std::str::from_utf8(bytes).expect("UTF-8")
}

/// `path` as text, which a temporary path always is.
pub(crate) fn path_text(path: &Path) -> &str {
    path.to_str().expect("a temporary path is UTF-8")
}
