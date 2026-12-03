//! The crash monitor: the `minidump <socket>` mode, a child of the service that writes a dump of
//! the service when it crashes, since a crashed process cannot write its own. The service connects
//! to it in the background, however long its start takes, and attaches the crash handler, which
//! asks the monitor for the dump on a crash; a panic first sends its message and place, which the
//! monitor keeps beside the dump. A dump is written under a temporary name, held locked until it is
//! renamed once whole, so the report builder never reads one half written nor takes it for a
//! leftover. The monitor ends once it has written a dump or its service has gone, or once no
//! service has said it is connected within the monitor's wait: the service says so after the
//! channel's own handshake, since on macOS the monitor's socket accepts a connection before its
//! port is named, and a service that reaches it in between is dropped by the handshake and tries
//! again.

use std::error::Error;
use std::ffi::OsString;
use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{RecvTimeoutError, sync_channel};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use crash_handler::{CrashContext, CrashEventResult, CrashHandler, make_crash_event};
use minidumper::{Client, LoopAction, MinidumpBinary, Server, ServerHandler, SocketName};
use serde::{Deserialize, Serialize};
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_platforms::{
    EntryIdentity, LeftoverSweep, SocketPathEntry, SocketPathRefused,
    check_unix_domain_socket_path, create_held_file, create_private_folder, pin_running_process,
    read_unix_domain_socket_path_entry, rename_replacing, replace_file_atomically,
};
use sidekicks_std::cleanup_failures::CleanupFailures;
use sidekicks_std::error_description::describe_error;
use sidekicks_std::missing_entry::MissingEntry as _;
use sidekicks_std::mutex_lock::lock;
use sidekicks_std::standard_error::write_error_line;
use sidekicks_store::data_folder::data_folder;
use tokio_util::sync::CancellationToken;

/// The word the daemon's own program is started with to run the crash monitor; the socket's path
/// follows it.
pub(crate) const CRASH_MONITOR_MODE: &str = "minidump";

/// The folder of crash dumps in the data folder, the service's and the app's alike.
pub(crate) const CRASH_DUMPS_FOLDER_NAME: &str = "crash-dumps";

/// A finished dump's extension.
pub(crate) const DUMP_EXTENSION: &str = "dmp";

/// The suffix of the panic record kept beside a dump whose crash a panic raised.
pub(crate) const PANIC_RECORD_SUFFIX: &str = ".panic.json";

// The kind of message that carries a panic's record to the monitor.
const PANIC_MESSAGE_KIND: u32 = 1;

// The kind of message the service sends once it is connected: from then on, its disconnect means
// it has gone.
const SERVICE_CONNECTED_MESSAGE_KIND: u32 = 2;

// How long a panic waits for the monitor to take its record before it aborts without it.
const PANIC_RECORD_SEND_BOUND: Duration = Duration::from_secs(2);

// The most bytes a panic's record takes as JSON: under the 64 KiB a message may hold on every
// system the channel runs on.
const PANIC_RECORD_MAX_BYTES: usize = 60 * 1024;

// The suffix of a dump being written.
const DUMP_IN_PROGRESS_SUFFIX: &str = ".partial";

// The start of a monitor socket's name; the process id of the service it serves follows.
const MONITOR_SOCKET_PREFIX: &str = "crash-";

// How often the service tries to reach a monitor that is still starting.
const CONNECT_RETRY_INTERVAL: Duration = Duration::from_millis(100);

// How long the monitor waits for a service to say it is connected before it ends on its own, so
// a monitor whose service was killed between the monitor's bind and its connect does not keep
// running.
const SERVICE_WAIT_BOUND: Duration = Duration::from_secs(20);

// A dump or panic record readable by the person alone.
const CRASH_FILE_MODE: u32 = 0o600;

// Set by the panic hook before the panic's abort. A crash that reaches the crash handler sets no
// flag: the monitor ends only after it has written that crash's dump, so the restart that may
// follow while the service goes down costs a start and loses nothing.
static IS_CRASHING: AtomicBool = AtomicBool::new(false);

/// What a panic said, as the service sends it to the monitor before it aborts: unstripped, since
/// the report builder strips it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct PanicRecord {
    /// The panic's message.
    pub(crate) message: String,
    /// The source file, line and column it was raised at.
    pub(crate) location: String,
}

/// Why the monitor could not serve or be reached.
#[derive(Debug, thiserror::Error)]
pub(crate) enum CrashMonitorError {
    /// The socket's path is past the system's bound.
    #[error("the crash monitor's socket path {} cannot be bound", path.display())]
    SocketPath {
        /// The path.
        path: PathBuf,
        /// Why.
        #[source]
        source: SocketPathRefused,
    },
    /// The socket's path is not text, which the channel names it in.
    #[error("the crash monitor's socket path {} is not text", path.display())]
    SocketPathText {
        /// The path.
        path: PathBuf,
    },
    /// Another entry holds the socket path, or the path could not be inspected.
    #[error("the crash monitor's socket path {} is unavailable", path.display())]
    SocketEntry {
        /// The path.
        path: PathBuf,
        /// Why.
        #[source]
        source: io::Error,
    },
    /// The dumps folder could not be made.
    #[error("the crash dumps folder {} could not be made", path.display())]
    Folder {
        /// The folder.
        path: PathBuf,
        /// The system's failure.
        #[source]
        source: io::Error,
    },
    /// The monitor's server failed, or the service's message to it failed.
    #[error("the crash monitor's channel failed")]
    Channel(#[source] minidumper::Error),
    /// The connect was given up before a monitor answered.
    #[error("the connect to the crash monitor was given up before a monitor answered")]
    ConnectStopped,
    /// The thread that ends a monitor no service connects to could not start.
    #[error("the crash monitor's wait for its service could not start")]
    ServiceWait(#[source] io::Error),
}

/// Why a panic's record did not reach the monitor before the abort.
#[derive(Debug, thiserror::Error)]
pub(crate) enum PanicRecordSendError {
    /// The channel failed.
    #[error("the crash monitor's channel failed")]
    Channel(#[source] minidumper::Error),
    /// The monitor did not take the record within the bound.
    #[error("the crash monitor did not take the panic's record within {0:?}")]
    TimedOut(Duration),
    /// The thread that sends it could not be started.
    #[error("the thread that sends the panic's record could not be started")]
    Thread(#[source] io::Error),
    /// The thread that sends it ended without an answer.
    #[error("the thread that sends the panic's record ended without an answer")]
    Ended,
}

// Writes each dump into the dumps folder, the latest panic record beside it, and ends the monitor
// once its connected service has gone.
struct DumpWriter {
    dumps_folder: PathBuf,
    panic: Mutex<Option<Vec<u8>>>,
    // The dump being written, removed when its write fails.
    writing: Mutex<Option<PathBuf>>,
    // Whether the service has said it is connected; a connection dropped before that is the
    // channel's own handshake failing, which the service retries.
    is_service_connected: Arc<AtomicBool>,
}

/// Runs the `minidump` mode on the argument after the mode's own, the socket's path, writing dumps
/// into the data folder's crash dumps folder. Exits 0 once it ends, 1 with why on standard error
/// when it cannot serve.
pub(crate) fn run_crash_monitor(arguments: &[OsString]) -> ExitCode {
    let [socket_path] = arguments else {
        write_error_line("the crash monitor is started with its socket's path");
        return ExitCode::FAILURE;
    };
    let Some(home) = std::env::home_dir() else {
        write_error_line("the crash monitor cannot find the home folder");
        return ExitCode::FAILURE;
    };
    let dumps_folder = data_folder(&home).join(CRASH_DUMPS_FOLDER_NAME);
    match serve_crash_monitor(Path::new(socket_path), &dumps_folder) {
        Ok(()) => ExitCode::SUCCESS,
        Err(failure) => {
            write_error_line(&format!(
                "the crash monitor stopped: {}",
                describe_error(&failure)
            ));
            ExitCode::FAILURE
        }
    }
}

/// Serves the monitor's socket at `socket_path`, writing each dump into `dumps_folder`, until it
/// has written one, its connected service has gone, or no service has said it is connected within
/// the monitor's wait. Fails when the path or the folder cannot be used, the wait cannot start or
/// the server fails.
pub(crate) fn serve_crash_monitor(
    socket_path: &Path,
    dumps_folder: &Path,
) -> Result<(), CrashMonitorError> {
    let name = socket_name(socket_path)?;
    create_private_folder(dumps_folder).map_err(|source| CrashMonitorError::Folder {
        path: dumps_folder.to_path_buf(),
        source,
    })?;
    // The minidumper server unlinks its path before binding.
    check_monitor_socket_available(socket_path)?;
    let mut server =
        Server::with_name(SocketName::path(name)).map_err(CrashMonitorError::Channel)?;
    let is_service_connected = Arc::new(AtomicBool::new(false));
    let handler = DumpWriter {
        dumps_folder: dumps_folder.to_path_buf(),
        panic: Mutex::new(None),
        writing: Mutex::new(None),
        is_service_connected: Arc::clone(&is_service_connected),
    };
    let is_ended = Arc::new(AtomicBool::new(false));
    end_unless_a_service_connects(is_service_connected, Arc::clone(&is_ended))
        .map_err(CrashMonitorError::ServiceWait)?;
    server
        .run(Box::new(handler), &is_ended, None)
        .map_err(CrashMonitorError::Channel)
}

/// The socket a service with process id `daemon_pid` reaches its monitor at, in its run folder:
/// one per service, since a crashed service's monitor still serves its own while the next starts.
pub(crate) fn crash_monitor_socket_path(run_folder: &Path, daemon_pid: u32) -> PathBuf {
    run_folder.join(format!("{MONITOR_SOCKET_PREFIX}{daemon_pid}"))
}

/// Removes each monitor socket in `run_folder` whose service has ended, as a crashed service's
/// monitor leaves it; this service's and a running one's stay. An entry that cannot be read or
/// removed is logged and left, since a start needs nothing of it.
pub(crate) async fn remove_dead_monitor_sockets(run_folder: &Path) {
    let run_folder = run_folder.to_path_buf();
    if let Err(ended) =
        tokio::task::spawn_blocking(move || remove_dead_monitor_sockets_in(&run_folder)).await
    {
        tracing::warn!(
            error = &ended as &(dyn Error + 'static),
            "the removal of ended services' crash monitor sockets ended before it finished"
        );
    }
}

/// Removes the monitor's socket after its child exits. Other entries at the path are preserved.
/// Fails when the entry cannot be inspected or the socket cannot be removed.
pub(crate) async fn remove_ended_monitor_socket(socket_path: &Path) -> io::Result<()> {
    let socket_path = socket_path.to_path_buf();
    tokio::task::spawn_blocking(move || remove_monitor_socket_file(&socket_path, None))
        .await
        .map_err(io::Error::other)?
}

/// Requires a free monitor path before a new child is launched or binds its socket.
pub(crate) fn check_monitor_socket_available(socket_path: &Path) -> Result<(), CrashMonitorError> {
    let source = match read_unix_domain_socket_path_entry(socket_path) {
        Ok(SocketPathEntry::Absent) => return Ok(()),
        Ok(SocketPathEntry::Socket(_) | SocketPathEntry::NamedPipe | SocketPathEntry::Other) => {
            io::Error::from(io::ErrorKind::AddrInUse)
        }
        Err(source) => source,
    };
    Err(CrashMonitorError::SocketEntry {
        path: socket_path.to_path_buf(),
        source,
    })
}

/// Connects the service to its monitor at `socket_path`, trying again while the monitor starts
/// until `stop` is canceled, and tells the monitor it is connected. Blocking. Fails when the path
/// cannot be used, when `stop` is canceled before a monitor answers, or when the message fails.
pub(crate) fn connect_crash_monitor(
    socket_path: &Path,
    stop: &CancellationToken,
) -> Result<Client, CrashMonitorError> {
    let name = socket_name(socket_path)?;
    loop {
        if stop.is_cancelled() {
            return Err(CrashMonitorError::ConnectStopped);
        }
        match Client::with_name(SocketName::path(name)) {
            Ok(client) => {
                client
                    .send_message(SERVICE_CONNECTED_MESSAGE_KIND, [])
                    .map_err(CrashMonitorError::Channel)?;
                return Ok(client);
            }
            Err(_not_yet) => thread::sleep(CONNECT_RETRY_INTERVAL),
        }
    }
}

/// Marks the service as going down after a panic, before the abort that asks the monitor for a
/// dump, so no new crash monitor is started for a process about to end.
pub(crate) fn mark_crashing() {
    IS_CRASHING.store(true, Ordering::SeqCst);
}

/// Whether the service is going down after a panic.
pub(crate) fn is_crashing() -> bool {
    IS_CRASHING.load(Ordering::SeqCst)
}

/// Attaches the crash handler, which asks the monitor `client` reaches for a dump when the process
/// crashes or aborts, as a panic does. Fails when the system refuses the handler.
#[expect(
    unsafe_code,
    reason = "the crash handler's event is built through its library's one unsafe constructor"
)]
pub(crate) fn attach_crash_handler(
    client: Arc<Client>,
) -> Result<CrashHandler, crash_handler::Error> {
    // SAFETY: the closure runs in the crashed process's handler, where it only sends the dump
    // request over the monitor's already open channel and allocates nothing beyond it, as the
    // library's own example does.
    let on_crash = unsafe {
        make_crash_event(move |context: &CrashContext| {
            CrashEventResult::Handled(client.request_dump(context).is_ok())
        })
    };
    CrashHandler::attach(on_crash)
}

/// Sends `record`, cut under 64 KiB, to the monitor `client` reaches, and waits until the monitor
/// has it, so it is kept beside the dump the abort that follows asks for. The send runs on its own
/// thread and the wait is bounded, so a monitor that hangs never keeps the service from aborting.
/// Fails when the channel fails or the monitor does not answer within the bound.
pub(crate) fn send_panic_record(
    client: &Arc<Client>,
    record: &PanicRecord,
) -> Result<(), PanicRecordSendError> {
    let bytes = panic_record_bytes(record);
    let client = Arc::clone(client);
    send_within(PANIC_RECORD_SEND_BOUND, move || {
        client.send_message(PANIC_MESSAGE_KIND, bytes)?;
        // On macOS messages and dump requests travel apart; the ping makes the message land first.
        client.ping()
    })
}

/// The panic record's path beside the dump at `dump_path`.
pub(crate) fn panic_record_path(dump_path: &Path) -> PathBuf {
    let mut path = dump_path.with_extension("").into_os_string();
    path.push(PANIC_RECORD_SUFFIX);
    PathBuf::from(path)
}

/// The file name of the dump `<stem>.dmp` while it is being written.
pub(crate) fn partial_dump_name(stem: &str) -> String {
    format!("{stem}.{DUMP_EXTENSION}{DUMP_IN_PROGRESS_SUFFIX}")
}

/// Whether `file_name` names a dump while it is being written, `<stem>.dmp.partial`.
pub(crate) fn is_partial_dump_name(file_name: &str) -> bool {
    file_name
        .strip_suffix(DUMP_IN_PROGRESS_SUFFIX)
        .and_then(|name| name.strip_suffix(DUMP_EXTENSION))
        .is_some_and(|stem| stem.ends_with('.'))
}

// `record` as JSON of at most `PANIC_RECORD_MAX_BYTES`: each text is cut at a character boundary,
// by half again while escaping keeps the whole over the bound.
fn panic_record_bytes(record: &PanicRecord) -> Vec<u8> {
    let mut kept = PANIC_RECORD_MAX_BYTES;
    loop {
        let cut = |text: &str| text[..text.floor_char_boundary(kept)].to_owned();
        let bytes = serde_json::to_vec(&PanicRecord {
            message: cut(&record.message),
            location: cut(&record.location),
        })
        .expect("a panic record serializes as JSON");
        if bytes.len() <= PANIC_RECORD_MAX_BYTES {
            return bytes;
        }
        kept /= 2;
    }
}

// Runs `send` on a thread of its own and waits for its answer at most `bound`; a send still
// running past it is left to the abort that follows.
fn send_within(
    bound: Duration,
    send: impl FnOnce() -> Result<(), minidumper::Error> + Send + 'static,
) -> Result<(), PanicRecordSendError> {
    let (answer_sender, answer) = sync_channel(1);
    thread::Builder::new()
        .name("panic-record-send".to_owned())
        .spawn(move || {
            // The wait has given up once no one receives, and has said so itself.
            if let Err(unreceived) = answer_sender.send(send()) {
                drop(unreceived);
            }
        })
        .map_err(PanicRecordSendError::Thread)?;
    match answer.recv_timeout(bound) {
        Ok(sent) => sent.map_err(PanicRecordSendError::Channel),
        Err(RecvTimeoutError::Timeout) => Err(PanicRecordSendError::TimedOut(bound)),
        Err(RecvTimeoutError::Disconnected) => Err(PanicRecordSendError::Ended),
    }
}

// The socket path as the channel names it: checked for the system's bound and held in text.
fn socket_name(socket_path: &Path) -> Result<&str, CrashMonitorError> {
    check_unix_domain_socket_path(socket_path).map_err(|source| CrashMonitorError::SocketPath {
        path: socket_path.to_path_buf(),
        source,
    })?;
    socket_path
        .to_str()
        .ok_or_else(|| CrashMonitorError::SocketPathText {
            path: socket_path.to_path_buf(),
        })
}

impl ServerHandler for DumpWriter {
    /// Makes the dump's file, held locked until the dump is finished and the file closed, with its
    /// name checked after the lock, which closes the instant between create and lock where a crash
    /// pass could remove it.
    fn create_minidump_file(&self) -> Result<(File, PathBuf), io::Error> {
        let created = create_held_file(|| {
            let path = self
                .dumps_folder
                .join(partial_dump_name(&mint_uuid_v7().to_string()));
            let file = sidekicks_platforms::create_new_file(&path, CRASH_FILE_MODE)?;
            Ok((file, path))
        });
        let (file, path) = match created {
            Ok(created) => created,
            Err(failure) => {
                // The monitor has no log, so minidumper's own report of the failure reaches no one.
                write_error_line(&format!(
                    "the crash dump's file could not be made: {}",
                    describe_error(&failure)
                ));
                return Err(io::Error::new(failure.failure.kind(), failure));
            }
        };
        *lock(&self.writing) = Some(path.clone());
        Ok((file, path))
    }

    fn on_minidump_created(&self, result: Result<MinidumpBinary, minidumper::Error>) -> LoopAction {
        match result {
            Ok(dump) => {
                if let Err(failure) = self.finish_dump(&dump) {
                    write_error_line(&format!(
                        "the crash dump could not be finished: {}",
                        describe_error(&failure)
                    ));
                }
            }
            Err(failure) => {
                let writing = lock(&self.writing).take();
                let removal_failures = writing
                    .into_iter()
                    .filter_map(|path| remove_leftover(&path));
                let failure = CleanupFailures::new(
                    failure,
                    removal_failures.collect(),
                    "the crash dump's write",
                );
                write_error_line(&format!(
                    "the crash dump could not be written: {}",
                    describe_error(&failure)
                ));
            }
        }
        LoopAction::Exit
    }

    fn on_message(&self, kind: u32, buffer: Vec<u8>) {
        if kind == PANIC_MESSAGE_KIND {
            *lock(&self.panic) = Some(buffer);
        } else if kind == SERVICE_CONNECTED_MESSAGE_KIND {
            self.is_service_connected.store(true, Ordering::Relaxed);
        }
    }

    fn on_client_disconnected(&self, num_clients: usize) -> LoopAction {
        if num_clients == 0 && self.is_service_connected.load(Ordering::Relaxed) {
            LoopAction::Exit
        } else {
            LoopAction::Continue
        }
    }
}

impl DumpWriter {
    // Flushes the dump, writes the panic record beside it, and renames the dump into place; a dump
    // that cannot be finished is removed with the record written for it, a failed removal kept
    // beside the cause.
    fn finish_dump(&self, dump: &MinidumpBinary) -> Result<(), CleanupFailures<io::Error>> {
        let finished = dump.path.with_extension("");
        let record_path = panic_record_path(&finished);
        let mut is_record_written = false;
        let placed = dump
            .file
            .sync_all()
            .and_then(|()| {
                let panic = lock(&self.panic).take();
                match panic {
                    Some(record) => {
                        replace_file_atomically(
                            &record_path,
                            &record,
                            CRASH_FILE_MODE,
                            LeftoverSweep::Swept,
                        )
                        .map_err(io::Error::other)?;
                        is_record_written = true;
                        Ok(())
                    }
                    None => Ok(()),
                }
            })
            .and_then(|()| rename_replacing(&dump.path, &finished));
        let Err(failure) = placed else {
            // Unlocked at once, since Windows locks out a crash pass's read until then and may
            // release a lock left to the close late; the dump is finished and the close releases
            // the lock anyway, so a failed unlock is only told.
            if let Err(failure) = dump.file.unlock() {
                write_error_line(&format!(
                    "the finished crash dump could not be unlocked: {}",
                    describe_error(&failure)
                ));
            }
            return Ok(());
        };
        let leftovers = [
            Some(dump.path.as_path()),
            is_record_written.then_some(&*record_path),
        ];
        let removal_failures = leftovers.into_iter().flatten().filter_map(remove_leftover);
        Err(CleanupFailures::new(
            failure,
            removal_failures.collect(),
            "the crash dump's finish",
        ))
    }
}

// Removes a file a failed dump left, answering the removal's failure; one already gone is no
// failure.
fn remove_leftover(path: &Path) -> Option<io::Error> {
    std::fs::remove_file(path).none_if_missing().err()
}

// Sets `is_ended` once the monitor's wait passes with no service connected, on a thread of its own,
// so a monitor whose service was killed between reaching it and saying so does not outlive it.
fn end_unless_a_service_connects(
    is_service_connected: Arc<AtomicBool>,
    is_ended: Arc<AtomicBool>,
) -> io::Result<()> {
    thread::Builder::new()
        .name("service wait".to_owned())
        .spawn(move || {
            thread::sleep(SERVICE_WAIT_BOUND);
            if !is_service_connected.load(Ordering::Relaxed) {
                is_ended.store(true, Ordering::Relaxed);
            }
        })
        .map(drop)
}

// Removes the ended services' monitor sockets in `run_folder`, on the calling thread.
fn remove_dead_monitor_sockets_in(run_folder: &Path) {
    let entries = match std::fs::read_dir(run_folder) {
        Ok(entries) => entries,
        Err(failure) => {
            log_unremoved_socket(run_folder, &failure);
            return;
        }
    };
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(failure) => {
                log_unremoved_socket(run_folder, &failure);
                continue;
            }
        };
        let Some(service_pid) = entry
            .file_name()
            .to_str()
            .and_then(|name| name.strip_prefix(MONITOR_SOCKET_PREFIX))
            .and_then(|pid| pid.parse::<u32>().ok())
        else {
            continue;
        };
        let path = entry.path();
        if service_pid == std::process::id()
            || path != crash_monitor_socket_path(run_folder, service_pid)
        {
            continue;
        }
        let identity = match read_unix_domain_socket_path_entry(&path) {
            Ok(SocketPathEntry::Socket(identity)) => identity,
            Ok(SocketPathEntry::Absent | SocketPathEntry::NamedPipe | SocketPathEntry::Other) => {
                continue;
            }
            Err(failure) => {
                log_unremoved_socket(&path, &failure);
                continue;
            }
        };
        match pin_running_process(service_pid) {
            Ok(Some(_running)) => {}
            Ok(None) => {
                if let Err(failure) = remove_monitor_socket_file(&path, Some(identity)) {
                    log_unremoved_socket(&path, &failure);
                }
            }
            Err(failure) => log_unremoved_socket(&path, &failure),
        }
    }
}

fn remove_monitor_socket_file(path: &Path, expected: Option<EntryIdentity>) -> io::Result<()> {
    if let SocketPathEntry::Socket(identity) = read_unix_domain_socket_path_entry(path)?
        && expected.is_none_or(|expected| expected == identity)
    {
        return std::fs::remove_file(path).none_if_missing().map(drop);
    }
    Ok(())
}

fn log_unremoved_socket(path: &Path, failure: &io::Error) {
    tracing::warn!(
        path = %path.display(),
        error = failure as &(dyn Error + 'static),
        "an ended service's crash monitor socket could not be removed"
    );
}

#[cfg(test)]
mod tests {
    use std::fs::{self, TryLockError};
    use std::io;
    use std::sync::atomic::AtomicBool;
    use std::sync::mpsc::sync_channel;
    use std::sync::{Arc, Mutex};
    use std::thread;
    use std::time::{Duration, Instant};

    use minidumper::{LoopAction, MinidumpBinary, ServerHandler};
    use rstest::rstest;
    use sidekicks_platforms::{
        CAN_BIND_A_SOCKET_LISTENER, LocalSocketListenerExt as _, bind_socket_listener,
        entry_identity, open_file_identity, replace_socket_link, short_socket_folder,
    };
    use tokio_util::sync::CancellationToken;

    use super::{
        CrashMonitorError, DumpWriter, PANIC_RECORD_MAX_BYTES, PanicRecord, PanicRecordSendError,
        SERVICE_CONNECTED_MESSAGE_KIND, connect_crash_monitor, crash_monitor_socket_path,
        panic_record_bytes, remove_dead_monitor_sockets, send_within, serve_crash_monitor,
    };

    #[test]
    fn the_crash_monitor_preserves_a_file_at_its_socket_path() {
        let scratch = short_socket_folder().expect("a short scratch folder");
        let socket_path = crash_monitor_socket_path(scratch.path(), std::process::id());
        fs::write(&socket_path, b"user file").expect("the socket path holds a file");

        let failure = serve_crash_monitor(&socket_path, scratch.path())
            .expect_err("the monitor refuses the occupied path");

        assert!(matches!(
            failure,
            CrashMonitorError::SocketEntry { source, .. }
                if source.kind() == io::ErrorKind::AddrInUse
        ));
        assert_eq!(
            fs::read(&socket_path).expect("the file is kept"),
            b"user file"
        );
    }

    #[tokio::test]
    async fn the_monitor_sweep_removes_a_stale_socket_and_preserves_files_and_links() {
        if !CAN_BIND_A_SOCKET_LISTENER {
            return;
        }
        let scratch = short_socket_folder().expect("a short scratch folder");
        let mut ended = std::process::Command::new(
            std::env::current_exe().expect("the test program names itself"),
        )
        .args(["--exact", "no-such-test"])
        .stdout(std::process::Stdio::null())
        .spawn()
        .expect("the stand-in service starts");
        let socket_path = crash_monitor_socket_path(scratch.path(), ended.id());
        ended.wait().expect("the stand-in service exits");

        fs::write(&socket_path, b"user file").expect("the socket name holds a file");
        remove_dead_monitor_sockets(scratch.path()).await;
        assert_eq!(
            fs::read(&socket_path).expect("the file is kept"),
            b"user file"
        );

        let target = scratch.path().join("target");
        let mut listener = bind_socket_listener(&target).expect("the target binds");
        listener.do_not_reclaim_name_on_drop();
        drop(listener);
        replace_socket_link(&socket_path, &target).expect("the socket name is now a link");
        remove_dead_monitor_sockets(scratch.path()).await;
        assert_eq!(
            fs::read_link(&socket_path).expect("the link is kept"),
            target
        );

        fs::rename(&target, &socket_path).expect("the socket name now holds the stale socket");
        remove_dead_monitor_sockets(scratch.path()).await;
        assert!(!socket_path.exists(), "the stale socket is removed");
    }

    // A dump's file is one its name names, held locked while it is written, so a crash pass leaves
    // it. A dump whose write fails, as a full disk fails it, and one whose finish fails after its
    // panic record was written, the finished name taken by a folder, leave neither the partial dump
    // nor the record.
    // Killed by the dump's lock dropped, by a file answered under a name that no longer names it,
    // by a failed write that keeps its partial dump, and by a failed finish that keeps the dump or
    // the record it wrote.
    #[rstest]
    #[case::write_fails(false)]
    #[case::finish_fails(true)]
    fn a_failed_dump_leaves_no_file_of_its_own(#[case] is_written: bool) {
        let scratch = tempfile::tempdir().expect("a scratch folder");
        let writer = dump_writer(scratch.path());
        let (file, path) = writer
            .create_minidump_file()
            .expect("the dump's file is made");
        assert_eq!(
            entry_identity(&path).expect("the name reads").identity,
            open_file_identity(&file).expect("the file reads")
        );
        let probe = fs::File::open(&path).expect("the dump's file opens");
        assert!(matches!(probe.try_lock(), Err(TryLockError::WouldBlock)));
        drop(probe);
        let finished = path.with_extension("");
        let written = if is_written {
            fs::create_dir_all(finished.join("inside")).expect("the finished name is taken");
            Ok(MinidumpBinary {
                file,
                path,
                contents: None,
            })
        } else {
            drop(file);
            Err(minidumper::Error::Io(io::Error::from(
                io::ErrorKind::StorageFull,
            )))
        };

        assert!(writer.on_minidump_created(written) == LoopAction::Exit);

        let left: Vec<_> = fs::read_dir(scratch.path())
            .expect("the dumps folder lists")
            .map(|entry| entry.expect("an entry").path())
            .collect();
        let taken = if is_written {
            vec![finished]
        } else {
            Vec::new()
        };
        assert_eq!(left, taken);
    }

    // A connection the channel's handshake drops before the service says it is connected leaves
    // the monitor serving; once the service has said so, its disconnect ends the monitor, while
    // another client's leaves it serving. Killed by an exit on any last disconnect, and by the
    // service's message ignored.
    #[test]
    fn only_the_connected_services_disconnect_ends_the_monitor() {
        let scratch = tempfile::tempdir().expect("a scratch folder");
        let writer = dump_writer(scratch.path());

        let before_connected = writer.on_client_disconnected(0);
        writer.on_message(SERVICE_CONNECTED_MESSAGE_KIND, Vec::new());
        let another_left = writer.on_client_disconnected(1);
        let service_left = writer.on_client_disconnected(0);

        let is_exit = |action: LoopAction| action == LoopAction::Exit;
        assert_eq!(
            [
                is_exit(before_connected),
                is_exit(another_left),
                is_exit(service_left)
            ],
            [false, false, true]
        );
    }

    // A message far past the bound, of characters JSON escapes and characters of several bytes,
    // is cut under 64 KiB at a character boundary and still reads back. Killed by the cap dropped,
    // by a cut at a byte that splits a character, and by a cut that ignores the escaping.
    #[test]
    fn a_panic_record_is_cut_under_64_kib() {
        let message = "\"é\u{1}".repeat(64 * 1024);
        let record = PanicRecord {
            message: message.clone(),
            location: "src/main.rs:1:1".to_owned(),
        };

        let bytes = panic_record_bytes(&record);

        assert!(bytes.len() <= PANIC_RECORD_MAX_BYTES && bytes.len() < 64 * 1024);
        let sent: PanicRecord = serde_json::from_slice(&bytes).expect("the record reads back");
        assert!(!sent.message.is_empty() && message.starts_with(&sent.message));
        assert_eq!(sent.location, record.location);
    }

    // A monitor that never answers holds the panic no longer than the bound. Killed by a wait
    // with no bound, which fails here at the outer wait rather than hanging.
    #[test]
    fn a_hung_monitor_does_not_hold_the_panic_past_the_bound() {
        let bound = Duration::from_millis(100);
        let (outcome_sender, outcome) = sync_channel(1);
        let started = Instant::now();
        thread::spawn(move || {
            let sent = send_within(bound, || {
                loop {
                    thread::park();
                }
            });
            outcome_sender
                .send(sent)
                .expect("the test waits for the outcome");
        });

        let sent = outcome
            .recv_timeout(Duration::from_secs(5))
            .expect("the send gives up within its bound");

        assert!(
            matches!(sent, Err(PanicRecordSendError::TimedOut(_))),
            "{sent:?}"
        );
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    // A connect with no monitor to reach keeps trying until its stop is canceled, then gives up.
    // Killed by a loop that ignores the stop, which with no ceiling of its own never returns.
    #[test]
    fn a_connect_with_no_monitor_gives_up_once_its_stop_is_canceled() {
        let scratch = tempfile::tempdir().expect("a scratch folder");
        let socket_path = crash_monitor_socket_path(scratch.path(), std::process::id());
        let stop = CancellationToken::new();
        let connect_stop = stop.clone();
        let (outcome_sender, outcome) = sync_channel(1);
        thread::spawn(move || {
            outcome_sender
                .send(connect_crash_monitor(&socket_path, &connect_stop))
                .expect("the test waits for the outcome");
        });

        thread::sleep(Duration::from_millis(100));
        stop.cancel();
        let connected = outcome
            .recv_timeout(Duration::from_secs(2))
            .expect("the connect gives up once its stop is canceled");

        assert!(
            matches!(connected, Err(CrashMonitorError::ConnectStopped)),
            "{:?}",
            connected.as_ref().err()
        );
    }

    // A writer no service has reached yet.
    fn dump_writer(dumps_folder: &std::path::Path) -> DumpWriter {
        DumpWriter {
            dumps_folder: dumps_folder.to_path_buf(),
            panic: Mutex::new(Some(b"{}".to_vec())),
            writing: Mutex::new(None),
            is_service_connected: Arc::new(AtomicBool::new(false)),
        }
    }
}
