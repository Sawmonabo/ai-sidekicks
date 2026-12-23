//! The daemon's shell mode starts the program confirmed by its parent, reporting a failure back
//! on their private connection.

use std::process::ExitCode;

use sidekicks_platforms::run_shell_start;
use sidekicks_std::error_description::describe_error;
use sidekicks_std::standard_error::write_error_line;

/// The word the daemon's own program is started with, before the daemon's process id, to run the
/// `shell` mode.
pub const SHELL_MODE: &str = "shell";

/// The daemon command a terminal uses to enter shell mode.
pub fn command(program: String) -> sidekicks_terminal::CommandLine {
    sidekicks_terminal::CommandLine {
        program,
        arguments: vec![SHELL_MODE.to_owned(), std::process::id().to_string()],
    }
}

/// Starts the confirmed program or exits unsuccessfully. A confirmed failure goes to the
/// daemon, while a direct invocation with no daemon receives the error on standard error.
pub fn run_shell_mode(daemon_pid: &str) -> ExitCode {
    let Ok(daemon_pid) = daemon_pid.parse::<u32>() else {
        return fail("the shell mode is started with the daemon's process id");
    };
    match run_shell_start(daemon_pid) {
        Ok(()) => ExitCode::FAILURE,
        Err(error) => fail(&describe_error(&error)),
    }
}

// Writes why the mode started no shell to standard error, and answers the failure's exit code.
fn fail(why: &str) -> ExitCode {
    write_error_line(&format!("the shell mode started no shell: {why}"));
    ExitCode::FAILURE
}
