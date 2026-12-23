//! The guest end of the private stdio channel. There is no listening address. Closing the
//! control stream ends every operation, including one whose caller stopped reading its output.

use std::future::poll_fn;
use std::io;
use std::path::Path;
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use h2::server;
use http::{Method, Response};
use serde_json::Value;
use sidekicks_contracts::daemon::data::DAEMON_DATA_FOLDER_NAME;
use sidekicks_contracts::jsonrpc::negotiation::CURRENT_PROTOCOL_VERSION;
use sidekicks_contracts::release_manifest::ReleaseVersion;
use tokio::io::{AsyncWriteExt as _, join, stdin, stdout};
use tokio::sync::oneshot;
use tokio::sync::watch;
use tokio::task::JoinSet;
use tokio::time::{sleep, timeout};

use super::{
    CONNECTION_WINDOW, CONTROL, Control, FRAME_BUDGET, GuestFolders, MOUNT_FOLDER, OBSERVE,
    READY_PREFIX, Ready, STREAM_WINDOW, WslStream, invalid_data,
};
use crate::{LoginEnvironment, Spawner, StopRequest, real_path};

// Each guest process runs one connection. A background listener can receive local work
// without a new foreground request arriving from the host.
static LOCAL_CLIENTS: LazyLock<watch::Sender<usize>> = LazyLock::new(|| watch::Sender::new(0));

/// Keeps the distribution running while a listener serves a local request.
#[must_use = "the request counts as foreground work only while its hold lives"]
pub struct GuestRequestHold(());

/// Counts one local request until its hold drops.
pub fn hold_guest_request() -> GuestRequestHold {
    LOCAL_CLIENTS.send_modify(|count| *count += 1);
    GuestRequestHold(())
}

impl Drop for GuestRequestHold {
    fn drop(&mut self) {
        LOCAL_CLIENTS.send_modify(|count| *count -= 1);
    }
}

const IDLE_EXIT: Duration = Duration::from_mins(10);

/// Whether a guest home has the private name assigned to an isolated Windows installation.
pub fn is_isolated_home(home: &Path) -> bool {
    home.to_str()
        .and_then(|path| path.strip_prefix(super::ISOLATED_HOME_PREFIX))
        .is_some_and(|id| {
            id.len() == super::ISOLATED_ID_LENGTH && id.bytes().all(|byte| byte.is_ascii_hexdigit())
        })
}

/// The CLI can identify the guest even after the stopped host has unmounted its data.
pub(crate) fn runtime_data(executable: &Path) -> Option<&Path> {
    executable
        .ancestors()
        .nth(3)
        .filter(|folder| folder.ends_with("runtime"))?
        .parent()
        .filter(|folder| folder.ends_with(DAEMON_DATA_FOLDER_NAME))
}

/// Identifies the guest data folder by the running binary's immutable runtime path.
pub fn runtime_folders() -> io::Result<GuestFolders> {
    if !cfg!(target_os = "linux") || std::env::var_os("WSL_DISTRO_NAME").is_none() {
        return Err(io::Error::other(
            "the WSL server must run inside a Linux distribution",
        ));
    }
    let executable = std::env::current_exe()?;
    let data = runtime_data(&executable)
        .ok_or_else(|| invalid_data("the WSL server is outside its runtime"))?;
    let home = data
        .parent()
        .and_then(Path::to_str)
        .ok_or_else(|| invalid_data("no WSL service home"))?;
    let mounted_data = data.join(MOUNT_FOLDER);
    if real_path(&mounted_data)? != mounted_data || !mounted_data.is_dir() {
        return Err(invalid_data(
            "the WSL data mount does not name its private folder",
        ));
    }
    #[cfg(target_os = "linux")]
    {
        use crate::linux::mount_info::{MOUNT_INFO_PATH, mount_holding};

        let table = std::fs::read_to_string(MOUNT_INFO_PATH)?;
        if !mount_holding(&table, &mounted_data).is_some_and(|entry| {
            entry.mount_point == mounted_data && matches!(entry.file_system_type, "9p" | "drvfs")
        }) {
            return Err(invalid_data("the Windows data folder is not mounted"));
        }
    }
    Ok(GuestFolders {
        login: super::login_home(home).into(),
        data: data.to_owned(),
        mounted_data,
    })
}

/// Associates the guest's captured login environment and storage with its one child spawner.
pub fn prepare_guest(
    spawner: &Spawner,
    folders: GuestFolders,
    environment: LoginEnvironment,
) -> io::Result<()> {
    spawner
        .distributions
        .guest
        .set((folders, environment))
        .map_err(|_duplicate| io::Error::other("the WSL guest is already initialized"))
}

/// The login environment available to guest child launches. Fails outside the guest.
pub fn guest_environment(spawner: &Spawner) -> io::Result<&LoginEnvironment> {
    spawner
        .distributions
        .guest
        .get()
        .map(|(_, environment)| environment)
        .ok_or_else(|| io::Error::other("no WSL login environment"))
}

/// The local storage and the private mount. Fails outside the guest.
pub fn guest_folders(spawner: &Spawner) -> io::Result<&GuestFolders> {
    spawner
        .distributions
        .guest
        .get()
        .map(|(folders, _)| folders)
        .ok_or_else(|| io::Error::other("no WSL data folders"))
}

/// Runs a single guest connection, dispatching each operation concurrently with the connection
/// driver so even a request larger than a stream window keeps making progress.
pub async fn serve<F, T>(release: ReleaseVersion, dispatch: F) -> io::Result<()>
where
    F: Fn(String, Value, WslStream) -> T + Send + Sync + 'static,
    T: Future<Output = io::Result<()>> + Send + 'static,
{
    let mut stop = StopRequest::listen()?;
    let mut output = stdout();
    let ready = serde_json::to_string(&Ready {
        protocol_version: CURRENT_PROTOCOL_VERSION.to_owned(),
        release,
        pid: std::process::id(),
    })
    .map_err(invalid_data)?;
    output
        .write_all(format!("{READY_PREFIX}{ready}\n").as_bytes())
        .await?;
    output.flush().await?;

    let handshake = server::Builder::new()
        .initial_window_size(STREAM_WINDOW)
        .initial_connection_window_size(CONNECTION_WINDOW)
        .data_frame_budget(FRAME_BUDGET)
        .max_local_error_reset_streams(None)
        .handshake(join(stdin(), output));
    let mut connection = tokio::select! {
        () = stop.requested() => return Ok(()),
        result = timeout(super::READY_DEADLINE, handshake) => result?.map_err(io::Error::other)?,
    };
    let dispatch = Arc::new(dispatch);
    let mut tasks: JoinSet<(bool, io::Result<()>)> = JoinSet::new();
    let mut foreground = 0_usize;
    let (start, incoming) = oneshot::channel();
    let mut start = Some(start);
    let control = read_control(incoming);
    tokio::pin!(control);
    let mut clients = LOCAL_CLIENTS.subscribe();
    let idle = sleep(IDLE_EXIT);
    tokio::pin!(idle);
    loop {
        tokio::select! {
            () = stop.requested() => return Ok(()),
            () = &mut idle, if foreground == 0 && *clients.borrow() == 0 => {
                if !clients.has_changed().expect("the process owns the client count") {
                    return Ok(());
                }
            }
            changed = clients.changed() => {
                changed.expect("the process owns the client count");
                idle.as_mut().reset(tokio::time::Instant::now() + IDLE_EXIT);
            }
            command = &mut control => {
                let mut stream = command?;
                tasks.abort_all();
                stream.shutdown().await?;
                connection.graceful_shutdown();
                timeout(Duration::from_secs(2), poll_fn(|context| connection.poll_closed(context)))
                    .await?.map_err(io::Error::other)?;
                return Ok(());
            }
            completed = tasks.join_next(), if !tasks.is_empty() => {
                let (observing, result) = completed
                    .ok_or_else(|| io::Error::other("the WSL task set ended"))?
                    .map_err(io::Error::other)?;
                if let Err(error) = result {
                    tracing::warn!(
                        error = &error as &dyn std::error::Error, "a WSL operation ended early"
                    );
                }
                if !observing {
                    foreground -= 1;
                    if foreground == 0 {
                        idle.as_mut().reset(tokio::time::Instant::now() + IDLE_EXIT);
                    }
                }
            }
            received = connection.accept() => {
                let Some((request, mut respond)) = received.transpose().map_err(io::Error::other)? else {
                    return Ok(());
                };
                let service = request.uri().path().strip_prefix('/').unwrap_or_default().to_owned();
                let observing = request.uri().query() == Some(OBSERVE);
                if request.method() != Method::POST || service.is_empty()
                    || service.contains('/') || request.uri().host() != Some("wsl")
                    || (request.uri().query().is_some() && (!observing || service == CONTROL))
                    || (service == CONTROL) != start.is_some() {
                    return Err(invalid_data("unexpected WSL request"));
                }
                let body = respond.send_response(Response::new(()), false).map_err(io::Error::other)?;
                let mut stream = WslStream::new(request.into_body(), body);
                if service == CONTROL {
                    start.take().ok_or_else(|| invalid_data("duplicate WSL control stream"))?
                        .send(stream).map_err(|_closed| io::ErrorKind::BrokenPipe)?;
                    continue;
                }
                foreground += usize::from(!observing);
                let handle = Arc::clone(&dispatch);
                tasks.spawn(async move {
                    let completion = stream.completion();
                    let operation = async {
                        let arguments = timeout(super::CALL_DEADLINE, stream.read_reply()).await??;
                        handle(service, arguments, stream).await
                    };
                    let result = tokio::select! {
                        result = operation => result,
                        canceled = completion.canceled() => return (observing, canceled),
                    };
                    (observing, completion.finish(result).await)
                });
            }
        }
    }
}

// The connection keeps polling while HTTP/2 assigns the control stream its first write window.
async fn read_control(incoming: oneshot::Receiver<WslStream>) -> io::Result<WslStream> {
    let mut stream = timeout(super::READY_DEADLINE, incoming)
        .await?
        .map_err(io::Error::other)?;
    let process = tokio::task::spawn_blocking(|| {
        crate::pin_running_process(std::process::id())?
            .ok_or_else(|| invalid_data("could not pin the WSL server"))?
            .record()
    })
    .await
    .map_err(io::Error::other)??
    .ok_or_else(|| invalid_data("the WSL server has no process identity"))?;
    stream.reply(&process).await?;
    let Control::Stop = stream.read_reply().await?;
    Ok(stream)
}

/// Ends only the recorded server launched from this WSL runtime. A PID reused by another
/// process, including one from a later boot, is never signaled.
pub fn stop_recorded_server(record: &str) -> io::Result<()> {
    #[cfg(target_os = "linux")]
    {
        use sidekicks_contracts::daemon::lifecycle::DAEMON_KILL_GRACE_MS;
        let record: crate::ProcessRecord = serde_json::from_str(record).map_err(invalid_data)?;
        let Some(server) = record.pin()? else {
            return Ok(());
        };
        let Some(command) = crate::linux::read_process_file(record.id(), "cmdline")? else {
            return Ok(());
        };
        if command.is_empty() {
            return Ok(());
        }
        let executable = std::env::current_exe()?;
        let mut words = command
            .strip_suffix(&[0])
            .unwrap_or(&command)
            .split(|byte| *byte == 0);
        if record.id() == std::process::id()
            || words.next() != Some(executable.as_os_str().as_encoded_bytes())
            || words.next() != Some(super::SERVER_MODE.as_bytes())
            || words.next().is_some()
        {
            return Err(invalid_data(
                "the recorded process is not this runtime's WSL server",
            ));
        }
        server.stop_sparing_lasting_sessions(Duration::from_millis(DAEMON_KILL_GRACE_MS))?;
        Ok(())
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = record;
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "the WSL server requires Linux",
        ))
    }
}
