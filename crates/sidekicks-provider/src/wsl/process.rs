//! A provider process attached to one stream of the distribution server. A stream end owns
//! the whole child tree, even while startup is blocked or the host is canceled.

use std::io::{self, Write as _};
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use secrecy::{ExposeSecret as _, SecretString};
use serde::{Deserialize, Serialize};
use sidekicks_contracts::place::WslPlace;
use sidekicks_platforms::wsl::{self, WslReceiver, WslSender, WslStream};
use sidekicks_platforms::{
    ChildEnd, ChildExit, ChildTree, Spawner, check_private_run_folder,
    create_missing_private_folders, read_child_exit, read_stderr_left_at_exit,
    read_stdout_left_at_exit, secret_pipe, wrap_leading_child_command,
};
use tokio::io::{AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _, DuplexStream};
use tokio::process::{ChildStderr, ChildStdin, ChildStdout, Command};
use tokio::sync::watch;
use tokio::time::{Instant, timeout_at};
use tokio_util::sync::CancellationToken;
use tokio_util::task::AbortOnDropHandle;

use super::command::GuestExecutable;
use super::{GuestHome, Request};
use crate::child_ending::ChildEnds;
use crate::command::channel::guest::ChildRegistration;
use crate::driver::child_records::DaemonChildRecords;
use crate::driver::command_sandbox::StepCommands;
use crate::driver::command_sandbox::stdio::StdioSandbox;
use crate::start_lock::{ServiceStartLock, check_and_clear_socket};

const LAUNCH_TIMEOUT: Duration = Duration::from_secs(30);
const CHUNK: usize = 64 * 1024;
const STOP_GRACE: Duration = Duration::from_secs(5);

/// A document written in the distribution and kept only for the lifetime of its child.
#[derive(Serialize, Deserialize)]
pub struct GuestFile {
    /// The argument introducing the document's generated private path.
    pub flag: String,
    /// The contents, never passed on the command line.
    pub document: String,
}

/// How the host selected a command's distribution.
pub enum GuestLaunch<'a> {
    /// A provider selected on this home, with its own private environment.
    Provider(&'a GuestHome),
    /// An independently configured tool, resolved on the distribution's search path.
    Tool(&'a WslPlace),
}

/// A child with a complete environment built by its driver. No host variables are inherited.
#[derive(Serialize, Deserialize)]
pub struct GuestCommand {
    /// A Linux executable path or a command the distribution resolves on its PATH.
    pub program: PathBuf,
    /// Literal arguments. No command shell is involved.
    pub arguments: Vec<String>,
    /// The process environment with account paths in their Linux form.
    pub environment: Vec<(String, String)>,
    /// The session's working folder inside this distribution.
    pub working_folder: PathBuf,
    /// Private files appended to the argument list in order.
    pub files: Vec<GuestFile>,
}

/// The host end of a provider launch. Dropping the wait handle ends the stream and its child.
pub struct GuestChild {
    /// The process id inside this distribution.
    pub process_id: u32,
    /// Identifies this specific pinned launch to the guest command channel.
    pub key: uuid::Uuid,
    /// The child's input. Closing it gives the provider a graceful EOF.
    pub input: DuplexStream,
    /// Standard output in order.
    pub output: DuplexStream,
    /// Standard error in order.
    pub error: DuplexStream,
    /// Stop or kill requests for the provider.
    pub ends: Arc<ChildEnds>,
    /// Completes after the guest relays both pipes' buffered output at exit.
    pub exit: AbortOnDropHandle<io::Result<ChildExit>>,
    release_start_lock: CancellationToken,
}

/// A vacant service socket on a private stream that holds the distribution's start lock.
pub struct GuestVacancy(pub(super) WslStream, pub(super) GuestExecutable);

/// Explicit acknowledgement that a service is ready to take connections. A failed start
/// never releases the reservation ahead of its child's cleanup.
pub struct GuestStart(CancellationToken);

// Drop the tree before releasing the reservation, including on failed delivery from the
// spawner. The guest can release early only after the host has confirmed startup.
struct GuestProcess {
    tree: ChildTree,
    start_lock: Option<ServiceStartLock>,
    _files: Vec<tempfile::NamedTempFile>,
}

#[derive(Serialize, Deserialize)]
enum Input {
    Write(usize),
    Close,
    ReleaseStartLock,
    Stop,
    Kill,
}

#[derive(Serialize, Deserialize)]
enum Output {
    Stdout(usize),
    Stderr(usize),
    Exit {
        code: i64,
        number: Option<i32>,
        name: Option<String>,
    },
}

impl GuestVacancy {
    /// Launches only through the stream that observed the vacancy.
    pub async fn launch(self, command: GuestCommand) -> io::Result<(GuestChild, GuestStart)> {
        let child = launch_on_stream(self.0, Some(self.1), command, None).await?;
        let started = GuestStart(child.release_start_lock.clone());
        Ok((child, started))
    }
}

impl GuestStart {
    /// Allows other clients to start once this service is ready.
    pub fn confirm(self) {
        self.0.cancel();
    }
}

/// Starts a child. A pasted token travels on the open private channel to an inherited pipe in
/// the distribution, never in arguments, in a stored request or as an environment value.
pub async fn launch(
    spawner: &Spawner,
    target: GuestLaunch<'_>,
    command: GuestCommand,
    secret: Option<(&str, &SecretString)>,
) -> io::Result<GuestChild> {
    let (target, roots, selected) = match target {
        GuestLaunch::Provider(home) => (
            super::GuestTarget::Selected(home),
            Some(home.roots()),
            Some(home.selected_program()?),
        ),
        GuestLaunch::Tool(place) if secret.is_none() => {
            (super::GuestTarget::Current(place), None, None)
        }
        GuestLaunch::Tool(_) => return Err(io::ErrorKind::InvalidInput.into()),
    };
    let stream = target.open(spawner, &Request::Launch { roots }).await?;
    launch_on_stream(stream, selected, command, secret).await
}

async fn launch_on_stream(
    mut stream: WslStream,
    selected: Option<GuestExecutable>,
    command: GuestCommand,
    secret: Option<(&str, &SecretString)>,
) -> io::Result<GuestChild> {
    tokio::time::timeout(LAUNCH_TIMEOUT, async {
        // Send no environment, settings or sign-in data until this guest confirms
        // the original roots and selected program on this same stream.
        if let Some(selected) = selected {
            if selected.program.as_os_str() != command.program.as_os_str() {
                return Err(io::ErrorKind::InvalidInput.into());
            }
            stream.reply(&selected).await?;
            stream.read_reply::<()>().await?;
        }
        stream.reply(&command).await?;
        stream
            .reply(&secret.map(|(variable, value)| (variable, value.expose_secret())))
            .await?;
        receive_child(stream).await
    })
    .await?
}

/// Attaches the host to the guest's child. Fails if the guest refused the launch or
/// disconnected before it returned the process identity.
pub async fn receive_child(mut stream: WslStream) -> io::Result<GuestChild> {
    let (process_id, key) = stream.read_reply::<(u32, uuid::Uuid)>().await?;
    let (receiver, sender) = stream.split();
    let (input, to_child) = tokio::io::duplex(CHUNK);
    let (output, from_child) = tokio::io::duplex(CHUNK);
    let (error, from_error) = tokio::io::duplex(CHUNK);
    let (ends, requests) = ChildEnds::new();
    let release_start_lock = CancellationToken::new();
    let release = release_start_lock.clone();
    let exit = AbortOnDropHandle::new(tokio::spawn(async move {
        let shutdown = wait_for_forced_close(requests.clone());
        let relay = async {
            let reading = read_output(receiver, from_child, from_error);
            tokio::pin!(reading);
            tokio::select! {
                biased;
                result = &mut reading => result,
                failed = relay_input(sender, to_child, requests, release) => {
                    // The guest can close its request half with the complete reply still queued.
                    tokio::time::timeout(wsl::CALL_DEADLINE, reading).await.unwrap_or(failed)
                }
            }
        };
        tokio::select! {
            biased;
            result = relay => result,
            () = shutdown => Err(io::ErrorKind::TimedOut.into()),
        }
    }));
    Ok(GuestChild {
        process_id,
        key,
        input,
        output,
        error,
        ends: Arc::new(ends),
        exit,
        release_start_lock,
    })
}

/// Starts a protected helper using this distribution's driver. A closed stream ends
/// the whole tree by dropping the last stop handle, even during the launch handshake.
pub async fn serve_sandboxed_stdio(
    mut stream: WslStream,
    driver: &dyn StepCommands,
    spawner: &Spawner,
    records: &Arc<dyn DaemonChildRecords>,
) -> io::Result<()> {
    let sandbox = stream.read_reply::<StdioSandbox>().await?;
    let mut child = sandbox
        .launch(driver, spawner, records, ChildRegistration::new)
        .await?;
    stream
        .reply(&(child.process_id, child.registration.key()))
        .await?;
    let (mut receiver, sender) = stream.split();
    let input = async {
        let mut stdin = Some(child.input);
        let mut start_lock = None;
        let mut bytes = vec![0; CHUNK];
        loop {
            tokio::select! {
                result = &mut child.exit => return result.map_err(io::Error::other)?,
                end = read_input(&mut receiver, &mut stdin, &mut bytes, &mut start_lock) => {
                    child.ends.ask(end?);
                }
            }
        }
    };
    write_output(sender, child.output, child.error, child.registration, input).await
}

// Stop and kill travel behind input on the same stream. If a blocked pipe or send window
// prevents delivery, dropping both halves resets the stream and cancels the guest's owner.
async fn wait_for_forced_close(mut ends: watch::Receiver<Option<ChildEnd>>) {
    const REAP_GRACE: Duration = Duration::from_secs(2);
    if ends.changed().await.is_ok() && *ends.borrow_and_update() == Some(ChildEnd::Stop) {
        tokio::select! {
            () = tokio::time::sleep(STOP_GRACE) => {}
            _ = ends.changed() => {}
        }
    }
    tokio::time::sleep(REAP_GRACE).await;
}

async fn relay_input(
    mut sender: WslSender,
    mut input: DuplexStream,
    mut ends: watch::Receiver<Option<ChildEnd>>,
    release: CancellationToken,
) -> io::Result<ChildExit> {
    let mut bytes = vec![0; CHUNK];
    let mut is_open = true;
    let mut has_caller = true;
    let mut released = false;
    loop {
        let request = tokio::select! {
            biased;
            changed = ends.changed(), if has_caller => {
                has_caller = changed.is_ok();
                match *ends.borrow_and_update() {
                    Some(ChildEnd::Stop) if has_caller => Input::Stop,
                    _ => Input::Kill,
                }
            }
            () = release.cancelled(), if !released => {
                released = true;
                Input::ReleaseStartLock
            }
            read = input.read(&mut bytes), if is_open => match read? {
                0 => { is_open = false; Input::Close }
                count => Input::Write(count),
            },
            else => std::future::pending().await,
        };
        sender.reply(&request).await?;
        if let Input::Write(count) = request {
            sender.write_all(&bytes[..count]).await?;
        }
    }
}

async fn read_output(
    mut receiver: WslReceiver,
    mut output: DuplexStream,
    mut error: DuplexStream,
) -> io::Result<ChildExit> {
    let mut bytes = vec![0; CHUNK];
    loop {
        let (target, size) = match receiver.read_reply::<Output>().await? {
            Output::Stdout(size) => (&mut output, size),
            Output::Stderr(size) => (&mut error, size),
            Output::Exit { code, number, name } => {
                return Ok(ChildExit {
                    exit_code: code,
                    signal_number: number,
                    signal_name: name,
                });
            }
        };
        let chunk = bytes.get_mut(..size).ok_or(io::ErrorKind::InvalidData)?;
        receiver.read_exact(chunk).await?;
        if let Err(error) = target.write_all(chunk).await
            && error.kind() != io::ErrorKind::BrokenPipe
        {
            return Err(error);
        }
    }
}

pub(super) async fn serve(
    spawner: &Spawner,
    mut stream: WslStream,
    is_provider: bool,
    reservation: Option<(PathBuf, ServiceStartLock)>,
) -> io::Result<()> {
    let expected = if is_provider {
        let selected = stream.read_reply::<GuestExecutable>().await?;
        let selected = tokio::task::spawn_blocking(move || {
            selected.check()?;
            Ok::<_, io::Error>(selected)
        })
        .await??;
        stream.reply(&()).await?;
        Some(selected)
    } else {
        None
    };
    let launch = stream.read_reply::<GuestCommand>().await?;
    if let Some(selected) = &expected
        && launch.program.as_os_str() != selected.program.as_os_str()
    {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let secret = stream
        .read_reply::<Option<(String, String)>>()
        .await?
        .map(|(name, value)| (name, SecretString::from(value)));
    let private = wsl::guest_folders(spawner)?.data.join("private");
    let cancel = CancellationToken::new();
    let _guard = cancel.clone().drop_guard();
    let spawning = async {
        if let Some((socket, held)) = &reservation
            && check_and_clear_socket(socket, held, None).await?
        {
            return Err(io::ErrorKind::AddrInUse.into());
        }
        let hold = reservation.as_ref().map(|(_, held)| Arc::downgrade(held));
        spawner
            .run(move || {
                if cancel.is_cancelled() {
                    return Err(io::ErrorKind::Interrupted.into());
                }
                let program = if launch.program.is_absolute() {
                    launch.program
                } else {
                    let name = launch.program.to_str().ok_or(io::ErrorKind::InvalidInput)?;
                    sidekicks_platforms::find_executables(
                        name,
                        &launch.environment,
                        &launch.working_folder,
                        &[],
                    )
                    .next()
                    .ok_or(io::ErrorKind::NotFound)?
                };
                let mut command = Command::new(program);
                command
                    .args(launch.arguments)
                    .env_clear()
                    .envs(launch.environment)
                    .current_dir(launch.working_folder)
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped());
                let mut files = Vec::new();
                for file in launch.files {
                    create_missing_private_folders(&private)?;
                    check_private_run_folder(&private).map_err(io::Error::other)?;
                    let mut stored = tempfile::Builder::new()
                        .suffix(".json")
                        .tempfile_in(&private)?;
                    stored.write_all(file.document.as_bytes())?;
                    command.arg(file.flag).arg(stored.path());
                    files.push(stored);
                }
                let spawn = |command| {
                    if let Some(selected) = &expected {
                        selected.check()?;
                    }
                    if cancel.is_cancelled() {
                        return Err(io::ErrorKind::Interrupted.into());
                    }
                    wrap_leading_child_command(command, std::process::id()).spawn()
                };
                let start_lock = hold
                    .map(|lock| lock.upgrade().ok_or(io::ErrorKind::Interrupted))
                    .transpose()?;
                let mut child = match secret {
                    Some((name, value)) => secret_pipe()
                        .ok_or(io::ErrorKind::Unsupported)?
                        .spawn_with_secret(
                            command,
                            &name,
                            value.expose_secret().as_bytes(),
                            spawn,
                        )?,
                    None => spawn(command)?,
                };
                let process_id = child.id();
                let stdin = child.stdin().take().expect("piped input");
                let stdout = child.stdout().take().expect("piped output");
                let stderr = child.stderr().take().expect("piped errors");
                // A canceled spawner request drops the whole tree, including descendants.
                let tree = ChildTree::from_process(child);
                let id =
                    process_id.ok_or_else(|| io::Error::other("provider exited at startup"))?;
                let child = GuestProcess {
                    tree,
                    start_lock,
                    _files: files,
                };
                Ok::<_, io::Error>((child, id, stdin, stdout, stderr))
            })
            .await?
    };
    let (child, process_id, stdin, stdout, stderr) = tokio::select! {
        biased;
        ended = super::wait_for_end(&mut stream) => return ended,
        spawned = spawning => spawned?,
    };
    drop(reservation);
    let provider = ChildRegistration::new(process_id)?;
    stream.reply(&(process_id, provider.key())).await?;
    let (receiver, sender) = stream.split();
    write_output(
        sender,
        stdout,
        stderr,
        provider,
        own_child(child, receiver, stdin),
    )
    .await
}

async fn own_child(
    mut child: GuestProcess,
    mut receiver: WslReceiver,
    stdin: ChildStdin,
) -> io::Result<ChildExit> {
    let tree = &mut child.tree;
    let mut stdin = Some(stdin);
    let mut bytes = vec![0; CHUNK];
    let mut kill_at = None;
    loop {
        let request = tokio::select! {
            status = tree.wait_for_exit() => {
                status?;
                break;
            }
            result = read_input(&mut receiver, &mut stdin, &mut bytes, &mut child.start_lock) => {
                result?
            }
            () = async {
                if let Some(deadline) = kill_at {
                    tokio::time::sleep_until(deadline).await;
                } else {
                    std::future::pending().await
                }
            } => ChildEnd::Kill,
        };
        match request {
            ChildEnd::Stop => {
                tree.ask_tree_to_stop().await?;
                kill_at = Some(Instant::now() + STOP_GRACE);
            }
            ChildEnd::Kill => break,
        }
    }
    tree.end_tree().await?;
    Ok(read_child_exit(&tree.wait().await?, None))
}

async fn read_input(
    receiver: &mut WslReceiver,
    stdin: &mut Option<impl AsyncWrite + Unpin>,
    bytes: &mut [u8],
    start_lock: &mut Option<ServiceStartLock>,
) -> io::Result<ChildEnd> {
    loop {
        match receiver.read_reply::<Input>().await? {
            Input::Close => drop(stdin.take()),
            Input::ReleaseStartLock => drop(start_lock.take().ok_or(io::ErrorKind::InvalidData)?),
            Input::Stop => return Ok(ChildEnd::Stop),
            Input::Kill => return Ok(ChildEnd::Kill),
            Input::Write(size) => {
                let chunk = bytes.get_mut(..size).ok_or(io::ErrorKind::InvalidData)?;
                receiver.read_exact(chunk).await?;
                if let Some(writer) = &mut *stdin
                    && let Err(error) = writer.write_all(chunk).await
                    && error.kind() != io::ErrorKind::BrokenPipe
                {
                    return Err(error);
                }
            }
        }
    }
}

async fn write_output(
    mut sender: WslSender,
    mut output: ChildStdout,
    mut error: ChildStderr,
    registration: ChildRegistration,
    waiting: impl Future<Output = io::Result<ChildExit>>,
) -> io::Result<()> {
    // Release the launch and its authority at reap, even if the host has stopped reading.
    let waiting = async {
        let exit = waiting.await?;
        drop(registration);
        Ok::<_, io::Error>((exit, Instant::now() + wsl::CALL_DEADLINE))
    };
    tokio::pin!(waiting);
    let mut out = vec![0; CHUNK];
    let mut err = vec![0; CHUNK];
    let mut has_output = true;
    let mut has_error = true;
    let ((exit, deadline), (out, err)) = loop {
        let writing = tokio::select! {
            result = &mut waiting => break (result?, read_final_output(output, error).await?),
            read = output.read(&mut out), if has_output => match read? {
                0 => { has_output = false; continue; }
                size => write_chunks(&mut sender, Output::Stdout, &out[..size]),
            },
            read = error.read(&mut err), if has_error => match read? {
                0 => { has_error = false; continue; }
                size => write_chunks(&mut sender, Output::Stderr, &err[..size]),
            },
        };
        // Keep servicing stop and kill under backpressure. Once a frame has started, finish it
        // before sending anything else. A timeout fails the stream instead of appending an exit.
        tokio::pin!(writing);
        tokio::select! {
            biased;
            result = &mut waiting => {
                let (exit, deadline) = result?;
                let buffered = read_final_output(output, error).await?;
                timeout_at(deadline, writing).await??;
                break ((exit, deadline), buffered);
            }
            written = &mut writing => written?,
        }
    };

    timeout_at(deadline, async {
        write_chunks(&mut sender, Output::Stdout, &out).await?;
        write_chunks(&mut sender, Output::Stderr, &err).await?;
        sender
            .reply(&Output::Exit {
                code: exit.exit_code,
                number: exit.signal_number,
                name: exit.signal_name,
            })
            .await
    })
    .await?
}

// Collect both pipes before waiting for transport capacity. A descendant that kept a pipe
// open cannot delay the exit, and overflow fails the stream instead of reporting partial output.
async fn read_final_output(
    mut output: ChildStdout,
    mut error: ChildStderr,
) -> io::Result<(Vec<u8>, Vec<u8>)> {
    const LEFT_AT_EXIT: usize = 1024 * 1024;
    let mut out = Vec::new();
    let mut err = Vec::new();
    read_stdout_left_at_exit(&mut output, &mut out, LEFT_AT_EXIT)
        .await
        .map_err(io::Error::other)?;
    read_stderr_left_at_exit(&mut error, &mut err, LEFT_AT_EXIT)
        .await
        .map_err(io::Error::other)?;
    Ok((out, err))
}

async fn write_chunks(
    sender: &mut WslSender,
    message: fn(usize) -> Output,
    bytes: &[u8],
) -> io::Result<()> {
    for chunk in bytes.chunks(CHUNK) {
        sender.reply(&message(chunk.len())).await?;
        sender.write_all(chunk).await?;
    }
    Ok(())
}
