//! The one runner for git: the absolute `git` found along the person's search path, argv only and
//! no shell, the login shell's environment cleared of the variables that redirect which repository
//! git reads, a main checkout's own git folder named as its common folder for a call in it, so no
//! planted `commondir` file redirects it, a bound on its output and on its time, and an end that
//! reaches every process it started. A read runs no hook and no file-watch helper program; a write
//! keeps the repository's hooks, except a write of the daemon's own refs, which runs none. A long
//! call whose standard error its caller reads as it goes is started instead of run, and a listing
//! whose whole may pass the output bound is read one entry at a time.

use std::ffi::{OsStr, OsString};
use std::io;
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};
use std::sync::Arc;
use std::time::Duration;

use sidekicks_contracts::daemon::lifecycle::DAEMON_STOP_TERMINAL_DRAIN_MS;
use sidekicks_contracts::place::{Place, WslPlace};
use sidekicks_platforms::wsl::{self, LaunchPolicy};
use sidekicks_platforms::{
    ChildTree, ChildTreeOutputError, LoginEnvironment, NULL_DEVICE_PATH, PathRules, Spawner,
    path_from_program_output, read_child_exit, start_child_tree,
};
use sidekicks_std::child_run::{ChildRunError, run_child_to_end};
use tokio::process::Command;
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

use super::diff::document::Snapshots;
use environment::{GitLaunch, GitLookup, add_checkout_common_folder, git_environment};

mod entries;
pub mod environment;
pub mod hosting;
#[cfg(any(test, feature = "test-support"))]
pub mod test_repository;
pub(crate) mod transport;
pub(crate) mod version;

/// The most one stream of a git call may print, sized for the largest: a `-z` listing of a whole
/// worktree's paths. Passing it fails the call; nothing is cut.
pub const GIT_OUTPUT_MAX_BYTES: usize = 64 * 1024 * 1024;

/// How long one git call may run, but for one run under a bound of its own (`run_within`):
/// `worktree add` writes a whole checkout and a snapshot's staging walks the whole worktree, so a
/// shorter bound would end healthy work on a large repository.
pub(crate) const GIT_COMMAND_TIMEOUT: Duration = Duration::from_secs(120);

/// How long git has to end at the service's stop: the window the stop gives its terminals.
pub(crate) const SHUTDOWN_STOP_GRACE: Duration =
    Duration::from_millis(DAEMON_STOP_TERMINAL_DRAIN_MS);

/// The setting that turns git's file watch off for one call, so neither its built-in daemon nor a
/// helper program the repository names starts for it.
const FILE_WATCH_OFF_SETTING: &str = "core.fsmonitor=false";

/// The setting that switches off the hooks a repository's config declares for the
/// `reference-transaction` event, which `core.hooksPath` does not reach.
const REFERENCE_TRANSACTION_OFF_SETTING: &str = "hook.reference-transaction.enabled=false";

/// The setting that keeps git's built-in file-watch daemon for one call, never a helper program.
const BUILT_IN_FILE_WATCH_SETTING: &str = "core.fsmonitor=true";

/// The line `git version --build-options` prints for a git built with its file-watch daemon.
const BUILT_IN_FILE_WATCH_BUILD_LINE: &[u8] = b"feature: fsmonitor--daemon";

/// The exit code of `git config --get` for a setting that is not set, and of `--get-regexp` when
/// no setting matches.
pub(crate) const CONFIG_UNSET_EXIT_CODE: i32 = 1;

/// git's exit for every fatal error, a folder in no repository among them.
pub const GIT_FATAL_EXIT_CODE: i32 = 128;

/// Why a git call did not answer.
#[derive(Debug, thiserror::Error)]
pub enum GitError {
    /// No git was found along the person's search path.
    #[error("no git was found along the person's search path")]
    NotFound,
    /// git could not be started.
    #[error("git could not be started")]
    Start(#[source] io::Error),
    /// git ran past its time and its whole tree was ended.
    #[error("git did not finish within {timeout:?}")]
    TimedOut {
        /// The bound it passed.
        timeout: Duration,
    },
    /// One of git's output streams passed its bound and its whole tree was ended.
    #[error("git printed more than {bound} bytes")]
    OutputTooLarge {
        /// The bound, in bytes.
        bound: usize,
    },
    /// git's input, output or exit could not be read.
    #[error("git's input, output or exit could not be read")]
    Read(#[source] io::Error),
    /// git exited with a failure, or a signal ended it.
    #[error("{}", describe_exit(*code, signal.as_deref()))]
    Exited {
        /// Its exit code; `None` when a signal ended it.
        code: Option<i32>,
        /// The signal that ended it, where the system reports one; boxed so the error stays small.
        signal: Option<Box<GitSignal>>,
        /// What it printed on its standard output.
        stdout: Vec<u8>,
        /// What it printed on its standard error, read as UTF-8 with any other byte replaced.
        stderr: String,
    },
    /// git printed a path this system cannot name.
    #[error("git printed a path this system cannot name")]
    PathText(#[source] io::Error),
    /// git named no version this code can read.
    #[error("git named no version this code can read")]
    UnreadableVersion,
    /// A call given input or a time bound was asked to start, which takes neither: its caller
    /// reads git as it runs and ends it.
    #[error("a started git takes no input and no time bound")]
    NotStartable,
}

impl From<ChildTreeOutputError> for GitError {
    fn from(error: ChildTreeOutputError) -> Self {
        match error {
            ChildTreeOutputError::TooLarge { bound } => Self::OutputTooLarge { bound },
            ChildTreeOutputError::Io(error) => Self::Read(error),
        }
    }
}

/// The signal that ended a git process, as the system reports it.
#[derive(Debug, serde::Serialize, serde::Deserialize)]
pub struct GitSignal {
    /// The signal's number.
    pub number: i32,
    /// Its name (`SIGKILL`), where the system reports one.
    pub name: Option<String>,
}

// How a failed git ended, as its error reads: its code, else the signal that ended it.
fn describe_exit(code: Option<i32>, signal: Option<&GitSignal>) -> String {
    match (code, signal) {
        (Some(code), _) => format!("git exited with {code}"),
        (
            None,
            Some(GitSignal {
                number,
                name: Some(name),
            }),
        ) => {
            format!("git ended by signal {number} ({name})")
        }
        (None, Some(GitSignal { number, name: None })) => format!("git ended by signal {number}"),
        (None, None) => "git exited with no code".to_owned(),
    }
}

impl GitError {
    /// The exit code of a git that ran to a failed exit; `None` for every other failure.
    pub(crate) fn exit_code(&self) -> Option<i32> {
        match self {
            Self::Exited { code, .. } => *code,
            Self::NotFound
            | Self::Start(_)
            | Self::TimedOut { .. }
            | Self::OutputTooLarge { .. }
            | Self::Read(_)
            | Self::PathText(_)
            | Self::UnreadableVersion
            | Self::NotStartable => None,
        }
    }
}

/// What a git call that exited 0 printed: its standard output, and the warnings it may still
/// have printed on its standard error.
#[derive(Debug)]
pub struct GitOutput {
    /// Its standard output, bytes as printed, since a `-z` listing's paths are bytes.
    pub stdout: Vec<u8>,
    /// Its standard error, read as UTF-8 with any other byte replaced.
    pub stderr: String,
}

/// Whether a call runs the repository's hooks.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
enum GitHooks {
    /// No hook runs: `core.hooksPath` names the system's null device. A read runs so, and may
    /// still write a scratch index, loose objects no ref names, worktree records, the ref locks
    /// of a transaction it prepares and aborts, or a worktree's index.
    Off,
    /// The repository's hooks run as they do for the person: a write of a commit or a ref.
    Repository,
    /// No hook runs for a write of the daemon's own refs under `refs/sidekicks/`: `core.hooksPath`
    /// names the null device and the `reference-transaction` event is switched off, which git
    /// before 2.55 reads only for a hook its config names `reference-transaction`, so there a hook
    /// another name declares in config for that event still runs.
    PrivateRefs,
}

/// What a call does with the repository's file watch (`core.fsmonitor`).
#[derive(Debug, serde::Serialize, serde::Deserialize)]
enum GitFileWatch {
    /// Off for the call, so no file-watch daemon or helper program starts.
    Off,
    /// git's built-in file-watch daemon kept where the repository in `folder` turns it on and the
    /// git program has it, since a read of the live index walks the whole tree without it, and
    /// off otherwise, a helper program the repository names included.
    BuiltInKept {
        /// The folder the call runs in.
        folder: PathBuf,
    },
    /// As the repository sets it.
    Repository,
}

/// One git call: its whole argument list, `-C <folder>` included, what it adds to git's
/// environment and gives git on its standard input, and any bound on its time below the runner's.
#[derive(Debug)]
pub struct GitCall {
    hooks: GitHooks,
    file_watch: GitFileWatch,
    arguments: Vec<OsString>,
    environment: Vec<(OsString, OsString)>,
    input: Option<Vec<u8>>,
    timeout: Option<Duration>,
}

impl GitCall {
    /// A read, run with `arguments`: no hook runs and the file watch is off, though the call may
    /// still write a scratch index, worktree records or ref locks. A read in the background builds
    /// its arguments with [`background_read`], so it never takes the person's index lock.
    pub fn read(arguments: impl IntoIterator<Item = impl Into<OsString>>) -> Self {
        Self::new(GitHooks::Off, GitFileWatch::Off, arguments)
    }

    /// A call that writes a commit or a ref, run with `arguments`, the repository's hooks and file
    /// watch as it sets them.
    pub fn write(arguments: impl IntoIterator<Item = impl Into<OsString>>) -> Self {
        Self::new(GitHooks::Repository, GitFileWatch::Repository, arguments)
    }

    /// A write of the daemon's own refs under `refs/sidekicks/`, run with `arguments`: no hook
    /// runs, so a hook that refuses or logs unknown refs never sees them, and the file watch stays
    /// as the repository sets it.
    pub fn private_ref_write(arguments: impl IntoIterator<Item = impl Into<OsString>>) -> Self {
        Self::new(GitHooks::PrivateRefs, GitFileWatch::Repository, arguments)
    }

    fn new(
        hooks: GitHooks,
        file_watch: GitFileWatch,
        arguments: impl IntoIterator<Item = impl Into<OsString>>,
    ) -> Self {
        Self {
            hooks,
            file_watch,
            arguments: arguments.into_iter().map(Into::into).collect(),
            environment: Vec::new(),
            input: None,
            timeout: None,
        }
    }

    /// The call with `name` set to `value` in git's environment, over the login shell's and the
    /// pinned locale, as a scratch index reaches only the calls that stage into it.
    pub(crate) fn with_environment(
        mut self,
        name: impl Into<OsString>,
        value: impl Into<OsString>,
    ) -> Self {
        self.environment.push((name.into(), value.into()));
        self
    }

    /// The call with `input` written to git's standard input, which is closed after it; a call
    /// given none has no standard input, so `commit-tree -F -` reads an empty message.
    #[must_use]
    pub fn with_input(mut self, input: Vec<u8>) -> Self {
        self.input = Some(input);
        self
    }

    /// The call held to `timeout` where that is shorter than the bound it runs under, the runner's
    /// or the one `run_within` gives, for a quick answer a person waits on, which a hung network
    /// folder would otherwise hold for that whole bound; `None` keeps the bound it runs under.
    pub(crate) fn with_timeout(mut self, timeout: Option<Duration>) -> Self {
        self.timeout = timeout;
        self
    }

    /// A read of the live index in `folder`, run with `arguments` there and no optional lock: no
    /// hook runs, and git's built-in file-watch daemon is kept where the repository turns it on
    /// and the git program has it, since the read walks the whole tree without it; any other file
    /// watch, a helper program the repository names included, is off. It costs one more git call
    /// for the repository's setting each time, and one for the program's build once a runner.
    pub fn live_index_read(folder: &Path, arguments: &[&str]) -> Self {
        Self::new(
            GitHooks::Off,
            GitFileWatch::BuiltInKept {
                folder: folder.to_path_buf(),
            },
            background_read(folder, arguments),
        )
    }
}

// A call ready to start: its whole argument list, settings first, what it adds to git's
// environment and what it writes to git's standard input.
struct PreparedCall {
    arguments: Vec<OsString>,
    environment: Vec<(OsString, OsString)>,
    input: Option<Vec<u8>>,
}

impl PreparedCall {
    // A call of `arguments` alone.
    fn of(arguments: Vec<OsString>) -> Self {
        Self {
            arguments,
            environment: Vec::new(),
            input: None,
        }
    }
}

/// The bounds every call of one runner keeps.
#[derive(Clone, Copy, Debug)]
pub struct GitLimits {
    /// How long a call may run before its whole tree is ended.
    pub(crate) timeout: Duration,
    /// How many bytes one output stream may hold.
    pub(crate) output_bytes: usize,
}

impl GitLimits {
    /// The daemon's bounds: `GIT_COMMAND_TIMEOUT` and [`GIT_OUTPUT_MAX_BYTES`].
    pub const DAEMON: Self = Self {
        timeout: GIT_COMMAND_TIMEOUT,
        output_bytes: GIT_OUTPUT_MAX_BYTES,
    };
}

/// Runs Git in the current login environment. Clones share its executable lookup and build
/// record until the daemon publishes a new capture.
#[derive(Clone)]
pub struct GitRunner {
    /// Bounded, nonpersistent context for reads on this service's own disk.
    pub(crate) snapshots: Arc<Snapshots>,
    spawner: Spawner,
    launch_policy: LaunchPolicy,
    login_environment: LoginEnvironment,
    limits: GitLimits,
    lookup: Arc<Mutex<Option<GitLookup>>>,
    // The ends of the trees of calls that failed, run after the failure is answered.
    tree_ends: TaskTracker,
}

impl GitRunner {
    /// Uses the absolute Git command on the login search path, resolved on first use.
    pub fn new(spawner: Spawner, login_environment: LoginEnvironment, limits: GitLimits) -> Self {
        Self {
            spawner,
            snapshots: Arc::default(),
            launch_policy: LaunchPolicy::AllowBoot,
            login_environment,
            limits,
            lookup: Arc::default(),
            tree_ends: TaskTracker::new(),
        }
    }

    /// Restrict every Git operation on this runner to already connected distributions.
    /// Local commands and other clones keep their existing behavior.
    #[must_use]
    pub(crate) fn running_guests_only(mut self) -> Self {
        self.launch_policy = LaunchPolicy::RunningOnly;
        self
    }

    /// Ask the guest for a repository observation under the runner's launch policy.
    /// A background observation fails if the guest has stopped.
    pub(crate) async fn guest_read<T: serde::de::DeserializeOwned>(
        &self,
        place: &WslPlace,
        request: &impl wsl::Operation,
    ) -> io::Result<T> {
        match self.launch_policy {
            LaunchPolicy::AllowBoot => wsl::request(&self.spawner, place, request).await,
            LaunchPolicy::RunningOnly => wsl::request_if_running(&self.spawner, place, request)
                .await?
                .ok_or_else(|| io::ErrorKind::NotConnected.into()),
        }
    }

    /// Waits up to `SHUTDOWN_STOP_GRACE` for the end of every tree a failed call left, since a
    /// git the kernel holds may never be reaped, and logs how many are still ending past it. A call
    /// failing after this still ends its tree on a task of its own, which nothing waits for.
    pub async fn wait_for_tree_ends(&self) {
        self.tree_ends.close();
        if tokio::time::timeout(SHUTDOWN_STOP_GRACE, self.tree_ends.wait())
            .await
            .is_err()
        {
            tracing::warn!(
                trees = self.tree_ends.len(),
                grace = ?SHUTDOWN_STOP_GRACE,
                "git trees of failed calls were still ending when the stop's grace ran out"
            );
        }
    }

    /// The spawner that owns this runner's local processes and distribution channels.
    pub fn spawner(&self) -> &Spawner {
        &self.spawner
    }

    /// Runs Git in the project's place with that place's executable and login environment. Git
    /// starts leading a tree of its own and its whole tree is ended when the call passes its time
    /// or an output stream passes its bound; the output read ends at git's own exit. Fails with
    /// `NotFound` when no git was found, `Start`
    /// when it cannot start, `TimedOut`, `OutputTooLarge`, `Read`, and `Exited` with what git
    /// printed when it exits with a failure; a live index read fails so too when the read of the
    /// repository's setting or of the program's build does.
    pub async fn run(&self, place: Option<&Place>, call: GitCall) -> Result<GitOutput, GitError> {
        self.run_within(place, call, self.limits.timeout).await
    }

    /// Runs `call` as [`run`](Self::run) does, but held to `bound` in place of the runner's own,
    /// which it may pass, for the one long call whose work grows with what it holds; a shorter
    /// bound the call carries still wins. Fails as [`run`](Self::run) does.
    pub(crate) async fn run_within(
        &self,
        place: Option<&Place>,
        call: GitCall,
        bound: Duration,
    ) -> Result<GitOutput, GitError> {
        let timeout = call.timeout.map_or(bound, |timeout| timeout.min(bound));
        if let Some(Place::Wsl(place)) = place {
            return transport::run(self, place, call, timeout).await;
        }
        let executable = self.local_executable().await?;
        let prepared = self.prepare(&executable, call).await?;
        self.run_git(&executable, prepared, timeout).await
    }

    /// Prepares the absolute program and arguments for an approved Git write in a workflow.
    /// The workflow launcher supplies its filtered environment, records and fences the process.
    pub async fn prepare_write(
        &self,
        arguments: Vec<OsString>,
        environment: &mut Vec<(OsString, OsString)>,
    ) -> Result<Vec<OsString>, GitError> {
        let executable = self.local_executable().await?;
        let prepared = self.prepare(&executable, GitCall::write(arguments)).await?;
        *environment = git_environment(std::mem::take(environment), prepared.environment);
        let mut argv = Vec::with_capacity(prepared.arguments.len() + 1);
        argv.push(executable.path.as_os_str().to_owned());
        argv.extend(prepared.arguments);
        Ok(argv)
    }

    /// Starts a local call and hands back its tree, its standard error piped
    /// for the caller to read as git writes it, its standard input and output the null device and
    /// no bound on its time: the caller ends it, and dropping the tree before git exits ends it.
    /// Fails with `NotStartable` for a call given input or a time bound, or if a stop or
    /// a launch error prevents Git from starting.
    pub(crate) async fn start(
        &self,
        call: GitCall,
        cancel: &CancellationToken,
        shutdown: &CancellationToken,
    ) -> Result<ChildTree, GitError> {
        if call.input.is_some() || call.timeout.is_some() {
            return Err(GitError::NotStartable);
        }
        let executable = self.local_executable().await?;
        let prepared = self.prepare(&executable, call).await?;
        self.start_git(
            &executable,
            prepared.arguments,
            prepared.environment,
            Some((cancel.clone(), shutdown.clone())),
            Stdio::null(),
        )
        .await
    }

    /// Whether the git program for a project at `place` was built with its file-watch daemon, so a
    /// daemon can have been started for one of its trees whatever the repository sets today.
    /// Fails as [`run`](Self::run) does.
    pub(crate) async fn has_built_in_file_watch(
        &self,
        place: Option<&Place>,
    ) -> Result<bool, GitError> {
        if let Some(Place::Wsl(_)) = place {
            let options = self
                .run(place, GitCall::read(["version", "--build-options"]))
                .await?;
            return Ok(options
                .stdout
                .split(|byte| *byte == b'\n')
                .any(|line| line.trim_ascii() == BUILT_IN_FILE_WATCH_BUILD_LINE));
        }
        self.read_built_in_file_watch(&self.local_executable().await?)
            .await
    }

    // `call`'s whole argument list with its settings first, its environment, with the common
    // folder of a main checkout it runs in, and its input. Fails with `Start` where the checkout's
    // git folder cannot be read.
    async fn prepare(
        &self,
        executable: &GitLaunch,
        call: GitCall,
    ) -> Result<PreparedCall, GitError> {
        let GitCall {
            hooks,
            file_watch,
            arguments,
            mut environment,
            input,
            timeout: _,
        } = call;
        add_checkout_common_folder(&arguments, &mut environment)
            .await
            .map_err(GitError::Start)?;
        let file_watch_setting = match file_watch {
            GitFileWatch::Off => Some(FILE_WATCH_OFF_SETTING),
            GitFileWatch::Repository => None,
            GitFileWatch::BuiltInKept { folder } => {
                Some(self.live_index_file_watch(executable, &folder).await?)
            }
        };
        let mut settings = call_settings(hooks, file_watch_setting);
        settings.extend(arguments);
        Ok(PreparedCall {
            arguments: settings,
            environment,
            input,
        })
    }

    // The file-watch setting a live index read of the repository in `folder` runs with: the
    // built-in daemon when the repository turns it on, read as git reads a boolean, and the
    // program has it, else off. Set either way, so no helper program named after the read runs.
    async fn live_index_file_watch(
        &self,
        executable: &GitLaunch,
        folder: &Path,
    ) -> Result<&'static str, GitError> {
        // The file watch is left as set, since a setting on this call is what it would read.
        let mut arguments = call_settings(GitHooks::Off, None);
        arguments.extend(in_folder(
            folder,
            &["config", "--type=bool-or-str", "--get", "core.fsmonitor"],
        ));
        let mut read = PreparedCall::of(arguments);
        add_checkout_common_folder(&read.arguments, &mut read.environment)
            .await
            .map_err(GitError::Start)?;
        let is_built_in_on = match self.run_git(executable, read, self.limits.timeout).await {
            Ok(output) => strip_line_end(output.stdout) == b"true",
            Err(GitError::Exited {
                code: Some(CONFIG_UNSET_EXIT_CODE),
                ..
            }) => false,
            Err(failure) => return Err(failure),
        };
        if is_built_in_on && self.read_built_in_file_watch(executable).await? {
            return Ok(BUILT_IN_FILE_WATCH_SETTING);
        }
        Ok(FILE_WATCH_OFF_SETTING)
    }

    // Runs the git at `executable` with `arguments` to its end, held to `timeout` and the runner's
    // output bound. A failure is answered at once and its tree ended after, on a tracked task, so a
    // git the system cannot end at once (one held on a hard network mount) holds no caller.
    async fn run_git(
        &self,
        executable: &GitLaunch,
        call: PreparedCall,
        timeout: Duration,
    ) -> Result<GitOutput, GitError> {
        let PreparedCall {
            arguments,
            environment,
            input,
        } = call;
        let command = Self::git_command(
            &executable.path,
            &executable.login,
            arguments,
            environment,
            input.is_some(),
            Stdio::piped(),
        );
        let ran = run_child_to_end(
            &self.spawner,
            move || Ok(command),
            input,
            timeout,
            self.limits.output_bytes,
            Some(&self.tree_ends),
        )
        .await;
        match ran {
            Ok(output) => {
                let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
                if output.status.success() {
                    return Ok(GitOutput {
                        stdout: output.stdout,
                        stderr,
                    });
                }
                Err(exited_failure(output.status, output.stdout, stderr))
            }
            Err(ChildRunError::Start(error)) => Err(GitError::Start(error)),
            Err(ChildRunError::Output(error)) => Err(error.into()),
            Err(ChildRunError::TimedOut) => Err(GitError::TimedOut { timeout }),
        }
    }

    // Starts the git at `executable` with `arguments` in the login shell's environment from the
    // spawner's thread, leading a tree of its own, its standard error piped and standard input
    // closed. A canceled or abandoned start cannot launch after waiting on the spawner.
    async fn start_git(
        &self,
        executable: &GitLaunch,
        arguments: Vec<OsString>,
        environment: Vec<(OsString, OsString)>,
        stops: Option<(CancellationToken, CancellationToken)>,
        stdout: Stdio,
    ) -> Result<ChildTree, GitError> {
        let command = Self::git_command(
            &executable.path,
            &executable.login,
            arguments,
            environment,
            false,
            stdout,
        );
        let daemon_pid = std::process::id();
        let abandoned = CancellationToken::new();
        let _pending = abandoned.clone().drop_guard();
        self.spawner
            .run(move || {
                if abandoned.is_cancelled()
                    || stops
                        .is_some_and(|(cancel, stop)| cancel.is_cancelled() || stop.is_cancelled())
                {
                    return Err(io::ErrorKind::Interrupted.into());
                }
                start_child_tree(command, daemon_pid)
            })
            .await
            .map_err(GitError::Start)?
            .map_err(GitError::Start)
    }

    // The git at `executable` with `arguments` in the login shell's environment, its standard
    // error piped, its standard input piped when `is_input_written` and its standard output as
    // `stdout` sets it.
    fn git_command(
        executable: &Path,
        login: &[(String, String)],
        arguments: Vec<OsString>,
        environment: Vec<(OsString, OsString)>,
        is_input_written: bool,
        stdout: Stdio,
    ) -> Command {
        let login_environment = login
            .iter()
            .map(|(name, value)| (OsString::from(name), OsString::from(value)));
        let mut command = Command::new(executable);
        command
            .args(arguments)
            .env_clear()
            .envs(git_environment(login_environment, environment))
            .stdin(if is_input_written {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(stdout)
            .stderr(Stdio::piped());
        command
    }
}

/// The absolute git folder of the repository `folder` sits in, the common one a linked worktree
/// shares with every worktree of its repository, held to `timeout` (the runner's bound when
/// `None`). Fails as [`GitRunner::run`] does, with [`GIT_FATAL_EXIT_CODE`] when `folder`
/// is in no repository, and with `PathText` for a path this system cannot name.
pub async fn read_git_common_folder(
    git: &GitRunner,
    place: Option<&Place>,
    folder: &Path,
    timeout: Option<Duration>,
) -> Result<PathBuf, GitError> {
    let output = git
        .run(
            place,
            GitCall::read(background_read(
                folder,
                &["rev-parse", "--path-format=absolute", "--git-common-dir"],
            ))
            .with_timeout(timeout),
        )
        .await?;
    path_from_program_output(strip_line_end(output.stdout)).map_err(GitError::PathText)
}

/// A git call's arguments that run `arguments` in `folder` with no optional lock, so a read in the
/// background never rewrites the person's index.
pub fn background_read(folder: &Path, arguments: &[&str]) -> Vec<OsString> {
    let mut call = vec![OsString::from("--no-optional-locks")];
    call.extend(in_folder(folder, arguments));
    call
}

/// A git call's arguments that run `arguments` in `folder`: `-C <folder>` and then them.
pub fn in_folder(folder: &Path, arguments: &[&str]) -> Vec<OsString> {
    [OsStr::new("-C"), folder.as_os_str()]
        .into_iter()
        .chain(arguments.iter().map(OsStr::new))
        .map(OsStr::to_owned)
        .collect()
}

/// The person's git with the daemon's bounds, for tests
/// that run git in a temporary repository.
#[cfg(any(test, feature = "test-support"))]
pub fn test_git_runner() -> GitRunner {
    test_git_runner_with_environment(&[])
}

/// [`test_git_runner`] with `extra` set over the test's environment in every call git makes, as a
/// login shell's variable reaches it.
#[cfg(any(test, feature = "test-support"))]
pub(crate) fn test_git_runner_with_environment(extra: &[(&str, &str)]) -> GitRunner {
    let mut environment: Vec<(String, String)> = std::env::vars()
        .filter(|(name, _)| extra.iter().all(|(extra_name, _)| name != extra_name))
        .collect();
    environment.extend(
        extra
            .iter()
            .map(|(name, value)| ((*name).to_owned(), (*value).to_owned())),
    );
    GitRunner::new(
        sidekicks_platforms::Spawner::new(tokio::runtime::Handle::current())
            .expect("the spawner thread starts"),
        LoginEnvironment::fixed(environment),
        GitLimits::DAEMON,
    )
}

/// Writes a symbolic link at `link` in `folder`, pointing at `target`, through git's checkout
/// of a link from a new scratch repository at `scratch`'s index, so no system call is named.
#[cfg(any(test, feature = "test-support"))]
pub async fn write_link(git: &GitRunner, scratch: &Path, folder: &Path, link: &str, target: &str) {
    git.run(
        None,
        GitCall::read([OsString::from("init"), scratch.to_path_buf().into()]),
    )
    .await
    .expect("the scratch repository is made");
    let target = git
        .run(
            None,
            GitCall::read(in_folder(scratch, &["hash-object", "-w", "--stdin"]))
                .with_input(target.as_bytes().to_vec()),
        )
        .await
        .expect("the link's target is written");
    let target = String::from_utf8(strip_line_end(target.stdout)).expect("an id is ASCII");
    let cache_entry = format!("120000,{target},{link}");
    git.run(
        None,
        GitCall::read(in_folder(
            scratch,
            &["update-index", "--add", "--cacheinfo", &cache_entry],
        )),
    )
    .await
    .expect("the link is staged");
    let mut checkout = vec![
        OsString::from("-c"),
        "core.symlinks=true".into(),
        "--git-dir".into(),
        scratch.join(crate::git::GIT_ENTRY_NAME).into(),
        "--work-tree".into(),
        folder.to_path_buf().into(),
    ];
    checkout.extend(in_folder(folder, &["checkout-index", "-f", "--", link]));
    git.run(None, GitCall::read(checkout))
        .await
        .expect("the link is written");
}

/// `line` without the one line end git prints after a single answer: the `\n`, and the `\r`
/// before it as [`strip_carriage_return`] reads it.
pub(crate) fn strip_line_end(mut line: Vec<u8>) -> Vec<u8> {
    if line.last() == Some(&b'\n') {
        line.pop();
        let kept = strip_carriage_return(&line).len();
        line.truncate(kept);
    }
    line
}

/// `line`, already cut at its `\n`, without the `\r` before it where the running system ends
/// lines with `\r\n`; elsewhere a name may end with a `\r` git prints as it stands.
pub(crate) fn strip_carriage_return(line: &[u8]) -> &[u8] {
    if PathRules::NATIVE.has_carriage_return_line_ends() {
        line.strip_suffix(b"\r").unwrap_or(line)
    } else {
        line
    }
}

// The failure of a git that exited `status`, not 0, having printed `stdout` and `stderr`.
fn exited_failure(status: ExitStatus, stdout: Vec<u8>, stderr: String) -> GitError {
    let exit = read_child_exit(&status, None);
    GitError::Exited {
        code: status.code(),
        signal: exit.signal_number.map(|number| {
            Box::new(GitSignal {
                number,
                name: exit.signal_name,
            })
        }),
        stdout,
        stderr,
    }
}

// The `-c` settings put before a call's own arguments: hooks from the null device when `hooks` is
// off, the reference-transaction event off too for the daemon's own refs, and `file_watch_setting`
// when there is one.
fn call_settings(hooks: GitHooks, file_watch_setting: Option<&str>) -> Vec<OsString> {
    let mut settings = Vec::new();
    match hooks {
        GitHooks::Off => {
            settings.push(OsString::from("-c"));
            settings.push(OsString::from(format!("core.hooksPath={NULL_DEVICE_PATH}")));
        }
        GitHooks::PrivateRefs => {
            settings.push(OsString::from("-c"));
            settings.push(OsString::from(format!("core.hooksPath={NULL_DEVICE_PATH}")));
            settings.push(OsString::from("-c"));
            settings.push(OsString::from(REFERENCE_TRANSACTION_OFF_SETTING));
        }
        GitHooks::Repository => {}
    }
    if let Some(file_watch_setting) = file_watch_setting {
        settings.push(OsString::from("-c"));
        settings.push(OsString::from(file_watch_setting));
    }
    settings
}

/// Stops the git file-watch daemon a test started in `folder` when dropped, so a failed assertion
/// leaves none running; where the test's own stop ended it, git answers that none runs.
#[cfg(test)]
pub(crate) struct StartedFileWatch {
    /// The git program the test started the daemon with.
    pub(crate) git: PathBuf,
    /// The tree the daemon watches.
    pub(crate) folder: PathBuf,
}

#[cfg(test)]
impl Drop for StartedFileWatch {
    fn drop(&mut self) {
        // The test's body asserts its own stop, and a daemon already ended answers with a failed
        // exit, which needs nothing; only a stop that could not run is logged.
        if let Err(error) = std::process::Command::new(&self.git)
            .arg("-C")
            .arg(&self.folder)
            .args(["fsmonitor--daemon", "stop"])
            .output()
        {
            tracing::warn!(
                error = &error as &(dyn std::error::Error + 'static),
                "the test's file-watch daemon could not be stopped"
            );
        }
    }
}

#[cfg(test)]
mod tests;
