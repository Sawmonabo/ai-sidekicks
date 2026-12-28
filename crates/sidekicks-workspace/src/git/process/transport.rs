//! A distribution runs Git with its own executable, login, checkout rules and process tree.
//! Arguments are text. Standard input and output and index entries travel as raw bytes.

use std::ffi::OsString;
use std::io;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use sidekicks_contracts::place::WslPlace;
use sidekicks_platforms::wsl::{self, WslStream};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

use super::entries::{EntryTarget, Output};
use super::{
    GIT_OUTPUT_MAX_BYTES, GitCall, GitError, GitFileWatch, GitHooks, GitOutput, GitRunner,
    GitSignal, GitSpool,
};
use crate::clone::streamed_git;
use crate::wsl::{Request, Work};

/// Git invocation on the checkout's distribution. Input bytes follow the request frame.
#[derive(Serialize, Deserialize)]
pub(crate) struct Command {
    arguments: Vec<String>,
    environment: Vec<(String, String)>,
    hooks: GitHooks,
    file_watch: GitFileWatch,
    input_bytes: Option<usize>,
    action: Action,
}

/// How the guest delivers Git output to the caller.
#[derive(Serialize, Deserialize)]
pub(crate) enum Action {
    /// Return buffered output within the supplied time limit.
    Run(Duration),
    /// Stream the saved output after Git finishes within the supplied time limit.
    Spool(Duration),
    /// Stream complete records as Git emits them.
    Entries {
        /// Byte separating adjacent records.
        separator: u8,
        /// Time limit for the entire listing.
        timeout: Duration,
    },
    /// Exchange progress and cancellation signals while Git runs.
    ControlledProgress,
}

#[derive(Serialize, Deserialize)]
enum Outcome {
    Success,
    Exit {
        code: Option<i32>,
        signal: Option<Box<GitSignal>>,
    },
    TimedOut(Duration),
    TooLarge(usize),
    Missing,
    Failure(String),
}

#[derive(Serialize, Deserialize)]
struct Answer {
    outcome: Outcome,
    stdout: usize,
    stderr: usize,
}

const END_OF_ENTRIES: u64 = u64::MAX;

fn argument(value: OsString) -> Result<String, GitError> {
    value.into_string().map_err(|_non_unicode| {
        GitError::PathText(io::Error::new(
            io::ErrorKind::InvalidData,
            "a Git argument is not Unicode",
        ))
    })
}

/// Opens one operation. The Linux end owns all Git settings, including its null device.
pub(crate) async fn open(
    git: &GitRunner,
    place: &WslPlace,
    call: GitCall,
    action: Action,
) -> Result<WslStream, GitError> {
    let request = Request(Work::Git(Command {
        arguments: call
            .arguments
            .into_iter()
            .map(argument)
            .collect::<Result<_, _>>()?,
        environment: call
            .environment
            .into_iter()
            .map(|(name, value)| Ok::<_, GitError>((argument(name)?, argument(value)?)))
            .collect::<Result<_, _>>()?,
        hooks: call.hooks,
        file_watch: call.file_watch,
        input_bytes: call.input.as_ref().map(Vec::len),
        action,
    }));
    let mut stream = git
        .guest_stream(place, &request)
        .await
        .map_err(GitError::Start)?;
    if let Some(bytes) = call.input {
        stream.write_all(&bytes).await.map_err(GitError::Read)?;
    }
    Ok(stream)
}

pub(super) async fn run(
    git: &GitRunner,
    place: &WslPlace,
    call: GitCall,
    timeout: Duration,
) -> Result<GitOutput, GitError> {
    tokio::time::timeout(timeout, async {
        let mut stream = open(git, place, call, Action::Run(timeout)).await?;
        read_answer(&mut stream, GIT_OUTPUT_MAX_BYTES).await
    })
    .await
    .map_err(|_elapsed| GitError::TimedOut { timeout })?
}

pub(super) async fn spool(
    git: &GitRunner,
    place: &WslPlace,
    call: GitCall,
) -> Result<GitSpool, GitError> {
    let timeout = call
        .timeout
        .unwrap_or(git.limits.timeout)
        .min(git.limits.timeout);
    tokio::time::timeout(timeout, async {
        let mut stream = open(git, place, call, Action::Spool(timeout)).await?;
        // The answer carries status and diagnostics only. The raw stream follows.
        read_answer(&mut stream, 0).await?;
        GitSpool::receive(git, &mut stream).await
    })
    .await
    .map_err(|_elapsed| GitError::TimedOut { timeout })?
}

pub(super) async fn entries(
    git: &GitRunner,
    place: &WslPlace,
    call: GitCall,
    separator: u8,
    on_entry: &mut (dyn FnMut(&[u8]) + Send),
) -> Result<String, GitError> {
    let timeout = call
        .timeout
        .unwrap_or(git.limits.timeout)
        .min(git.limits.timeout);
    tokio::time::timeout(timeout, async {
        let mut stream = open(git, place, call, Action::Entries { separator, timeout }).await?;
        let mut entry = Vec::new();
        loop {
            let length = stream.read_u64().await.map_err(GitError::Read)?;
            if length == END_OF_ENTRIES {
                return Ok(read_answer(&mut stream, GIT_OUTPUT_MAX_BYTES).await?.stderr);
            }
            if length > git.limits.output_bytes as u64 {
                return Err(GitError::OutputTooLarge {
                    bound: git.limits.output_bytes,
                });
            }
            entry.resize(usize::try_from(length).expect("the bounded entry fits"), 0);
            stream
                .read_exact(&mut entry)
                .await
                .map_err(GitError::Read)?;
            on_entry(&entry);
        }
    })
    .await
    .map_err(|_elapsed| GitError::TimedOut { timeout })?
}

async fn read_answer(stream: &mut WslStream, stdout_bound: usize) -> Result<GitOutput, GitError> {
    let answer: Answer = stream.read_reply().await.map_err(GitError::Read)?;
    // Git's stderr is decoded once on Linux. A replacement character takes three bytes.
    if answer.stdout > stdout_bound || answer.stderr > 3 * GIT_OUTPUT_MAX_BYTES {
        return Err(GitError::OutputTooLarge {
            bound: GIT_OUTPUT_MAX_BYTES,
        });
    }
    let mut stdout = vec![0; answer.stdout];
    let mut stderr = vec![0; answer.stderr];
    stream
        .read_exact(&mut stdout)
        .await
        .map_err(GitError::Read)?;
    stream
        .read_exact(&mut stderr)
        .await
        .map_err(GitError::Read)?;
    let stderr =
        String::from_utf8(stderr).map_err(|error| GitError::Read(io::Error::other(error)))?;
    match answer.outcome {
        Outcome::Success => Ok(GitOutput { stdout, stderr }),
        Outcome::Exit { code, signal } => Err(GitError::Exited {
            code,
            signal,
            stdout,
            stderr,
        }),
        Outcome::TimedOut(timeout) => Err(GitError::TimedOut { timeout }),
        Outcome::TooLarge(bound) => Err(GitError::OutputTooLarge { bound }),
        Outcome::Missing => Err(GitError::NotFound),
        Outcome::Failure(message) => Err(GitError::Read(io::Error::other(message))),
    }
}

/// Reads Git input, runs the command and sends its full output or failure, with backpressure.
pub(crate) async fn serve(
    git: &GitRunner,
    command: Command,
    mut stream: WslStream,
) -> io::Result<()> {
    let input = if let Some(length) = command.input_bytes {
        if length > GIT_OUTPUT_MAX_BYTES
            || !matches!(command.action, Action::Run(_) | Action::Spool(_))
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid Git input length",
            ));
        }
        let mut bytes = vec![0; length];
        stream.read_exact(&mut bytes).await?;
        Some(bytes)
    } else {
        None
    };
    let mut call = GitCall {
        arguments: command.arguments.into_iter().map(OsString::from).collect(),
        environment: command
            .environment
            .into_iter()
            .map(|(name, value)| (name.into(), value.into()))
            .collect(),
        hooks: command.hooks,
        file_watch: command.file_watch,
        input,
        timeout: None,
    };
    let mut spool = None;
    let ran = match command.action {
        Action::Spool(timeout) => {
            call.timeout = Some(timeout);
            git.local_spool(call).await.map(|(answer, file)| {
                spool = Some(file);
                answer
            })
        }
        Action::Run(bound) => git.run_within(None, call, bound).await,
        Action::Entries { separator, timeout } => {
            call.timeout = Some(timeout);
            let result = git
                .local_output(
                    call,
                    Output::Entries(separator, EntryTarget::Distribution(&mut stream)),
                )
                .await;
            stream.write_u64(END_OF_ENTRIES).await?;
            result.map(|stderr| GitOutput {
                stdout: Vec::new(),
                stderr,
            })
        }
        Action::ControlledProgress => return streamed_git::serve(git, call, stream).await,
    };
    let (outcome, stdout, stderr) = match ran {
        Ok(output) => (Outcome::Success, output.stdout, output.stderr),
        Err(GitError::Exited {
            code,
            signal,
            stdout,
            stderr,
        }) => (Outcome::Exit { code, signal }, stdout, stderr),
        Err(error) => {
            let outcome = match error {
                GitError::TimedOut { timeout } => Outcome::TimedOut(timeout),
                GitError::OutputTooLarge { bound } => Outcome::TooLarge(bound),
                GitError::NotFound => Outcome::Missing,
                GitError::Start(_)
                | GitError::Read(_)
                | GitError::Exited { .. }
                | GitError::PathText(_)
                | GitError::UnreadableVersion
                | GitError::NotStartable => Outcome::Failure(error.to_string()),
            };
            (outcome, Vec::new(), String::new())
        }
    };
    stream
        .reply(&Answer {
            outcome,
            stdout: stdout.len(),
            stderr: stderr.len(),
        })
        .await?;
    stream.write_all(&stdout).await?;
    stream.write_all(stderr.as_bytes()).await?;
    if let Some(spool) = spool {
        tokio::time::timeout(wsl::CALL_DEADLINE, spool.send(&mut stream)).await??;
    }
    Ok(())
}
