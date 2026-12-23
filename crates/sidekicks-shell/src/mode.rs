//! The daemon's shell mode starts the program confirmed by its parent, reporting a failure back
//! on their private connection.

use std::process::ExitCode;

use sidekicks_platforms::{ShellStart, run_shell_start};
use sidekicks_std::error_description::describe_error;
use sidekicks_std::standard_error::write_error_line;

/// The word the daemon's own program is started with, before the daemon's process id, to run the
/// `shell` mode.
pub const SHELL_MODE: &str = "shell";

/// The daemon command a terminal uses to enter shell mode.
pub fn command(program: String) -> sidekicks_terminal::CommandLine {
    start_command(program, SHELL_MODE)
}

/// The terminal bootstrap the protected service starts inside the provider.
pub(crate) fn sandbox_command(program: String) -> sidekicks_terminal::CommandLine {
    start_command(program, ShellStart::SANDBOX_MODE)
}

fn start_command(program: String, mode: &str) -> sidekicks_terminal::CommandLine {
    sidekicks_terminal::CommandLine {
        program,
        arguments: vec![mode.to_owned(), std::process::id().to_string()],
    }
}

/// Starts the confirmed program or exits unsuccessfully. A confirmed failure goes to the
/// daemon, while a direct invocation with no daemon receives the error on standard error.
pub fn run_shell_mode(mode: &str, daemon_pid: &str) -> ExitCode {
    let start = match mode {
        SHELL_MODE => run_shell_start,
        ShellStart::SANDBOX_MODE => ShellStart::run_in_sandbox,
        _ => return fail("unknown shell startup mode"),
    };
    let Ok(daemon_pid) = daemon_pid.parse::<u32>() else {
        return fail("the shell mode is started with the daemon's process id");
    };
    match start(daemon_pid) {
        Ok(()) => ExitCode::FAILURE,
        Err(error) => fail(&describe_error(&error)),
    }
}

// Writes why the mode started no shell to standard error, and answers the failure's exit code.
fn fail(why: &str) -> ExitCode {
    write_error_line(&format!("the shell mode started no shell: {why}"));
    ExitCode::FAILURE
}
