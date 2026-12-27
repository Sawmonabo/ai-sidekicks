//! Starting and restarting the built daemon, and ending a child that never answers, on an
//! isolated home.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use serde::Deserialize;
use sidekicks_contracts::process_identity::ProcessIdentity;
use sidekicks_platforms::{PathRules, find_executables, pin_identified_process, process_identity};

use crate::helpers::{
    DaemonEnding, PrivateFolders, built_daemon_program, isolated_command, path_text,
    read_process_identity, text,
};

const UNANSWERED_START_TIMEOUT: &str = "5000";
const START_RECORD: &str = "stand-in-started.json";
const STAND_IN_SOURCE: &str = r#"
const fs = require("node:fs");
const record = process.env.SIDEKICKS_TEST_START_RECORD;
const pending = record + ".pending";
fs.writeFileSync(pending, JSON.stringify({ pid: process.pid, parent_pid: process.ppid }));
fs.renameSync(pending, record);
const deadline = performance.now() + 30_000;
const pause = new Int32Array(new SharedArrayBuffer(4));
while (performance.now() < deadline && fs.existsSync(record)) Atomics.wait(pause, 0, 0, 50);
process.exit(0);
"#;

struct StartStandIn {
    executable: PathBuf,
    record: PathBuf,
}

#[derive(Deserialize)]
struct StandInProcess {
    pid: u32,
    parent_pid: u32,
}

#[test]
fn a_relative_isolated_home_is_refused_before_dispatch() {
    // A malformed address cannot open the app or contact the service even if dispatched.
    let folders = PrivateFolders::new();
    let refused = isolated_command(
        &folders,
        Path::new("relative"),
        &["open", "invalid-address"],
    )
    .output()
    .expect("the program runs");

    assert_eq!(refused.status.code(), Some(64), "{}", text(&refused.stderr));
    assert!(
        text(&refused.stderr).contains("invalid --isolated-home relative"),
        "{}",
        text(&refused.stderr)
    );
}

// Fails when the already-running check is dropped: the second start's program does not exist.
#[test]
fn start_waits_for_an_answer_a_second_start_spawns_nothing_and_restart_replaces_the_daemon() {
    let folders = PrivateFolders::new();
    let daemon = built_daemon_program();
    let _ending = DaemonEnding::new(&folders);

    // A debug build's first launch, its large program checked by the system, can pass the default
    // wait, which this test does not prove.
    let start_options = ["--daemon-path", path_text(&daemon), "--timeout", "60000"];
    let started = folders.run_sidekicks(&[&["daemon", "start"], &start_options[..]].concat());
    assert_eq!(started.status.code(), Some(0), "{}", text(&started.stderr));
    let first = read_process_identity(&folders).expect("the started daemon answers");

    let absent_program = folders
        .home()
        .join(PathRules::NATIVE.executable_name("missing-daemon"));
    let second = folders.run_sidekicks(&[
        "daemon",
        "start",
        "--daemon-path",
        path_text(&absent_program),
    ]);
    assert_eq!(second.status.code(), Some(0), "{}", text(&second.stderr));

    let restarted =
        folders.run_sidekicks(&[&["daemon", "restart", "--yes"], &start_options[..]].concat());
    assert_eq!(
        restarted.status.code(),
        Some(0),
        "{}",
        text(&restarted.stderr)
    );
    let replacement = read_process_identity(&folders).expect("the restarted daemon answers");
    assert_ne!(
        replacement, first,
        "the restart left the first daemon running"
    );
}

// Fails when the start reports success at the spawn rather than at the handshake, since a program
// that never answers then exits 0; and when a start whose program never answers leaves it running,
// which would hold the socket against every later start.
#[tokio::test]
async fn a_started_program_that_never_answers_is_ended_and_the_start_exits_69() {
    let folders = PrivateFolders::new();
    let stand_in = StartStandIn::new(&folders);
    let child = tokio::process::Command::from(stand_in.start_command(&folders))
        .kill_on_drop(true)
        .spawn()
        .expect("sidekicks starts");
    let cli_pid = child.id().expect("sidekicks has a process id");
    let output = child.wait_with_output();
    tokio::pin!(output);
    let identity = tokio::select! {
        identity = stand_in.identity(cli_pid) => Ok(identity),
        ended = &mut output => Err(ended
            .map(|ended| text(&ended.stderr).to_owned())
            .expect("sidekicks exits")),
    }
    .expect("sidekicks stays alive until the stand-in is identified");
    let started = output.await.expect("sidekicks exits");
    assert_eq!(started.status.code(), Some(69), "{}", text(&started.stderr));
    assert!(
        text(&started.stderr).starts_with(&format!(
            "error: The background service did not answer within {UNANSWERED_START_TIMEOUT} ms of \
             its start, so it was stopped"
        )),
        "{}",
        text(&started.stderr)
    );
    assert!(
        pin_identified_process(&identity)
            .expect("the stand-in's process reads")
            .is_none(),
        "the program that never answered still runs"
    );
}

impl StartStandIn {
    fn new(folders: &PrivateFolders) -> Self {
        let environment = [(
            "PATH".to_owned(),
            std::env::var("PATH").expect("the test runner has a search path"),
        )];
        let working_folder = std::env::current_dir().expect("the test has a working folder");
        let native_node = PathRules::NATIVE.executable_name("node");
        let executable = find_executables(&native_node, &environment, &working_folder, &[])
            .find(|candidate| {
                candidate
                    .file_name()
                    .is_some_and(|name| name.eq_ignore_ascii_case(&native_node))
            })
            .expect("the test runner supplies a native Node executable");
        fs::write(folders.home().join("stand-in.cjs"), STAND_IN_SOURCE)
            .expect("the stand-in script is written");
        Self {
            executable,
            record: folders.home().join(START_RECORD),
        }
    }

    fn start_command(&self, folders: &PrivateFolders) -> Command {
        let mut command = isolated_command(
            folders,
            folders.home(),
            &[
                "daemon",
                "start",
                "--daemon-path",
                path_text(&self.executable),
                "--timeout",
                UNANSWERED_START_TIMEOUT,
            ],
        );
        // Node preloads the fixture before reading command-line arguments. Only this start
        // command and the stand-in it may spawn receive these environment variables.
        command
            .env("NODE_OPTIONS", "--require=./stand-in.cjs")
            .env("SIDEKICKS_TEST_START_RECORD", &self.record);
        command
    }

    async fn identity(&self, cli_pid: u32) -> ProcessIdentity {
        let started = tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                match tokio::fs::read(&self.record).await {
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                    read => break read,
                }
            }
        })
        .await
        .expect("the stand-in records its start")
        .expect("the stand-in's record reads");
        let started: StandInProcess = serde_json::from_slice(&started).expect("a process record");
        assert_eq!(started.parent_pid, cli_pid, "sidekicks starts the stand-in");
        process_identity(started.pid)
            .expect("the stand-in's identity reads")
            .expect("the stand-in remains alive until the timeout")
    }
}
