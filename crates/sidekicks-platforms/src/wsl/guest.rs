//! The guest end of the private stdio channel. There is no listening address. Closing the
//! control stream ends every operation, including one whose caller stopped reading its output.

use std::collections::HashMap;
use std::future::poll_fn;
use std::io::{self, Read as _};
use std::path::Path;
use std::sync::{Arc, LazyLock, Mutex, PoisonError};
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
use tokio_util::sync::CancellationToken;

use super::stream::{AwaitPublisher, PUBLISHER, PUBLISHER_VERSION};
use super::{
    CONNECTION_WINDOW, CONTROL, Control, FRAME_BUDGET, GuestFolders, MARKER_PREFIX, MOUNT_FOLDER,
    MountProof, OBSERVE, Operation, READY_PREFIX, Ready, STREAM_WINDOW, WslStream, invalid_data,
};
use crate::{HeldFolder, LoginEnvironment, Spawner, StopRequest, real_path};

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

/// Hold both storage roots for the lifetime of this guest. Fail outside a mounted runtime.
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
    let folders = GuestFolders {
        login: super::login_home(home).into(),
        data: data.to_owned(),
        local_root: Arc::new(HeldFolder::open(data)?),
        mounted_root: Arc::new(HeldFolder::open(&mounted_data)?),
        mounted_data,
    };
    folders.verify()?;
    Ok(folders)
}

impl GuestFolders {
    /// Select a folder under this guest's original Windows mount on a disk
    /// worker. Between full verifications, check the opened directory's mount
    /// and the retained root's name without rereading the entire mount table.
    /// Fail on a link, a mount crossing or a detached or replaced store.
    pub fn open_mounted_folder(&self, path: &Path) -> io::Result<HeldFolder> {
        self.mounted_root.require_named_entry(&self.mounted_data)?;
        let folder = HeldFolder::open_stored(&self.mounted_data, path)?;
        #[cfg(target_os = "linux")]
        if folder.mount_id()? != self.mounted_root.mount_id()? {
            return Err(invalid_data("the WSL data mounts changed"));
        }
        self.mounted_root.require_named_entry(&self.mounted_data)?;
        Ok(folder)
    }

    /// Recheck the original open directories and their mounts on a disk worker.
    /// Reject a moved runtime, an overmount or a replacement under the same name.
    pub fn verify(&self) -> io::Result<()> {
        if runtime_data(&std::env::current_exe()?) != Some(self.data.as_path())
            || real_path(&self.mounted_data)? != self.mounted_data
        {
            return Err(invalid_data("the WSL data folders changed"));
        }
        self.local_root.require_named_entry(&self.data)?;
        self.mounted_root.require_named_entry(&self.mounted_data)?;
        #[cfg(target_os = "linux")]
        {
            use crate::linux::mount_info::{checked_mount_table, mount_holding};

            let local = self.local_root.mount_id()?;
            let mounted = self.mounted_root.mount_id()?;
            let table = checked_mount_table()?;
            if !mount_holding(&table, &self.data).is_some_and(|entry| entry.id == local)
                || !mount_holding(&table, &self.mounted_data).is_some_and(|entry| {
                    entry.id == mounted
                        && entry.mount_point == self.mounted_data
                        && matches!(entry.file_system_type, "9p" | "drvfs")
                })
            {
                return Err(invalid_data("the WSL data mounts changed"));
            }
        }
        Ok(())
    }

    fn mount_proof(&self, name: &str) -> io::Result<MountProof> {
        if !name.strip_prefix(MARKER_PREFIX).is_some_and(|suffix| {
            !suffix.is_empty() && suffix.bytes().all(|byte| byte.is_ascii_alphanumeric())
        }) {
            return Err(invalid_data("invalid mount check name"));
        }
        self.verify()?;
        let (mut marker, facts) = self
            .mounted_root
            .open_isolated_file(&self.mounted_data, Path::new(name))?
            .ok_or_else(|| invalid_data("the Windows mount check file is missing"))?;
        #[cfg(target_os = "linux")]
        if crate::linux::mount_info::descriptor_mount_id(&marker)?
            != self.mounted_root.mount_id()?
        {
            return Err(invalid_data("the mount check file is on another mount"));
        }
        let mut proof = MountProof::default();
        if facts.size != proof.len() as u64 {
            return Err(invalid_data("unexpected mount check file size"));
        }
        marker.read_exact(&mut proof)?;
        self.verify()?;
        Ok(proof)
    }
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
/// Authenticate this spawner's held mount during the private control handshake.
pub async fn serve<F, T>(release: ReleaseVersion, spawner: &Spawner, dispatch: F) -> io::Result<()>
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
    let mut tasks: JoinSet<(bool, Option<u32>, io::Result<()>)> = JoinSet::new();
    // Stream IDs are unique on this authenticated connection. Register each
    // publisher before acknowledging its headers and keep no completion log.
    let publishers = Arc::new(Mutex::new(HashMap::<u32, CancellationToken>::new()));
    let mut foreground = 0_usize;
    let (start, incoming) = oneshot::channel();
    let mut start = Some(start);
    let control = read_control(incoming, guest_folders(spawner)?.clone());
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
                let (observing, publisher, result) = completed
                    .ok_or_else(|| io::Error::other("the WSL task set ended"))?
                    .map_err(io::Error::other)?;
                if let Some(id) = publisher {
                    let done = publishers.lock().unwrap_or_else(PoisonError::into_inner)
                        .remove(&id).expect("this stream registered a publisher");
                    done.cancel();
                }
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
                let Some((request, mut respond)) = received.transpose().map_err(io::Error::other)?
                else {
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
                let mut response = Response::new(());
                let mut publisher = None;
                if service != CONTROL && !observing && request.headers().get(PUBLISHER)
                    .is_some_and(|value| value == PUBLISHER_VERSION)
                {
                    let id = request.body().stream_id().as_u32();
                    publishers.lock().unwrap_or_else(PoisonError::into_inner)
                        .insert(id, CancellationToken::new());
                    publisher = Some(id);
                    response.headers_mut().insert(
                        PUBLISHER, http::HeaderValue::from_static(PUBLISHER_VERSION)
                    );
                }
                let body = match respond.send_response(response, false) {
                    Ok(body) => body,
                    // A reset before the response can surface as an invalid
                    // stream state. The connection driver owns channel errors.
                    Err(error) if service != CONTROL => {
                        if let Some(id) = publisher {
                            publishers.lock().unwrap_or_else(PoisonError::into_inner).remove(&id);
                        }
                        tracing::warn!(
                            error = &error as &dyn std::error::Error,
                            "the WSL request closed before dispatch"
                        );
                        continue;
                    }
                    Err(error) => return Err(io::Error::other(error)),
                };
                let mut stream = WslStream::new(request.into_body(), body);
                if service == CONTROL {
                    start.take().ok_or_else(|| invalid_data("duplicate WSL control stream"))?
                        .send(stream).map_err(|_closed| io::ErrorKind::BrokenPipe)?;
                    continue;
                }
                foreground += usize::from(!observing);
                let handle = Arc::clone(&dispatch);
                let active = Arc::clone(&publishers);
                tasks.spawn(async move {
                    let completion = stream.completion();
                    let operation = async {
                        let arguments = timeout(super::CALL_DEADLINE, stream.read_reply()).await??;
                        if service == AwaitPublisher::SERVICE {
                            let wait: AwaitPublisher = serde_json::from_value(arguments)?;
                            if !observing || wait.0 >= stream.id() {
                                return Err(invalid_data("invalid WSL publisher"));
                            }
                            let done = active.lock().unwrap_or_else(PoisonError::into_inner)
                                .get(&wait.0).cloned();
                            if let Some(done) = done {
                                done.cancelled().await;
                            }
                            return stream.reply(&wait).await;
                        }
                        handle(service, arguments, stream).await
                    };
                    // Dropping a dispatch future cannot cancel a blocking file
                    // call. Wait for it even if the peer reset this one stream.
                    let result = tokio::select! {
                        result = operation => result,
                        canceled = completion.canceled(), if publisher.is_none() =>
                            return (observing, publisher, canceled),
                    };
                    (observing, publisher, completion.finish(result).await)
                });
            }
        }
    }
}

// The connection keeps polling while HTTP/2 assigns the control stream its first write window.
async fn read_control(
    incoming: oneshot::Receiver<WslStream>,
    folders: GuestFolders,
) -> io::Result<WslStream> {
    let mut stream = timeout(super::READY_DEADLINE, incoming)
        .await?
        .map_err(io::Error::other)?;
    let marker: String = timeout(super::READY_DEADLINE, stream.read_reply()).await??;
    let proof = tokio::task::spawn_blocking(move || {
        let process = crate::pin_running_process(std::process::id())?
            .ok_or_else(|| invalid_data("could not pin the WSL server"))?
            .record()?
            .ok_or_else(|| invalid_data("the WSL server has no process identity"))?;
        Ok::<_, io::Error>((process, folders.mount_proof(&marker)?))
    })
    .await
    .map_err(io::Error::other)??;
    stream.reply(&proof).await?;
    let Control::Stop = stream.read_reply().await?;
    Ok(stream)
}

/// Ends only the recorded server launched from this WSL runtime. A PID reused by another
/// process, including one from a later boot, is never signaled.
pub fn stop_recorded_server(record: &str) -> io::Result<()> {
    #[cfg(target_os = "linux")]
    {
        use std::ffi::OsStr;

        use sidekicks_contracts::daemon::lifecycle::DAEMON_KILL_GRACE_MS;

        use crate::linux::process_start::matches_process_arguments;

        let record: crate::ProcessRecord = serde_json::from_str(record).map_err(invalid_data)?;
        let Some(server) = record.pin()? else {
            return Ok(());
        };
        let executable = std::env::current_exe()?;
        let expected = [executable.as_os_str(), OsStr::new(super::SERVER_MODE)];
        let Some(matches) = matches_process_arguments(&server, &expected)? else {
            return Ok(());
        };
        if server.id() == std::process::id() || !matches {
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
