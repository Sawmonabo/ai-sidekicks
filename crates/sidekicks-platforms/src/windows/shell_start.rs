//! The Windows pieces of the `shell` mode: the default shell, the launch the daemon sends it over
//! the start's pipe, the middle process that starts the shell with exactly its environment and
//! relays its exit, and failure reporting.

use std::env;
use std::io;
use std::os::windows::process::CommandExt as _;
use std::path::PathBuf;
use std::process::{Child, Command};

use sidekicks_contracts::machine::settings::SHELL_MARK_NONCE_FILE_ENVIRONMENT_NAME;
use sidekicks_contracts::terminal::TerminalStartFailure;
use windows_sys::Win32::Foundation::{
    ERROR_COMMITMENT_LIMIT, ERROR_DISK_FULL, ERROR_DISK_QUOTA_EXCEEDED, ERROR_HANDLE_DISK_FULL,
    ERROR_MAX_THRDS_REACHED, ERROR_NO_MORE_USER_HANDLES, ERROR_NO_SYSTEM_RESOURCES,
    ERROR_NOT_ENOUGH_MEMORY, ERROR_NOT_ENOUGH_QUOTA, ERROR_OUTOFMEMORY, ERROR_PAGEFILE_QUOTA,
    ERROR_PAGEFILE_QUOTA_EXCEEDED, ERROR_TOO_MANY_OPEN_FILES, ERROR_WORKING_SET_QUOTA, FALSE, TRUE,
};
use windows_sys::Win32::System::Console::{
    CTRL_BREAK_EVENT, CTRL_C_EVENT, CTRL_CLOSE_EVENT, CTRL_LOGOFF_EVENT, CTRL_SHUTDOWN_EVENT,
    SetConsoleCtrlHandler,
};
use windows_sys::core::BOOL;

use crate::shell_folder_start::windows::program_name;
use crate::shell_start::{ShellStart, ShellStartError};
use crate::windows::child_command::exit_with_child_status;
use crate::windows::command_wrapper::enable_shell_marks;
use crate::windows::known_folder::{program_files_folder, system_folder};
use crate::windows::shell_start_confirmation::receive_launch;

/// The arguments that start a shell as a login shell: none, since Windows' shells have no login
/// form.
pub const LOGIN_SHELL_ARGUMENTS: &[&str] = &[];

/// The platform's default shell: the command interpreter `ComSpec` names, read at each call, else
/// `cmd.exe`.
pub fn default_shell() -> PathBuf {
    env::var_os("ComSpec")
        .filter(|path| !path.is_empty())
        .map_or_else(|| PathBuf::from("cmd.exe"), PathBuf::from)
}

/// Interactive tabs use the installed PowerShell 7 or the system's Windows PowerShell. Neither
/// executable is resolved against a project's working directory or search path.
pub fn default_terminal_shell() -> PathBuf {
    let modern = program_files_folder().join(r"PowerShell\7\pwsh.exe");
    if modern.is_file() {
        modern
    } else {
        system_folder().join(r"WindowsPowerShell\v1.0\powershell.exe")
    }
}

/// Loads the console hooks after the normal profiles, in this runspace alone. The hook script
/// is fixed text and carries neither a nonce nor a typed command.
pub fn shell_integration_arguments(program: &str) -> Option<&'static [&'static str]> {
    const ARGUMENTS: &[&str] = &[
        "-NoLogo",
        "-NoExit",
        "-Command",
        include_str!("powershell.ps1"),
    ];
    match program_name(program).as_str() {
        // The working directory switch already supplies -NoLogo.
        "pwsh" => Some(&ARGUMENTS[1..]),
        "powershell" => Some(ARGUMENTS),
        _ => None,
    }
}

/// A sandboxed PowerShell must not load profiles from the person's known folders.
pub fn suppress_shell_profile(program: &str, arguments: &mut Vec<String>) {
    if shell_integration_arguments(program).is_some() {
        arguments.insert(0, "-NoProfile".to_owned());
    }
}

/// Whether a shell's end with the daemon follows the thread that started it: never on Windows,
/// where the daemon's job ends every shell.
#[cfg(any(test, feature = "test-support"))]
pub const DOES_PARENT_DEATH_FOLLOW_STARTING_THREAD: bool = false;

/// The POSIX shell that runs a line no other shell is named for: `sh` on the search path, as Git
/// for Windows installs it, since Windows has none of its own.
pub const POSIX_SHELL: &str = "sh";

/// Whether [`POSIX_SHELL`] knows no `builtin`: no on Windows, where Git's `sh` is bash.
#[cfg(any(test, feature = "test-support"))]
pub const DOES_POSIX_SHELL_LACK_BUILTIN: bool = false;

/// Starts the program, closes the confirmation and relays its exit. Returns only on failure,
/// with an error when it could not report that failure to the daemon.
pub fn run_shell_start(daemon_pid: u32) -> Result<(), ShellStartError> {
    let (launch, pipe) = receive_launch(daemon_pid).map_err(ShellStartError::Unconfirmed)?;
    let mut child = match start_program(&launch) {
        Ok(child) => child,
        Err(error) => return error.report(&launch.program, pipe),
    };
    drop(pipe);
    exit_with_child_status(child.wait().map_err(ShellStartError::ProgramRefused)?)
}

/// The shell mode for a test parent. Returns only on failure.
#[cfg(any(test, feature = "test-support"))]
pub fn run_shell_start_stand_in() -> io::Error {
    let own_id = sysinfo::Pid::from_u32(std::process::id());
    let mut system = crate::process_table();
    system.refresh_processes(sysinfo::ProcessesToUpdate::Some(&[own_id]), true);
    let Some(parent) = system.process(own_id).and_then(sysinfo::Process::parent) else {
        return io::Error::new(
            io::ErrorKind::NotFound,
            "the stand-in's parent could not be read",
        );
    };
    match run_shell_start(parent.as_u32()) {
        Ok(()) => io::Error::other("the shell's failure was reported to its parent"),
        Err(error) => io::Error::other(error),
    }
}

/// Reads process, console and storage limits from the system's refusal.
pub(crate) fn resource_failure(error: &io::Error) -> Option<TerminalStartFailure> {
    match error.raw_os_error()?.cast_unsigned() {
        ERROR_NOT_ENOUGH_MEMORY
        | ERROR_OUTOFMEMORY
        | ERROR_NOT_ENOUGH_QUOTA
        | ERROR_COMMITMENT_LIMIT
        | ERROR_NO_SYSTEM_RESOURCES
        | ERROR_MAX_THRDS_REACHED
        | ERROR_PAGEFILE_QUOTA
        | ERROR_PAGEFILE_QUOTA_EXCEEDED
        | ERROR_WORKING_SET_QUOTA
        | ERROR_TOO_MANY_OPEN_FILES
        | ERROR_NO_MORE_USER_HANDLES => Some(TerminalStartFailure::SystemLimitReached {}),
        ERROR_DISK_FULL | ERROR_HANDLE_DISK_FULL | ERROR_DISK_QUOTA_EXCEEDED => {
            Some(TerminalStartFailure::DiskFull {})
        }
        _ => None,
    }
}

// The mode keeps its own stable folder while the shell starts in the requested one.
fn start_program(start: &ShellStart) -> Result<Child, ShellStartError> {
    if start
        .environment
        .iter()
        .any(|(name, _)| name == SHELL_MARK_NONCE_FILE_ENVIRONMENT_NAME)
        && shell_integration_arguments(&start.program).is_some()
    {
        enable_shell_marks().map_err(ShellStartError::ProgramRefused)?;
    }
    // Registered before the shell starts; a routine is never inherited, so the shell keeps the
    // console's default handling.
    // SAFETY: the routine is a plain function that lives as long as the program and reads nothing.
    if unsafe { SetConsoleCtrlHandler(Some(outlast_console_control), TRUE) } == 0 {
        return Err(ShellStartError::ProgramRefused(io::Error::last_os_error()));
    }
    // std sorts the block and replaces repeated names case-insensitively, and looks a bare name
    // up on the block's own `PATH`; the console is inherited.
    let mut command = Command::new(&start.program);
    command
        .args(&start.arguments)
        .current_dir(&start.folder)
        .env_clear()
        .envs(start.environment.iter().map(|(name, value)| (name, value)));
    if let Some(tail) = &start.raw_command_tail {
        command.raw_arg(tail);
    }
    command.spawn().map_err(|error| {
        // CreateProcess can fail for either path. Check the folder on failure so a missing
        // directory is never reported as a missing program.
        match std::fs::metadata(&start.folder) {
            Err(folder) => ShellStartError::FolderRefused(folder),
            Ok(facts) if !facts.is_dir() => {
                ShellStartError::FolderRefused(io::ErrorKind::NotADirectory.into())
            }
            Ok(_) => ShellStartError::ProgramRefused(error),
        }
    })
}

/// Keeps this process alive through the console's control events, so its wait relays the shell's
/// exit: Ctrl+C and Ctrl+Break are handled, and a close, logoff or shutdown parks the routine's
/// thread, since returning would let the system end the process before the main thread exits with
/// the shell's code.
extern "system" fn outlast_console_control(control_type: u32) -> BOOL {
    match control_type {
        CTRL_C_EVENT | CTRL_BREAK_EVENT => TRUE,
        CTRL_CLOSE_EVENT | CTRL_LOGOFF_EVENT | CTRL_SHUTDOWN_EVENT => loop {
            std::thread::park();
        },
        _ => FALSE,
    }
}
