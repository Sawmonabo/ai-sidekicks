//! A secret handed to a child on the pipe it inherits: the child reads it to its end, and it shows
//! in neither the child's environment nor its arguments.

use std::io::Write as _;
use std::process::Stdio;
use std::time::Duration;

use secrecy::ExposeSecret as _;
use sidekicks_platforms::{
    Spawner, secret_pipe, take_inherited_secret, wrap_leading_child_command,
};
use tokio::process::Command;

/// The variable the child reads the descriptor's number from.
const SECRET_VARIABLE: &str = "SIDEKICKS_TEST_SECRET_DESCRIPTOR";

/// The name the test harness gives the stand-in child's test.
const STAND_IN_TEST: &str = "secret_pipe::secret_reading_stand_in";

/// How long the child has to read the secret to its end and exit.
const CHILD_BOUND: Duration = Duration::from_secs(30);

/// The secret the test hands over.
const SECRET: &str = "test-secret-token-3f9a1c7e";

/// The line that confirms the child ran the checks.
const VERIFIED: &str = "secret pipe verified";

// Fails when the secret reaches the child as a variable or an argument, when the write end stays
// open in this process or the child (the child never sees the end and the bound fails it), and on
// macOS when the start forks. Mutations: set the secret itself as the variable; clear
// close-on-exec on the write end too; add a `pre_exec` to the spawn.
#[tokio::test]
async fn a_secret_reaches_the_child_on_its_inherited_pipe_alone() {
    #[cfg(target_os = "macos")]
    crate::fork_count::count_forks();
    let pipe = secret_pipe().expect("macOS and Linux supply the secret pipe");
    let spawner = Spawner::new(tokio::runtime::Handle::current()).expect("the spawner starts");
    let mut command = Command::new(std::env::current_exe().expect("the test program names itself"));
    command
        .args(["--exact", STAND_IN_TEST, "--include-ignored", "--nocapture"])
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let daemon_pid = std::process::id();

    let child = spawner
        .run(move || {
            pipe.spawn_with_secret(command, SECRET_VARIABLE, SECRET.as_bytes(), |command| {
                wrap_leading_child_command(command, daemon_pid).spawn()
            })
        })
        .await
        .expect("the spawner runs the start")
        .expect("the child starts");
    let output = tokio::time::timeout(CHILD_BOUND, Box::into_pin(child.wait_with_output()))
        .await
        .expect("the child reads the secret to its end and exits")
        .expect("the child's output reads");

    assert!(output.status.success(), "the stand-in passes");
    assert!(
        output
            .stdout
            .split(|&byte| byte == b'\n')
            .any(|line| line == VERIFIED.as_bytes()),
        "the stand-in verified the pipe"
    );
    #[cfg(target_os = "macos")]
    assert_eq!(crate::fork_count::forks(), 1, "the start forked");
}

// The stand-in checks the whole secret and where it arrived without printing its inputs.
#[test]
#[ignore = "the child the secret pipe's test starts, run only by it"]
fn secret_reading_stand_in() {
    assert!(
        std::env::vars_os().all(|(name, value)| {
            !name.to_string_lossy().contains(SECRET) && !value.to_string_lossy().contains(SECRET)
        }),
        "the secret is absent from the child's environment"
    );
    assert!(
        std::env::args_os().all(|argument| !argument.to_string_lossy().contains(SECRET)),
        "the secret is absent from the child's arguments"
    );
    let secret =
        take_inherited_secret(SECRET_VARIABLE).expect("the named descriptor reads to its end");
    assert!(
        secret.expose_secret() == SECRET.as_bytes(),
        "the child read the whole secret"
    );
    writeln!(std::io::stdout().lock(), "{VERIFIED}").expect("the child confirms the checks");
}
