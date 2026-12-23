//! The macOS and Linux pieces of the `shell` mode: the default shell, the parent check that
//! keeps a shell from outliving the daemon, the launch the daemon confirms it started the mode
//! with, the terminal the mode takes as its controlling one, the exec on the program's resolved
//! path, on macOS as its own responsible process, and failure reporting.

use std::convert::Infallible;
use std::ffi::{CString, OsStr};
use std::io;
use std::path::{Path, PathBuf};

use nix::errno::Errno;
#[cfg(target_os = "linux")]
use nix::sys::prctl::{set_pdeathsig, set_thp_disable};
use nix::sys::signal::{SigHandler, Signal, signal};
#[cfg(target_os = "linux")]
use nix::unistd::execve;
use nix::unistd::{Pid, chdir, getppid};
use sidekicks_contracts::terminal::TerminalStartFailure;

#[cfg(target_os = "macos")]
use crate::macos::responsibility::OwnRootStart;
use crate::posix::c_string::c_string;
use crate::posix::executable_file::is_executable_file;
use crate::posix::process::id::system_process_id;
use crate::posix::shell_start_confirmation::{WriterCheck, receive_launch};
use crate::shell_start::{ShellStart, ShellStartError};

// zsh, the system's own shell on macOS.
#[cfg(target_os = "macos")]
const DEFAULT_SHELL: &str = "/bin/zsh";

// `/bin/sh`, which Linux starts for an account that names no shell.
#[cfg(target_os = "linux")]
const DEFAULT_SHELL: &str = "/bin/sh";

/// The arguments that start a shell as a login shell.
pub const LOGIN_SHELL_ARGUMENTS: &[&str] = &["-l"];

// Where a bare program name is looked up when the environment holds no `PATH`: the system's own
// default search path, so a shell starts as it would from a login with no `PATH` set.
const DEFAULT_SEARCH_PATH: &str = "/usr/bin:/bin";

// No such process: the daemon, once another process is the parent.
#[cfg(target_os = "linux")]
const DAEMON_GONE_ERRNO: Errno = Errno::ESRCH;

/// Whether a shell's end with the daemon follows the thread that started it rather than the
/// daemon's process: on Linux, whose parent-death signal fires when that thread ends; not on
/// macOS, whose check follows the daemon's process.
#[cfg(any(test, feature = "test-support"))]
pub const DOES_PARENT_DEATH_FOLLOW_STARTING_THREAD: bool = cfg!(target_os = "linux");

/// The POSIX shell every Unix has, which runs a line no other shell is named for: `/bin/sh`.
pub const POSIX_SHELL: &str = "/bin/sh";

/// Whether [`POSIX_SHELL`] knows no `builtin`: on Linux, whose `/bin/sh` is dash on the
/// distributions the tests run on; not on macOS, whose `/bin/sh` is bash.
#[cfg(any(test, feature = "test-support"))]
pub const DOES_POSIX_SHELL_LACK_BUILTIN: bool = cfg!(target_os = "linux");

enum ArmingFailure {
    DaemonGone,
    // Only Linux makes a call the system can refuse.
    #[cfg(target_os = "linux")]
    Refused(Errno),
}

/// The platform's default shell, used when the account names no login shell.
pub fn default_shell() -> PathBuf {
    PathBuf::from(DEFAULT_SHELL)
}

/// The shell's own startup files install its hooks on these systems.
pub fn shell_integration_arguments(_program: &str) -> Option<&'static [&'static str]> {
    None
}

/// The sandbox's private home already keeps the person's startup files out of this shell.
pub fn suppress_shell_profile(_program: &str, _arguments: &mut [String]) {}

/// Arms the process to end with the daemon `daemon_pid`, checks the daemon is still its parent and
/// clears the huge-page switch the daemon set for itself. Async-signal-safe and allocation-free, so
/// a `Command`'s `pre_exec` calls it. Fails with `ESRCH` when the daemon is no longer the parent,
/// and with the system's error when a call is refused.
#[cfg(target_os = "linux")]
pub(crate) fn arm_parent_death(daemon_pid: u32) -> io::Result<()> {
    arm(daemon_pid).map_err(|failure| match failure {
        ArmingFailure::DaemonGone => io::Error::from(DAEMON_GONE_ERRNO),
        #[cfg(target_os = "linux")]
        ArmingFailure::Refused(errno) => io::Error::from(errno),
    })
}

/// Replaces this process with the shell confirmed by its parent. Returns only on failure,
/// with an error when it could not report that failure to the daemon.
pub fn run_shell_start(daemon_pid: u32) -> Result<(), ShellStartError> {
    start_confirmed(daemon_pid, |parent| {
        receive_launch(parent, WriterCheck::Daemon)
    })
}

/// A terminal service inside a sandbox uses only its inherited pipes.
#[cfg(target_os = "linux")]
pub(crate) fn run_in_sandbox(parent: u32) -> Result<(), ShellStartError> {
    start_confirmed(
        parent,
        crate::linux::shell_start_confirmation::receive_protected,
    )
}

fn start_confirmed<W: io::Write>(
    daemon_pid: u32,
    receive: impl FnOnce(u32) -> io::Result<(ShellStart, W)>,
) -> Result<(), ShellStartError> {
    arm(daemon_pid).map_err(|failure| match failure {
        ArmingFailure::DaemonGone => ShellStartError::DaemonGone,
        #[cfg(target_os = "linux")]
        ArmingFailure::Refused(errno) => ShellStartError::ArmingRefused(io::Error::from(errno)),
    })?;
    let (launch, reply) = receive(daemon_pid).map_err(ShellStartError::Unconfirmed)?;
    let failure = launch_program(&launch);
    failure.report(&launch.program, reply)
}

/// Runs the shell for a test parent without the daemon's parent-death and responsibility checks.
/// Returns only on failure.
#[cfg(any(test, feature = "test-support"))]
pub fn run_shell_start_stand_in() -> io::Error {
    let parent = std::os::unix::process::parent_id();
    match receive_launch(parent, WriterCheck::Parent) {
        Ok((launch, socket)) => {
            let failure = launch_program(&launch);
            match failure.report(&launch.program, socket) {
                Ok(()) => io::Error::other(failure),
                Err(error) => io::Error::other(error),
            }
        }
        Err(error) => error,
    }
}

fn launch_program(launch: &ShellStart) -> ShellStartError {
    if let Err(error) = prepare_exec(&launch.folder) {
        return error;
    }
    let Err(error) = exec_program(launch);
    ShellStartError::ProgramRefused(error)
}

// `TIOCSCTTY`, which makes a terminal the calling session leader's controlling terminal; through
// nix's macro, since `libc` types the request differently on macOS and Linux.
nix::ioctl_write_int_bad!(set_controlling_terminal, libc::TIOCSCTTY);

/// Makes the terminal on standard input this process's controlling terminal, as a session leader
/// that has none takes it; argument 0, so a terminal another session holds is refused, never
/// stolen. The spawn that made this process a session leader cannot do it: macOS runs a spawn's
/// file actions before its new session. Fails with the system's error.
pub(crate) fn take_controlling_terminal() -> io::Result<()> {
    // SAFETY: `TIOCSCTTY` reads only its integer argument, and descriptor 0 is this process's own.
    unsafe { set_controlling_terminal(libc::STDIN_FILENO, 0) }
        .map(drop)
        .map_err(io::Error::from)
}

// Readies this process for the shell's exec: takes the terminal on its standard input as its
// controlling one, enters `folder`, then sets `SIGPIPE` back to its default.
fn prepare_exec(folder: &Path) -> Result<(), ShellStartError> {
    take_controlling_terminal().map_err(ShellStartError::TerminalRefused)?;
    chdir(folder).map_err(|errno| ShellStartError::FolderRefused(io::Error::from(errno)))?;
    // SAFETY: the default disposition installs no handler, so no code of this program can run
    // inside a signal.
    unsafe { signal(Signal::SIGPIPE, SigHandler::SigDfl) }
        .map(drop)
        .map_err(|errno| ShellStartError::SignalResetRefused(io::Error::from(errno)))
}

// Resolve the executable on its own PATH. An execvp would run a refused file through /bin/sh.
fn exec_program(start: &ShellStart) -> io::Result<Infallible> {
    let program = start.program.as_bytes();
    let mut argv = Vec::with_capacity(start.arguments.len() + 2);
    argv.push(CString::new(program)?);
    for argument in start.arguments.iter().chain(&start.raw_command_tail) {
        argv.push(CString::new(argument.as_str())?);
    }
    let envp = start
        .environment
        .iter()
        .map(|(name, value)| CString::new(format!("{name}={value}")))
        .collect::<Result<Vec<_>, _>>()?;
    let path = if program.contains(&b'/') {
        CString::new(program)?
    } else {
        let resolved = find_program(OsStr::new(&start.program), search_path(start))?;
        c_string(resolved.as_os_str())?
    };
    #[cfg(target_os = "linux")]
    return execve(&path, &argv, &envp).map_err(io::Error::from);
    #[cfg(target_os = "macos")]
    return Err(OwnRootStart::new(path, argv, envp)?.exec());
}

/// Reads process, terminal and storage limits from the system's refusal.
pub(crate) fn resource_failure(error: &io::Error) -> Option<TerminalStartFailure> {
    match error.raw_os_error()? {
        libc::EAGAIN | libc::EMFILE | libc::ENFILE | libc::ENOMEM => {
            Some(TerminalStartFailure::SystemLimitReached {})
        }
        libc::ENOSPC | libc::EDQUOT => Some(TerminalStartFailure::DiskFull {}),
        _ => None,
    }
}

fn search_path(start: &ShellStart) -> &str {
    start
        .environment
        .iter()
        .find(|(name, _)| name == "PATH")
        .map_or(DEFAULT_SEARCH_PATH, |(_, value)| value.as_str())
}

// The first folder holding `name` as a regular file the user may run; an empty entry is the
// current folder, as `execvp` reads it.
fn find_program(name: &OsStr, search_path: &str) -> io::Result<PathBuf> {
    let mut failure = Errno::ENOENT;
    for folder in search_path.split(':') {
        let candidate = Path::new(if folder.is_empty() { "." } else { folder }).join(name);
        if is_executable_file(&candidate) {
            return Ok(candidate);
        }
        if !matches!(candidate.try_exists(), Ok(false)) {
            failure = Errno::EACCES;
        }
    }
    Err(io::Error::from(failure))
}

#[cfg(target_os = "linux")]
fn arm(daemon_pid: u32) -> Result<(), ArmingFailure> {
    set_pdeathsig(Signal::SIGHUP).map_err(ArmingFailure::Refused)?;
    // Checked after arming, so a daemon that ended before the signal was armed is still caught.
    check_parent(daemon_pid)?;
    set_thp_disable(false).map_err(ArmingFailure::Refused)
}

// macOS has no parent-death signal, so the parent check is all there is.
#[cfg(target_os = "macos")]
fn arm(daemon_pid: u32) -> Result<(), ArmingFailure> {
    check_parent(daemon_pid)
}

// A pid of 0 or past `i32::MAX` is never the parent.
fn check_parent(daemon_pid: u32) -> Result<(), ArmingFailure> {
    let is_parent =
        system_process_id(daemon_pid).is_ok_and(|pid| getppid() == Pid::from_raw(pid.get()));
    if is_parent {
        Ok(())
    } else {
        Err(ArmingFailure::DaemonGone)
    }
}
