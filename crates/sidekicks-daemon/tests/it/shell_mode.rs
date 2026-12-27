//! A shell mode confirms its launcher and reports program errors before accepting input.

use std::process::Stdio;
use std::time::Duration;

use sidekicks_contracts::terminal::TerminalStartFailure;
use sidekicks_platforms::{ShellLaunchFailure, run_test_as_own_root};
use sidekicks_terminal::raw::{KeepAllOutput, NoListener};
use sidekicks_terminal::{CommandLine, ShellCommand, SpawnRequest, Terminals};

use crate::helpers::{DAEMON_PROGRAM, spawner};

/// The bound on each wait, so a mode that hangs fails the test.
const WAIT_BOUND: Duration = Duration::from_secs(30);

// The test's own name in the binary, which runs again as its own responsible process on macOS.
const MISSING_PROGRAM_TEST: &str = "shell_mode::a_missing_shell_reports_its_program_to_the_daemon";

#[test]
fn a_missing_shell_reports_its_program_to_the_daemon() {
    // The `shell` mode starts a shell only for a parent that is its own responsible process, as
    // the daemon is.
    run_test_as_own_root(MISSING_PROGRAM_TEST, || {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .expect("the test's runtime builds");
        runtime.block_on(async {
            let scratch = tempfile::tempdir().expect("a scratch folder");
            let missing = scratch.path().join("missing-shell");
            let missing = missing.to_string_lossy().into_owned();
            let request = SpawnRequest {
                starts_with_agent: false,
                shell: ShellCommand {
                    program: missing.clone(),
                    arguments: Vec::new(),
                    environment: Vec::new(),
                    folder: scratch.path().to_path_buf(),
                    raw_command_tail: None,
                },
                working_directory: scratch.path().to_path_buf(),
                rows: 24,
                columns: 200,
                shell_start: CommandLine {
                    program: DAEMON_PROGRAM.to_owned(),
                    arguments: vec!["shell".to_owned(), std::process::id().to_string()],
                },
            };
            let terminals = Terminals::new(
                spawner(),
                CommandLine {
                    program: "console-helper".to_owned(),
                    arguments: Vec::new(),
                },
            );
            let result = tokio::time::timeout(
                WAIT_BOUND,
                terminals.spawn(request, |_answers| NoListener, KeepAllOutput),
            )
            .await
            .expect("the mode reports the failed launch");
            let Err(error) = result else {
                panic!("a shell started in place of a missing program");
            };
            assert!(matches!(
                ShellLaunchFailure::from_error(&error).cause,
                TerminalStartFailure::ProgramNotFound { program } if program.as_str() == missing
            ));
        });
    });
}

#[tokio::test]
async fn a_shell_mode_the_daemon_never_confirmed_starts_nothing() {
    let mut mode = tokio::process::Command::new(DAEMON_PROGRAM);
    mode.args(["shell", &std::process::id().to_string()])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let output = tokio::time::timeout(WAIT_BOUND, mode.output())
        .await
        .expect("the mode ends in time")
        .expect("the mode runs");
    assert!(!output.status.success(), "{output:?}");
    assert!(output.stdout.is_empty(), "{output:?}");
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("the shell mode started no shell"),
        "{output:?}"
    );
}
