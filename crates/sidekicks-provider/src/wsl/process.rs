//! A provider process attached to one stream of the distribution server. A stream end owns
//! the whole child tree, even while startup is blocked or the host is canceled.

use std::future::{pending, poll_fn, ready};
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
    create_missing_private_folders, is_native_spawn_refusal, read_child_exit,
    read_stderr_left_at_exit, read_stdout_left_at_exit, secret_pipe, wrap_leading_child_command,
};
use tokio::io::{AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _, DuplexStream};
use tokio::process::{ChildStderr, ChildStdin, ChildStdout, Command};
use tokio::sync::watch;
use tokio::time::{Instant, timeout_at};
use tokio_util::sync::CancellationToken;
use tokio_util::task::AbortOnDropHandle;

use super::command::GuestExecutable;
use super::home::HeldLaunchFolders;
use super::read_folder::{GuestLaunchSource, RegisteredFolder};
use super::{GuestHome, Request};
use crate::account::credential_home::home_account;
use crate::account::read_folder::{PrivateSocket, ReadFolderSelection};
use crate::child_ending::ChildEnds;
use crate::command::channel::guest::ChildRegistration;
use crate::driver::child_records::DaemonChildRecords;
use crate::driver::command_sandbox::StepCommands;
use crate::driver::command_sandbox::stdio::StdioSandbox;
use crate::driver::mcp_server::resources::McpServerOpening;
use crate::driver::{ProviderAccountFolders, ProviderDescriptor};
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

/// Evidence retained by the host even if the launch is canceled before the child replies.
pub enum GuestDispatch {
    /// The guest can now start the command.
    Sent,
    /// The guest confirmed that it did not start a child.
    Refused,
}

/// The host's original directory selections, checked after the guest holds its own entries.
#[derive(Default)]
pub struct GuestLaunchCheck<'a> {
    /// A shared credential home and its provider's store layout.
    pub account: Option<(&'a ProviderDescriptor, &'a ProviderAccountFolders)>,
    /// A temporary home or SQLite directory, held from its creation.
    pub temporary: Option<&'a ReadFolderSelection>,
    /// Called synchronously on dispatch and on a definite prelaunch refusal.
    pub progress: Option<&'a mut (dyn FnMut(GuestDispatch) + Send)>,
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

impl GuestCommand {
    /// Keep the guest's resolved interpreter and script ahead of the driver's own arguments.
    pub fn provider(
        start: &sidekicks_platforms::ProgramStart,
        arguments: Vec<String>,
        environment: Vec<(String, String)>,
        working_folder: PathBuf,
        files: Vec<GuestFile>,
    ) -> Self {
        Self {
            program: start.program.clone(),
            arguments: start
                .leading_arguments
                .iter()
                .map(|arg| arg.to_string_lossy().into_owned())
                .chain(arguments)
                .collect(),
            environment,
            working_folder,
            files,
        }
    }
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

enum LaunchTarget<'a> {
    Provider(GuestExecutable),
    Tool(Option<&'a McpServerOpening>),
}

// Drop the tree before releasing the reservation, including on failed delivery from the
// spawner. The guest can release early only after the host has confirmed startup.
struct GuestProcess {
    tree: Option<ChildTree>,
    folder: Option<Arc<RegisteredFolder>>,
    socket: Option<Arc<PrivateSocket>>,
    start_lock: Option<ServiceStartLock>,
    _files: Vec<tempfile::NamedTempFile>,
}

impl Drop for GuestProcess {
    fn drop(&mut self) {
        if self.folder.is_none() && self.socket.is_none() {
            return;
        }
        let folder = self.folder.take();
        let socket = self.socket.take();
        // A lost reply or a canceled relay can drop the only owner before its
        // wait. Hand the same tree to cleanup and release the folder only on reap.
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            // The tree still kills on drop. Without a wait the folder stays on disk.
            return;
        };
        let mut tree = self.tree.take().expect("the guest owns its child");
        drop(runtime.spawn(async move {
            if tree.end_tree().await.is_ok() {
                release_folders(folder, socket);
            }
        }));
    }
}

// Balance dispatch only after a definite refusal or a successful tree reap.
fn release_folders(folder: Option<Arc<RegisteredFolder>>, socket: Option<Arc<PrivateSocket>>) {
    if let Some(folder) = folder {
        folder.reaped();
    }
    if let Some(socket) = socket {
        socket.confirm_end();
    }
}

#[derive(Serialize, Deserialize)]
enum LaunchReply {
    Started(u32, uuid::Uuid),
    Refused(String),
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
    pub async fn launch(
        self,
        command: GuestCommand,
        progress: Option<&mut (dyn FnMut(GuestDispatch) + Send)>,
        cancelled: impl Future<Output = ()>,
    ) -> io::Result<(GuestChild, GuestStart)> {
        let child = launch_on_stream(
            self.0,
            LaunchTarget::Provider(self.1),
            command,
            None,
            GuestLaunchCheck {
                progress,
                ..GuestLaunchCheck::default()
            },
            ready(Ok(())),
            cancelled,
        )
        .await?;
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

/// Starts a configured tool on the distribution's search path. A withdrawn grant
/// cannot send the command or complete its launch after a wait for the guest.
pub async fn launch_tool(
    spawner: &Spawner,
    place: &WslPlace,
    command: GuestCommand,
    opening: Option<&McpServerOpening>,
) -> io::Result<GuestChild> {
    let cancelled = async {
        match opening {
            Some(opening) => opening.cancelled_or_expired().await,
            None => pending().await,
        }
    };
    tokio::pin!(cancelled);
    let stream = tokio::select! {
        biased;
        () = &mut cancelled => return Err(io::ErrorKind::Interrupted.into()),
        stream = super::GuestTarget::Current(place).open(spawner, &Request::LaunchTool) => stream?,
    };
    launch_on_stream(
        stream,
        LaunchTarget::Tool(opening),
        command,
        None,
        GuestLaunchCheck::default(),
        ready(Ok(())),
        cancelled,
    )
    .await
}

/// Starts a provider after the guest confirms the home and executable and the caller's
/// final account check succeeds. A pasted token travels on the private channel to an
/// inherited pipe in the distribution. Cancellation wins until the last frame is sent.
/// After dispatch, wait for the launch receipt even if cancellation arrives.
pub async fn launch_checked<'a>(
    source: impl Into<GuestLaunchSource<'a>>,
    home: &GuestHome,
    command: GuestCommand,
    secret: Option<(&str, &SecretString)>,
    check: GuestLaunchCheck<'_>,
    before_dispatch: impl Future<Output = io::Result<()>>,
    cancelled: impl Future<Output = ()>,
) -> io::Result<GuestChild> {
    let selected = home.selected_program()?;
    let mounted = match check.account {
        Some((provider, folders)) => Some((
            provider.provider_id(),
            home_account(&folders.configuration_folder)?,
        )),
        None => None,
    };
    if let Some(folder) = check.temporary
        && home.host_path(folder.path()) != folder.host_path()
    {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let request = Request::Launch {
        roots: home.roots(),
        mounted,
        temporary: check.temporary.map(Into::into),
    };
    tokio::pin!(cancelled);
    let stream = tokio::select! {
        biased;
        () = &mut cancelled => return Err(io::ErrorKind::Interrupted.into()),
        result = source.into().open(home, &request) => result?,
    };
    launch_on_stream(
        stream,
        LaunchTarget::Provider(selected),
        command,
        secret,
        check,
        before_dispatch,
        cancelled,
    )
    .await
}

async fn launch_on_stream(
    mut stream: WslStream,
    target: LaunchTarget<'_>,
    command: GuestCommand,
    secret: Option<(&str, &SecretString)>,
    mut check: GuestLaunchCheck<'_>,
    before_dispatch: impl Future<Output = io::Result<()>>,
    cancelled: impl Future<Output = ()>,
) -> io::Result<GuestChild> {
    tokio::time::timeout(LAUNCH_TIMEOUT, async {
        tokio::pin!(cancelled);
        let (selected, opening) = match target {
            LaunchTarget::Provider(selected) => (Some(selected), None),
            LaunchTarget::Tool(opening) => (None, opening),
        };
        let frames = async {
            let prepare = async {
                // Confirm the original roots and selected program before sending
                // the environment, settings or sign-in data.
                if let Some(selected) = selected {
                    if !selected.matches(&command) {
                        return Err(io::ErrorKind::InvalidInput.into());
                    }
                    stream.reply(&selected).await?;
                    stream.read_reply::<()>().await?;
                }
                if let Some(temporary) = check.temporary {
                    temporary.verify().await?;
                }
                if let Some((_, account)) = check.account {
                    account.verify().await.map_err(io::Error::from)?;
                }
                before_dispatch.await?;
                stream.reply(&command).await
            };
            tokio::select! {
                biased;
                () = &mut cancelled => return Err(io::ErrorKind::Interrupted.into()),
                result = prepare => result?,
            }
            let secret = secret.map(|(variable, value)| (variable, value.expose_secret()));
            if let Some(opening) = opening {
                opening.check().map_err(io::Error::other)?;
            }
            tokio::select! {
                biased;
                () = &mut cancelled => return Err(io::ErrorKind::Interrupted.into()),
                result = stream.reply(&secret) => result,
            }
        };
        if let Some(opening) = opening {
            // A stream can stall halfway through either frame. Recheck ownership
            // before the first byte and each time the transport becomes writable.
            tokio::pin!(frames);
            let mut checking = None;
            poll_fn(|context| {
                let check = checking.get_or_insert_with(|| Box::pin(opening.verify()));
                std::task::ready!(check.as_mut().poll(context)).map_err(io::Error::other)?;
                checking = None;
                frames.as_mut().poll(context)
            })
            .await?;
        } else {
            frames.await?;
        }
        // The guest requires the entire final frame, including an explicit absent secret.
        // Record its handoff before the next wait, even if the caller then times out.
        if let Some(progress) = &mut check.progress {
            progress(GuestDispatch::Sent);
        }
        match stream.read_reply().await? {
            LaunchReply::Started(process_id, key) => Ok(attach_child(stream, process_id, key)),
            LaunchReply::Refused(reason) => {
                if let Some(progress) = check.progress {
                    progress(GuestDispatch::Refused);
                }
                Err(io::Error::other(reason))
            }
        }
    })
    .await?
}

/// Attaches the host to the guest's child. Fails if the guest refused the launch or
/// disconnected before it returned the process identity.
pub async fn receive_child(mut stream: WslStream) -> io::Result<GuestChild> {
    let (process_id, key) = stream.read_reply::<(u32, uuid::Uuid)>().await?;
    Ok(attach_child(stream, process_id, key))
}

fn attach_child(stream: WslStream, process_id: u32, key: uuid::Uuid) -> GuestChild {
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
    GuestChild {
        process_id,
        key,
        input,
        output,
        error,
        ends: Arc::new(ends),
        exit,
        release_start_lock,
    }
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
    folders: Option<HeldLaunchFolders>,
    reservation: Option<(PathBuf, ServiceStartLock)>,
    socket: Option<Arc<PrivateSocket>>,
) -> io::Result<()> {
    let expected = if let Some(folders) = folders {
        let selected = stream.read_reply::<GuestExecutable>().await?;
        let selection = tokio::task::spawn_blocking(move || {
            drop(folders.verify()?);
            selected.check()?;
            Ok::<_, io::Error>((folders, selected))
        })
        .await??;
        stream.reply(&()).await?;
        Some(selection)
    } else {
        None
    };
    let private = wsl::guest_folders(spawner)?.data.join("private");
    let launch = stream.read_reply::<GuestCommand>().await?;
    let secret = stream
        .read_reply::<Option<(String, String)>>()
        .await?
        .map(|(name, value)| (name, SecretString::from(value)));
    let cancel = CancellationToken::new();
    let _guard = cancel.clone().drop_guard();
    let spawning = async {
        if let Some((socket, held)) = &reservation {
            match check_and_clear_socket(socket, held, None).await {
                Ok(false) => {}
                Ok(true) => return Ok(Err(io::ErrorKind::AddrInUse.into())),
                Err(error) => return Ok(Err(error)),
            }
        }
        let hold = reservation.as_ref().map(|(_, held)| Arc::downgrade(held));
        spawner
            .run(move || {
                if cancel.is_cancelled() {
                    return Err(io::ErrorKind::Interrupted.into());
                }
                if let Some((folders, selected)) = &expected {
                    if !selected.matches(&launch) {
                        return Err(io::ErrorKind::InvalidData.into());
                    }
                    if !launch.files.is_empty() {
                        drop(folders.verify()?);
                    }
                } else if secret.is_some() {
                    return Err(io::ErrorKind::InvalidInput.into());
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
                    let folder = if let Some((folders, selected)) = &expected {
                        let folder = folders.verify()?;
                        selected.check()?;
                        folder
                    } else {
                        None
                    };
                    if let Some(socket) = &socket {
                        socket.dispatch()?;
                    }
                    if cancel.is_cancelled() {
                        if let Some(socket) = &socket {
                            socket.confirm_end();
                        }
                        return Err(io::ErrorKind::Interrupted.into());
                    }
                    if let Some(folder) = &folder {
                        folder.dispatch();
                    }
                    // Only the direct spawn can prove an exec refusal. A wrapper
                    // or pipe setup failure can follow a successful launch.
                    let mut refused = false;
                    let started = wrap_leading_child_command(command, std::process::id())
                        .spawn_with(|native| {
                            native.spawn().inspect_err(|error| {
                                refused = is_native_spawn_refusal(error);
                            })
                        });
                    match started {
                        Err(error) if refused => {
                            release_folders(folder, socket);
                            Err(error)
                        }
                        attempted => Ok(attempted.map(|child| (child, folder, socket))),
                    }
                };
                let start_lock = hold
                    .map(|lock| lock.upgrade().ok_or(io::ErrorKind::Interrupted))
                    .transpose()?;
                let attempted = match secret {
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
                Ok::<_, io::Error>(attempted.map(|(mut child, folder, socket)| {
                    let process_id = child.id();
                    let stdin = child.stdin().take().expect("piped input");
                    let stdout = child.stdout().take().expect("piped output");
                    let stderr = child.stderr().take().expect("piped errors");
                    // A canceled spawner request drops the whole tree, including descendants.
                    let child = GuestProcess {
                        tree: Some(ChildTree::from_process(child)),
                        folder,
                        socket,
                        start_lock,
                        _files: files,
                    };
                    (child, process_id, stdin, stdout, stderr)
                }))
            })
            .await
    };
    // A lost spawner reply or missing process id cannot establish that spawn failed.
    // Only the job's own checks or a definite native refusal prove no child ran.
    let spawned = tokio::select! {
        biased;
        ended = super::wait_for_end(&mut stream) => return ended,
        spawned = spawning => spawned?,
    };
    drop(reservation);
    let (child, process_id, stdin, stdout, stderr) = match spawned {
        Ok(attempted) => attempted?,
        Err(error) => return stream.reply(&LaunchReply::Refused(error.to_string())).await,
    };
    let process_id = process_id.ok_or_else(|| io::Error::other("provider exited at startup"))?;
    let provider = ChildRegistration::new(process_id)?;
    stream
        .reply(&LaunchReply::Started(process_id, provider.key()))
        .await?;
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
    let tree = child.tree.as_mut().expect("the guest owns its child");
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
    release_folders(child.folder.take(), child.socket.take());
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
