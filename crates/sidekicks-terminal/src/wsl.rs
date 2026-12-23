//! Each terminal uses one bidirectional distribution stream. The PTY stays beside the process.
//! Binary input and output follow their headers directly, without JSON byte arrays.

use std::io;
use std::sync::Arc;

use bytes::Bytes;
use futures::{StreamExt as _, stream::FuturesUnordered};
use serde::{Deserialize, Serialize};
use sidekicks_platforms::wsl::{WslReceiver, WslSender, WslStream};
use sidekicks_std::error_description::describe_error;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::sync::mpsc;

use crate::foreground::{Job, JobAnswer, ShellConsole};
use crate::raw::NoListener;
use crate::{
    PasteCut, PastePart, SpawnedTerminal, TerminalError, TerminalEvent, TerminalExit,
    TerminalHandle, TerminalOutput, TerminalSignal, TerminalWriteError, Terminals,
};

/// A request on an open distribution terminal.
#[derive(Serialize, Deserialize)]
pub(crate) enum Command {
    Write {
        length: usize,
        part: Option<PastePart>,
        wait_until_written: bool,
    },
    Resize {
        rows: u16,
        columns: u16,
    },
    Cut(u8),
    Pause(bool),
    Signal(TerminalSignal),
    Job(u64, Job),
    Release(u64),
    Close,
}

/// The response to one command. Output may arrive between requests and their answers.
#[derive(Serialize, Deserialize)]
pub(crate) enum Report {
    Output(usize),
    Job(u64, Result<JobAnswer, String>),
    Answer(u64, Result<Option<PasteCut>, Failure>),
    Exit(TerminalExit),
    Closed,
}

/// Preserve interruptions and terminal closure separately from system errors.
#[derive(Serialize, Deserialize)]
pub(crate) enum Failure {
    Closed,
    Ended,
    Interrupted,
    System(String),
}

impl Failure {
    /// Reconstructs the error the original terminal caller receives.
    pub(crate) fn write_error(self) -> TerminalWriteError {
        match self {
            Self::Closed => TerminalWriteError::Closed,
            Self::Ended => TerminalWriteError::Ended,
            Self::Interrupted => TerminalWriteError::PasteCut,
            Self::System(error) => TerminalWriteError::Failed(Arc::new(io::Error::other(error))),
        }
    }
}

impl From<TerminalError> for Failure {
    fn from(error: TerminalError) -> Self {
        match error {
            TerminalError::Write(TerminalWriteError::Closed) => Self::Closed,
            TerminalError::Write(TerminalWriteError::Ended) => Self::Ended,
            TerminalError::Write(TerminalWriteError::PasteCut) => Self::Interrupted,
            error => Self::System(describe_error(&error)),
        }
    }
}

/// Serve a newly started PTY until its exit, an explicit close or the disappearance of its owner.
/// In every case close the terminal before releasing its distribution stream.
pub async fn serve(
    terminals: &Terminals,
    terminal: SpawnedTerminal<NoListener>,
    stream: WslStream,
) -> io::Result<()> {
    let (receiver, mut sender) = stream.split();
    let handle = terminal.handle;
    let (answers, pending) = mpsc::channel(8);
    let result = tokio::select! {
        Err(error)=read_commands(receiver,terminals,handle,answers)=>Err(error),
        result=send_output(&mut sender,terminal.output,pending)=>result,
    };
    terminals.close(handle).await.map_err(io::Error::other)?;
    sender.reply(&result?).await
}

async fn send_output(
    sender: &mut WslSender,
    mut output: TerminalOutput,
    mut replies: mpsc::Receiver<Report>,
) -> io::Result<Report> {
    loop {
        tokio::select! {
            Some(reply)=replies.recv()=>if matches!(reply,Report::Closed){return Ok(reply);}else{sender.reply(&reply).await?;},
            event=output.next()=>match event{
                Some(TerminalEvent::Output(bytes))=>{
                    let bytes=output.coalesce(bytes);
                    sender.reply(&Report::Output(bytes.len())).await?;
                    sender.write_all(&bytes).await?;
                }
                Some(TerminalEvent::Exit(exit))=>return Ok(Report::Exit(exit)),
                None=>return Err(io::Error::other("The terminal stopped before its exit.")),
            }
        }
    }
}

async fn read_commands(
    mut receiver: WslReceiver,
    terminals: &Terminals,
    handle: TerminalHandle,
    replies: mpsc::Sender<Report>,
) -> io::Result<()> {
    // A full input queue must still admit interrupt keys, paste cuts and resizes.
    let mut pending = FuturesUnordered::new();
    let mut active: Option<(u64, Arc<ShellConsole>)> = None;
    loop {
        // A completed write may overtake a partly read frame. Keep that read alive.
        let (id, command) = {
            let next = receiver.read_reply::<(u64, Command)>();
            tokio::pin!(next);
            loop {
                tokio::select! {
                    biased;
                    Some(reply)=pending.next()=>{
                        replies.send(reply).await.map_err(io::Error::other)?;
                    }
                    frame=&mut next=>break frame?,
                }
            }
        };
        if matches!(command, Command::Close) {
            replies
                .send(Report::Closed)
                .await
                .map_err(io::Error::other)?;
            return Ok(());
        }
        // The owner may release a command after the shell has already accepted another.
        // A delayed check or escalation must never attach to that later command.
        if let Command::Release(previous) = command {
            if active
                .as_ref()
                .is_some_and(|(current, _)| *current == previous)
            {
                active = None;
            }
            continue;
        }
        let console = if let Command::Job(number, ref job) = command {
            if matches!(job, Job::Agent) {
                active = Some((number, Arc::new(ShellConsole::default())));
            }
            active
                .as_ref()
                .filter(|(current, _)| *current == number)
                .map(|(_, console)| Arc::clone(console))
        } else {
            None
        };
        let bytes = if let Command::Write { length, .. } = &command {
            if *length > sidekicks_platforms::wsl::MAX_FRAME_BYTES {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "the terminal write exceeded its frame",
                ));
            }
            let mut bytes = vec![0; *length];
            receiver.read_exact(&mut bytes).await?;
            Bytes::from(bytes)
        } else {
            Bytes::new()
        };
        pending.push(apply(terminals, handle, id, command, bytes, console));
    }
}

async fn apply(
    terminals: &Terminals,
    handle: TerminalHandle,
    id: u64,
    command: Command,
    bytes: Bytes,
    console: Option<Arc<ShellConsole>>,
) -> Report {
    let result = async {
        match command {
            Command::Job(_, job) => {
                let Some(console) = console else {
                    return Ok(Report::Job(
                        id,
                        Err("the shell command has ended".to_owned()),
                    ));
                };
                let result = terminals
                    .job(handle, job, &console)
                    .await
                    .map_err(|error| describe_error(&error));
                return Ok(Report::Job(id, result));
            }
            Command::Write {
                part: Some(part), ..
            } => {
                terminals
                    .queue_paste_part(handle, bytes, part)?
                    .taken()
                    .await?
            }
            Command::Write {
                wait_until_written: true,
                ..
            } => terminals.entry(handle)?.control.write(bytes).await?,
            Command::Write { .. } => terminals.queue_write(handle, bytes)?.taken().await?,
            Command::Signal(signal) => terminals.kill(handle, signal).await?,
            Command::Cut(key) => {
                return Ok(Report::Answer(
                    id,
                    terminals
                        .cut_paste(handle, key)
                        .await
                        .map(Some)
                        .map_err(Failure::from),
                ));
            }
            Command::Resize { rows, columns } => terminals.resize(handle, rows, columns).await?,
            Command::Pause(true) => terminals.pause(handle)?,
            Command::Pause(false) => terminals.resume(handle)?,
            Command::Release(_) | Command::Close => {}
        }
        Ok::<_, TerminalError>(Report::Answer(id, Ok(None)))
    }
    .await;
    result.unwrap_or_else(|error| Report::Answer(id, Err(Failure::from(error))))
}
