//! A PTY lives beside its process, in a distribution or a provider sandbox. Binary input
//! and output follow their headers directly, without JSON byte arrays.

use std::io;
use std::sync::Arc;

use bytes::Bytes;
use futures::{StreamExt as _, stream::FuturesUnordered};
use serde::{Deserialize, Serialize};
use sidekicks_platforms::wsl::{WslStream, read_frame, write_frame};
use sidekicks_std::error_description::describe_error;
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _};
use tokio::sync::mpsc;

use crate::foreground::{Job, JobAnswer, ShellConsole};
use crate::raw::NoListener;
use crate::{
    PasteCut, PastePart, SpawnedTerminal, TerminalClose, TerminalError, TerminalEvent,
    TerminalExit, TerminalHandle, TerminalOutput, TerminalSignal, TerminalWriteError, Terminals,
};

/// The terminal stream ends if its owner withdraws permission, even during a blocked write.
pub struct PtyStream {
    /// Frames from the PTY owner.
    pub(crate) receiver: Box<dyn AsyncRead + Unpin + Send>,
    /// Requests to the PTY owner.
    pub(crate) sender: Box<dyn AsyncWrite + Unpin + Send>,
    /// Ends input immediately on loss of authority.
    pub(crate) revoked: futures::future::BoxFuture<'static, ()>,
    /// Finishes the guarded process tree before announcing termination.
    pub(crate) finish: futures::future::BoxFuture<'static, io::Result<()>>,
    /// The protected launcher, for listener attribution in the session's own place only.
    pub(crate) launcher: Option<u32>,
}

impl PtyStream {
    /// Attaches the parent to a sandbox helper. The finish future owns its child guard.
    pub fn protected(
        receiver: Box<dyn AsyncRead + Unpin + Send>,
        sender: Box<dyn AsyncWrite + Unpin + Send>,
        revoked: futures::future::BoxFuture<'static, ()>,
        finish: futures::future::BoxFuture<'static, io::Result<()>>,
        launcher: u32,
    ) -> Self {
        Self {
            receiver,
            sender,
            revoked,
            finish,
            launcher: Some(launcher),
        }
    }
}

impl From<WslStream> for PtyStream {
    fn from(stream: WslStream) -> Self {
        let (receiver, sender) = stream.split();
        Self {
            receiver: Box::new(receiver),
            sender: Box::new(sender),
            revoked: Box::pin(std::future::pending()),
            finish: Box::pin(std::future::ready(Ok(()))),
            launcher: None,
        }
    }
}

/// A request on an open terminal.
#[derive(Serialize, Deserialize)]
pub(crate) enum Command {
    /// Queue the input bytes that follow this frame.
    Write {
        /// Exact byte count to read before the next frame.
        length: usize,
        /// The paste position and bracket mode needed to interrupt this write.
        part: Option<PastePart>,
        /// For ordinary input, wait for the last byte to be written before acknowledging.
        wait_until_written: bool,
    },
    /// Resize the PTY and its screen copy.
    Resize {
        /// Height in character cells.
        rows: u16,
        /// Width in character cells.
        columns: u16,
    },
    /// Cut pending paste input if this key generates a signal. The caller sends the key separately.
    Cut(u8),
    /// Pause output reads when true and resume them when false.
    Pause(bool),
    /// Deliver a signal through the owner of the terminal's program.
    Signal(TerminalSignal),
    /// Operate on the foreground job identified by the shell command number.
    Job(u64, Job),
    /// Drop the observer only if this shell command is still current.
    Release(u64),
    /// End the input stream and close the terminal.
    Close,
}

/// The response to one command. Output may arrive between requests and their answers.
#[derive(Serialize, Deserialize)]
pub(crate) enum Report {
    /// The number of output bytes immediately following this frame.
    Output(usize),
    /// The request ID and result of a foreground job operation.
    Job(u64, Result<JobAnswer, String>),
    /// The request ID and outcome, including the paste decision for a cut.
    Answer(u64, Result<Option<PasteCut>, Failure>),
    /// The terminal's final status after the last output frame.
    Exit(TerminalExit),
    /// The owner closed the terminal on request.
    Closed,
}

/// Preserve interruptions and terminal closure separately from system errors.
#[derive(Serialize, Deserialize)]
pub(crate) enum Failure {
    /// The terminal closed before the write.
    Closed,
    /// The program or its input ended before the write.
    Ended,
    /// An interrupt key cut this part of a paste.
    Interrupted,
    /// The owner's description of another failure, including its causes.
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
            TerminalError::Write(TerminalWriteError::Failed(_))
            | TerminalError::UnknownTerminal(_)
            | TerminalError::Draining
            | TerminalError::Spawn(_)
            | TerminalError::Resize(_)
            | TerminalError::PasteCut(_)
            | TerminalError::Kill(_)
            | TerminalError::Close(_) => Self::System(describe_error(&error)),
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
    let (receiver, sender) = stream.split();
    serve_pipes(terminals, terminal, receiver, sender).await
}

/// Serves a terminal over the sandbox's standard streams. A disconnect closes the PTY.
pub async fn serve_pipes(
    terminals: &Terminals,
    terminal: SpawnedTerminal<NoListener>,
    receiver: impl AsyncRead + Unpin,
    mut sender: impl AsyncWrite + Unpin,
) -> io::Result<()> {
    let handle = terminal.handle;
    let (answers, pending) = mpsc::channel(8);
    let commands = async {
        match read_commands(receiver, terminals, handle, &answers).await {
            Ok(()) => {}
            // Revocation closes input even partway through a write. Discard that write and
            // queue the acknowledgment behind any output frame already being sent.
            Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => {}
            Err(error) => return Err(error),
        }
        answers.send(Report::Closed).await.map_err(io::Error::other)
    };
    let result = tokio::select! {
        Err(error) = commands => Err(error),
        result = send_output(&mut sender, terminal.output, pending) => result,
    };
    let closed = terminals.close(handle).await.map_err(io::Error::other)?;
    // The close request may have overtaken the exit in the output queue.
    let report = match (result?, closed) {
        (Report::Closed, TerminalClose::Exited(exit)) => Report::Exit(exit),
        (Report::Closed, TerminalClose::Unconfirmed) => Report::Exit(TerminalExit::unconfirmed()),
        (report, _) => report,
    };
    write_frame(&mut sender, &report).await?;
    sender.flush().await
}

async fn send_output(
    sender: &mut (impl AsyncWrite + Unpin),
    mut output: TerminalOutput,
    mut replies: mpsc::Receiver<Report>,
) -> io::Result<Report> {
    loop {
        tokio::select! {
            Some(reply) = replies.recv() => {
                if matches!(reply, Report::Closed) {
                    return Ok(reply);
                }
                write_frame(sender, &reply).await?;
            },
            event=output.next()=>match event{
                Some(TerminalEvent::Output(bytes))=>{
                    let bytes=output.coalesce(bytes);
                    write_frame(sender, &Report::Output(bytes.len())).await?;
                    sender.write_all(&bytes).await?;
                }
                Some(TerminalEvent::Exit(exit))=>return Ok(Report::Exit(exit)),
                None=>return Err(io::Error::other("The terminal stopped before its exit.")),
            }
        }
        sender.flush().await?;
    }
}

async fn read_commands(
    mut receiver: impl AsyncRead + Unpin,
    terminals: &Terminals,
    handle: TerminalHandle,
    replies: &mpsc::Sender<Report>,
) -> io::Result<()> {
    // A full input queue must still admit interrupt keys, paste cuts and resizes.
    let mut pending = FuturesUnordered::new();
    let mut active: Option<(u64, Arc<ShellConsole>)> = None;
    loop {
        // A completed write may overtake a partly read frame. Keep that read alive.
        let (id, command) = {
            let next = read_frame::<(u64, Command)>(&mut receiver);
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
                    .await?;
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
