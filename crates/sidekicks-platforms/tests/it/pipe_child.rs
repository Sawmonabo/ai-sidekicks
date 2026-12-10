//! A child started with the two pipes: it reads on descriptor 3 and writes on descriptor 4, holds
//! nothing else this process had open, and its end reaches the parent as the end of the pipe.

use std::io::{Read as _, Write as _};
use std::os::fd::{AsRawFd as _, FromRawFd as _};
use std::time::Duration;

use sidekicks_platforms::{LastingCommand, PipeChild, Spawner, start_pipe_child};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

/// The variable naming the canary's descriptors, which the child checks it does not hold.
const CANARY_VARIABLE: &str = "SIDEKICKS_TEST_PIPE_CHILD_CANARY";

/// The stand-ins the tests start, by the names the test harness gives them.
const ANSWERING_STAND_IN: &str = "pipe_child::answering_stand_in";
const EXITING_STAND_IN: &str = "pipe_child::exiting_stand_in";

/// How long a child has to answer or exit.
const CHILD_BOUND: Duration = Duration::from_secs(30);

/// The message the parent sends and the answer the child writes back, each ended by a NUL.
const MESSAGE: &[u8] = b"{\"id\":1,\"method\":\"Browser.getVersion\"}\0";
const ANSWER: &[u8] = b"{\"id\":1,\"result\":{}}\0";

// Fails when the ends are mapped to the wrong numbers (the child reads or writes the wrong
// descriptor and the bound fails it), when a descriptor of this process reaches the child, and on
// macOS when the start forks. Mutations: map the read end to 4 and the write end to 3; clear
// close-on-exec on the canary's ends in the start; add a `pre_exec` to the macOS start.
#[tokio::test]
async fn a_pipe_child_reads_on_three_and_answers_on_four_holding_nothing_else() {
    #[cfg(target_os = "macos")]
    crate::fork_count::count_forks();
    // Held first so the canary's numbers sit above 3 and 4, which the child holds by design.
    let low_pipe = std::io::pipe().expect("a pipe opens");
    let (canary_reader, canary_writer) = std::io::pipe().expect("the canary pipe opens");
    assert!(
        canary_reader.as_raw_fd() > 4 && canary_writer.as_raw_fd() > 4,
        "the canary sits above the child's two pipe descriptors"
    );
    let canary = format!(
        "{},{}",
        canary_reader.as_raw_fd(),
        canary_writer.as_raw_fd()
    );
    // Held for the whole test: on Linux the child ends with the thread that started it.
    let spawner = Spawner::new(tokio::runtime::Handle::current()).expect("the spawner starts");
    let mut child = start_stand_in(&spawner, ANSWERING_STAND_IN, Some(canary)).await;
    #[cfg(target_os = "macos")]
    assert_eq!(crate::fork_count::forks(), 1, "the start forked");

    child
        .writer
        .write_all(MESSAGE)
        .await
        .expect("the message is sent");
    let mut answer = vec![0_u8; ANSWER.len()];
    tokio::time::timeout(CHILD_BOUND, child.reader.read_exact(&mut answer))
        .await
        .expect("the child answers within the bound")
        .expect("the answer reads");
    let status = tokio::time::timeout(CHILD_BOUND, child.process.wait())
        .await
        .expect("the child exits within the bound")
        .expect("the child's exit reads");

    assert_eq!(answer, ANSWER, "the child answered on descriptor 4");
    assert!(status.success(), "the stand-in passed its checks");
    drop((low_pipe, canary_reader, canary_writer));
}

// Fails when the parent keeps its copy of the child's write end, so its read never ends.
// Mutation: keep the child's ends alive in the start's answer.
#[tokio::test]
async fn the_parent_reads_the_end_of_the_pipe_once_the_child_exits() {
    // Held for the whole test: on Linux the child ends with the thread that started it.
    let spawner = Spawner::new(tokio::runtime::Handle::current()).expect("the spawner starts");
    let mut child = start_stand_in(&spawner, EXITING_STAND_IN, None).await;
    let mut read = Vec::new();
    tokio::time::timeout(CHILD_BOUND, child.reader.read_to_end(&mut read))
        .await
        .expect("the pipe ends within the bound once the child exits")
        .expect("the pipe reads to its end");
    let status = child.process.wait().await.expect("the child's exit reads");

    assert!(read.is_empty(), "the child wrote nothing");
    assert!(status.success(), "the stand-in exited");
}

// The child that reads the message on descriptor 3 to its NUL, checks it holds neither canary
// descriptor, and answers on descriptor 4.
#[test]
#[ignore = "the child the pipe child's test starts, run only by it"]
#[expect(
    unsafe_code,
    reason = "the inherited descriptors are taken by number and the canary's are probed by number"
)]
fn answering_stand_in() {
    let canary = std::env::var(CANARY_VARIABLE).expect("the test names the canary");
    for descriptor in canary.split(',') {
        let descriptor: i32 = descriptor.parse().expect("a descriptor number");
        // SAFETY: `F_GETFD` only reads the descriptor's flags, failing on one not open.
        let flags = unsafe { libc::fcntl(descriptor, libc::F_GETFD) };
        assert_eq!(
            flags, -1,
            "the child holds the canary's descriptor {descriptor}"
        );
    }
    // SAFETY: the start placed the pipe's read end at 3 and its write end at 4, and nothing else in
    // this process owns them.
    let (mut input, mut output) =
        unsafe { (std::fs::File::from_raw_fd(3), std::fs::File::from_raw_fd(4)) };
    let mut message = Vec::new();
    let mut byte = [0_u8; 1];
    while message.last() != Some(&0) {
        input
            .read_exact(&mut byte)
            .expect("the message reads to its NUL");
        message.push(byte[0]);
    }
    assert_eq!(
        message, MESSAGE,
        "the child read the message on descriptor 3"
    );
    output.write_all(ANSWER).expect("the answer is written");
}

// The child that exits at once, writing nothing.
#[test]
#[ignore = "the child the pipe child's test starts, run only by it"]
fn exiting_stand_in() {}

// Starts this test program running the stand-in `test`, on a spawner thread as the daemon does.
async fn start_stand_in(spawner: &Spawner, test: &str, canary: Option<String>) -> PipeChild {
    let mut environment: Vec<_> = std::env::vars_os().collect();
    if let Some(canary) = canary {
        environment.push((CANARY_VARIABLE.into(), canary.into()));
    }
    let command = LastingCommand {
        program: std::env::current_exe().expect("the test program names itself"),
        arguments: ["--exact", test, "--include-ignored", "--nocapture"]
            .map(str::to_owned)
            .to_vec(),
        environment,
        working_folder: std::env::current_dir().expect("the test runs in a folder"),
        error_output: tempfile::tempfile().expect("the error output's file opens"),
    };
    spawner
        .run(move || start_pipe_child(command))
        .await
        .expect("the spawner runs the start")
        .expect("the child starts")
}
