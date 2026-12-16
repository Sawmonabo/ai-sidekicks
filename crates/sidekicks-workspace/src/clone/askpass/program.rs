//! The askpass mode git and ssh run, by the program's `sidekicks-git-askpass` name, when they need
//! an answer from the person: a user name, a password or token, a key's passphrase, or whether to
//! trust a host's key. It carries the question to the daemon over the socket its environment names,
//! prints the answer the daemon sends back as one line and exits 0; it exits 1, printing nothing,
//! when the daemon refuses or is gone, so git gives up on the question.

use std::env::{self, consts::EXE_SUFFIX};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use sidekicks_platforms::connect_socket;
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};

use super::broker::AskpassRequest;

/// The file name git and ssh run the askpass mode by, a link to the daemon's own program.
pub const GIT_ASKPASS_PROGRAM_NAME: &str = "sidekicks-git-askpass";

/// The environment variable naming the broker's socket to the askpass mode.
pub(crate) const ASKPASS_SOCKET_VARIABLE: &str = "SIDEKICKS_ASKPASS_SOCKET";

/// The environment variable naming a question's owner to the askpass mode.
pub(crate) const ASKPASS_OWNER_VARIABLE: &str = "SIDEKICKS_ASKPASS_OWNER";

/// The askpass mode's link in `program_link_folder`, the folder of the daemon's mode links, with
/// the system's program suffix.
pub fn git_askpass_program_path(program_link_folder: &Path) -> PathBuf {
    program_link_folder.join(format!("{GIT_ASKPASS_PROGRAM_NAME}{EXE_SUFFIX}"))
}

/// Runs the askpass mode: the question is git's or ssh's first argument, the socket and owner come
/// from the environment the daemon gave git. Exits 0 having printed the answer, 1 otherwise. Runs
/// before the daemon's runtime, log or allocator timer would start.
pub fn run_git_askpass() -> ExitCode {
    let Some(socket_path) = env::var_os(ASKPASS_SOCKET_VARIABLE) else {
        return ExitCode::FAILURE;
    };
    // No owner, or one that is no daemon's id, has no one to answer.
    let Ok(owner) = env::var(ASKPASS_OWNER_VARIABLE) else {
        return ExitCode::FAILURE;
    };
    let prompt = env::args_os()
        .nth(1)
        .map_or_default(|prompt| prompt.to_string_lossy().into_owned());
    ask_broker(
        Path::new(&socket_path),
        &owner,
        &prompt,
        &mut io::stdout().lock(),
    )
}

// Asks the broker at `socket_path` and writes its answer to `output` as one line: 0 once written,
// 1 with nothing written when the owner is empty, the broker refuses, is gone, or the answer cannot
// be written.
fn ask_broker(socket_path: &Path, owner: &str, prompt: &str, output: &mut impl Write) -> ExitCode {
    // An empty owner is no daemon's id, so nothing is asked.
    if owner.is_empty() {
        return ExitCode::FAILURE;
    }
    let Ok(Some(answer)) = read_answer(socket_path, owner, prompt) else {
        // Git reads a refusal and a failure alike: no answer from a program that exits 1.
        return ExitCode::FAILURE;
    };
    match writeln!(output, "{answer}").and_then(|()| output.flush()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(_) => ExitCode::FAILURE,
    }
}

// The broker's answer line without its break, or `None` when it closes without one.
fn read_answer(socket_path: &Path, owner: &str, prompt: &str) -> io::Result<Option<String>> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let mut stream = connect_socket(socket_path).await?;
            let mut request = serde_json::to_vec(&AskpassRequest {
                owner: owner.to_owned(),
                prompt: prompt.to_owned(),
            })?;
            request.push(b'\n');
            stream.write_all(&request).await?;
            let mut answer = String::new();
            BufReader::new(stream).read_line(&mut answer).await?;
            Ok(answer.strip_suffix('\n').map(str::to_owned))
        })
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::process::ExitCode;
    use std::time::Duration;

    use sidekicks_contracts::repo::clone::AskpassAnswer;
    use tokio::sync::mpsc;
    use tokio::task::JoinHandle;
    use tokio::time::timeout;

    use super::{ASKPASS_OWNER_VARIABLE, ASKPASS_SOCKET_VARIABLE, ask_broker};
    use crate::clone::askpass::broker::{AskpassBroker, AskpassOwner};

    const WAIT: Duration = Duration::from_secs(10);

    // Read the owner's environment as the mode does and run its blocking socket off the runtime.
    fn run_mode(owner: &AskpassOwner, prompt: &'static str) -> JoinHandle<(ExitCode, Vec<u8>)> {
        let socket_path = PathBuf::from(owner.environment_value(ASKPASS_SOCKET_VARIABLE));
        let owner_id = owner
            .environment_value(ASKPASS_OWNER_VARIABLE)
            .to_str()
            .expect("an owner id is hex")
            .to_owned();
        tokio::task::spawn_blocking(move || {
            let mut output = Vec::new();
            let exit = ask_broker(&socket_path, &owner_id, prompt, &mut output);
            (exit, output)
        })
    }

    #[tokio::test]
    async fn askpass_routes_only_to_its_owner_and_prints_nothing_after_release() {
        let scratch = tempfile::tempdir().expect("a scratch folder");
        let broker = AskpassBroker::start(scratch.path(), PathBuf::from("askpass-program"))
            .expect("the broker starts");
        let (answered, mut heard_by_first) = mpsc::unbounded_channel();
        let first = broker
            .register(move |question| {
                answered
                    .send((question.prompt, question.is_masked))
                    .expect("the test waits for the question");
                async { AskpassAnswer::new("first-answer".to_owned()) }
            })
            .expect("the first owner registers");
        let (questions, mut heard_by_second) = mpsc::unbounded_channel();
        let owner = broker
            .register(move |question| {
                questions
                    .send(question.cancel)
                    .expect("the test waits for the question");
                std::future::pending::<Option<AskpassAnswer>>()
            })
            .expect("the second owner registers");

        let prompt = "Password for 'https://example.test': ";
        let (exit, output) = timeout(WAIT, run_mode(&first, prompt))
            .await
            .expect("the first owner's answer arrives")
            .expect("the mode ends");
        assert_eq!(exit, ExitCode::SUCCESS);
        assert_eq!(output, b"first-answer\n");
        assert_eq!(
            heard_by_first
                .try_recv()
                .expect("the first owner was asked"),
            (prompt.to_owned(), true)
        );
        assert!(heard_by_second.try_recv().is_err());

        let mode = run_mode(&owner, "Password: ");
        let cancel = timeout(WAIT, heard_by_second.recv())
            .await
            .expect("the question arrives")
            .expect("the second owner hears the question");
        drop(owner);
        timeout(WAIT, cancel.cancelled())
            .await
            .expect("the release cancels the question");
        let (exit, output) = timeout(WAIT, mode)
            .await
            .expect("the release closes the mode")
            .expect("the mode ends");

        assert_eq!(exit, ExitCode::FAILURE);
        assert_eq!(output, b"");
        assert!(heard_by_first.try_recv().is_err());
        broker.close().await.expect("the broker closes");
    }
}
