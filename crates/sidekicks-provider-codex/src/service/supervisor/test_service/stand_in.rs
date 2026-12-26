//! The stand-in Codex service a test program runs as itself: the `codex` script a service starts,
//! which runs one of the test program's own tests, that test's body, which records its launch,
//! listens and answers as Codex does, records each request and ends once the test program that
//! wrote the script ends, the resolver that runs it on each home with a record of its own, what a
//! test reads of those records and of a home's whole tree, the guard that ends every launch a test
//! leaves running, and the two kinds of service one daemon starts on it side by side.

#[cfg(test)]
use std::collections::BTreeMap;
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

#[cfg(test)]
use futures::future::BoxFuture;
use serde::{Deserialize, Serialize};
#[cfg(test)]
use sidekicks_platforms::ProgramStart;
use sidekicks_platforms::hang_up::listen_for_hang_up;
use sidekicks_platforms::{
    CAN_BIND_A_SOCKET_LISTENER, CAN_LINK_A_SOCKET, LeftoverSweep, LocalSocketListenerExt as _,
    ProcessRecord, bind_socket_listener, pin_running_process, replace_file_atomically,
    replace_socket_link, short_socket_folder,
};
use sidekicks_provider::driver::child_records::DaemonChildRecords;
#[cfg(test)]
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::daemon_stop::{DaemonStopIntent, daemon_stop_deadline};
use sidekicks_provider::runtime_binding::test_store::test_provider_account_id;
#[cfg(test)]
use sidekicks_provider::spawned_version::ResolvedProviderExecutable;
use tempfile::TempDir;

use super::{
    StandInReplies, TestCodexProgram, UnheardEvents, answer_as_codex_service,
    codex_folder_environment, test_codex_service_dependencies,
};
use crate::lifecycle::CODEX_SERVICE_STARTUP_TIMEOUT;
use crate::service::home::{CodexHomeKind, CodexServiceHome};
use crate::service::registry::{
    CODEX_CAPABILITY_READ_FOLDER, CodexServiceRegistry, OneHome, home_socket_path,
};
#[cfg(test)]
use crate::service::supervisor::CodexProgramResolver;

/// The executable test entry the stand-in script starts for this crate's own services.
#[cfg(test)]
pub(crate) const APP_SERVER_STAND_IN: &str =
    "service::supervisor::test_service::stand_in::an_app_server_stand_in";

/// The Codex home a stand-in service serves, as Codex reads it.
pub(crate) const CODEX_HOME_NAME: &str = "CODEX_HOME";

/// Set for a stand-in that ignores the hang-up, as a service still finishing its replies does;
/// only a test's program sets it.
pub(crate) const HANG_UP_IGNORED_NAME: &str = "SIDEKICKS_TEST_HANG_UP_IGNORED";

/// Set for a stand-in that, hung up, answers on for this many milliseconds and then ends, as a
/// service finishing its replies does; only a test's program sets it.
pub(crate) const HANG_UP_GRACE_NAME: &str = "SIDEKICKS_TEST_HANG_UP_GRACE_MS";

/// The folder stand-ins keep each resumed conversation's writer in, so one refuses to resume a
/// conversation another still running writes, as Codex does; only a test's program sets it.
pub(crate) const CONVERSATION_WRITERS_NAME: &str = "SIDEKICKS_TEST_CONVERSATION_WRITERS";

/// Set for a stand-in that stops writing a conversation once a connection unsubscribes from it,
/// as Codex unloads an idle conversation no client holds; only a test's program sets it.
pub(crate) const WRITER_LET_GO_NAME: &str = "SIDEKICKS_TEST_WRITER_LET_GO";

/// Set for a stand-in that ignores the stop it is asked, as a service that hangs does, so only a
/// kill ends it; only a test's program sets it.
pub(crate) const STOP_IGNORED_NAME: &str = "SIDEKICKS_TEST_STOP_IGNORED";

/// The file a stand-in's script keeps its last start's arguments in, one to a line.
pub(crate) const LAUNCH_ARGUMENTS_FILE: &str = "codex-arguments";

/// The file a stand-in appends each request it is sent to, whole and one to a line; only a test's
/// program sets it.
pub(crate) const REQUEST_RECORD_NAME: &str = "SIDEKICKS_TEST_REQUEST_RECORD";

/// The reply a stand-in answers a config read with, as JSON text; only a test's program sets it.
pub(crate) const CONFIG_READ_REPLY_NAME: &str = "SIDEKICKS_TEST_CONFIG_READ_REPLY";

/// The saved login a stand-in writes on request in its own home.
pub(crate) const SAVED_LOGIN_NAME: &str = "SIDEKICKS_TEST_SAVED_LOGIN";

/// The one turn a stand-in lists on every conversation it resumes, as JSON text; only a test's
/// program sets it, and a stand-in it is not set for answers a resume with nothing.
pub const RESUMED_TURN_NAME: &str = "SIDEKICKS_TEST_RESUMED_TURN";

// The discovery child lists the supplied tool rows without first opening a thread.
const LISTS_TOOL_HOOKS_NAME: &str = "SIDEKICKS_TEST_CODEX_TOOL_HOOKS";

// The address a stand-in listens on, as its `--listen` names it; only its script sets it.
const LISTEN_ADDRESS_NAME: &str = "SIDEKICKS_TEST_LISTEN_ADDRESS";

// The file a stand-in records the requests it answers in; only its script sets it.
const CONNECTION_RECORD_NAME: &str = "SIDEKICKS_TEST_CONNECTION_RECORD";

// The file a stand-in adds its launch to; only its script sets it.
const LAUNCH_RECORD_NAME: &str = "SIDEKICKS_TEST_LAUNCH_RECORD";

// The process record of the test program that wrote the script, whose end ends every stand-in
// the script starts; only its script sets it.
const OWNER_NAME: &str = "SIDEKICKS_TEST_OWNER";

// The daemon socket whose presence a stand-in records at each connection's first request; only
// its script sets it, and only where a test names one.
const DAEMON_SOCKET_NAME: &str = "SIDEKICKS_TEST_DAEMON_SOCKET";

/// Where a stand-in's script keeps its own standard output, which an executor stand-in answers on,
/// since the test program's own output goes nowhere.
const EXECUTOR_OUTPUT: &str = "/dev/fd/3";

// The address Codex's executor listens on, its standard input and output.
const EXECUTOR_LISTEN_ADDRESS: &str = "stdio";

// The file each stand-in service listening on a socket adds its launch to, one to a line.
const LAUNCHES_FILE: &str = "codex-launches";

// The file a stand-in's requests are recorded in, one line each.
const CONNECTIONS_FILE: &str = "codex-connections";

/// The `codex` script a stand-in service starts through, with the guard over every service it
/// launched: each one still running when the script drops is ended, and the drop fails the test
/// where one cannot be.
pub struct CodexServiceScript {
    path: PathBuf,
    launches: StandInLaunches,
}

/// The test's stand-in run with each home as its `CODEX_HOME`, as the daemon's own resolver runs
/// Codex, recording each home's requests in a file of its own under `records_folder`.
#[cfg(test)]
pub(crate) struct ProgramPerHome {
    /// The stand-in, run with its environment less its home.
    pub(crate) program: TestCodexProgram,
    /// The folder each home's record of requests is kept in.
    pub(crate) records_folder: PathBuf,
}

// What a stand-in records of one connection's requests: the connection's place among those that
// asked anything and whether the daemon's socket was there, both taken at its first request.
struct ConnectionRecording {
    record: PathBuf,
    daemon_socket: Option<PathBuf>,
    connections: Arc<AtomicUsize>,
    first_request: Option<(usize, bool)>,
}

/// One connection a stand-in Codex service answered, as its record keeps it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StandInConnection {
    /// The service process that answered it.
    pub process_id: u32,
    /// Whether the daemon's socket was there when the connection asked its first request.
    pub is_daemon_socket_bound: bool,
    /// The methods it asked, in order.
    pub methods: Vec<String>,
}

/// One start of a stand-in service listening on a socket, as the stand-in recorded it.
#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct StandInLaunch {
    /// The Codex home it served.
    pub(crate) codex_home: PathBuf,
    /// Its process, pinned through the record, so a later process given its id is never taken
    /// for it.
    pub(crate) process: ProcessRecord,
}

/// The launches a stand-in's script recorded in one folder, and the guard over them: each launch
/// still running when it drops is ended, and the drop fails the test where one cannot be, unless
/// the test already fails.
pub(crate) struct StandInLaunches {
    file: PathBuf,
}

/// A `codex` command alone on a daemon's search path, beside a person's own Codex folder, whose
/// every service start runs a test program's stand-in service: a test reads the process each
/// start launched and, connection by connection, what each asked. Ends every service it started
/// that still runs when it drops.
pub struct CodexServiceStandIn {
    codex_home: PathBuf,
    programs_folder: PathBuf,
    capability_read_parent: PathBuf,
    // Declared before the folder, so the launches are read before the folder is removed.
    script: CodexServiceScript,
    _folder: TempDir,
}

/// A Codex service on an account home and the lasting terminal service on the person's own Codex
/// folder, both lasting services kept in their records, started on the stand-in by one daemon
/// whose own children `child_records` holds.
pub struct CodexServicesBeside {
    account: CodexServiceRegistry,
    terminal: CodexServiceRegistry,
    /// The process of the service on the account home, which outlives the daemon.
    pub account_process_id: u32,
    /// The process of the lasting terminal service, which outlives the daemon.
    pub lasting_process_id: u32,
}

impl CodexServiceScript {
    /// The script's path, the program a service starts as Codex.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The requests the service on `codex_home` received in order.
    #[cfg(test)]
    pub(crate) fn recorded_requests(&self, codex_home: &Path) -> Vec<serde_json::Value> {
        let folder = self.path.parent().expect("the script is in a folder");
        std::fs::read_to_string(request_record(folder, codex_home))
            .expect("the service's requests were recorded")
            .lines()
            .map(|line| serde_json::from_str(line).expect("a request is JSON"))
            .collect()
    }

    /// The guard over the script's launches, through which a test reads them; a guard of the
    /// test's own would end each launch still running as it drops.
    #[cfg(test)]
    pub(crate) fn launches(&self) -> &StandInLaunches {
        &self.launches
    }
}

/// Writes in `folder` the `codex` script a stand-in service starts through and answers it with the
/// guard over its launches. The script keeps its arguments in [`LAUNCH_ARGUMENTS_FILE`], names the
/// files its launches and requests are recorded in, the writing test program as the stand-in's
/// owner and, where `daemon_socket` is given, the socket whose presence it records, has the program
/// ignore the hang-up, or answer on through its grace, and the stop where its environment asks,
/// keeps its own standard output as [`EXECUTOR_OUTPUT`] for an executor's answers, and runs this
/// test program's `stand_in_test`, whose own output goes nowhere. Panics where it cannot be
/// written.
pub fn write_codex_service_script(
    folder: &Path,
    stand_in_test: &str,
    daemon_socket: Option<&Path>,
) -> CodexServiceScript {
    let program = std::env::current_exe().expect("the test program names itself");
    let owner =
        serde_json::to_string(&own_process_record()).expect("a process record is written as JSON");
    let path = folder.join("codex");
    let daemon_socket = daemon_socket.map_or_else(String::new, |socket| {
        format!(
            "{DAEMON_SOCKET_NAME}='{}'; export {DAEMON_SOCKET_NAME}\n",
            socket.display()
        )
    });
    let body = format!(
        "#!/bin/sh\nprintf '%s\\n' \"$@\" > '{}'\n\
         while [ \"$#\" -gt 0 ]; do\n  if [ \"$1\" = --listen ]; then \
         {LISTEN_ADDRESS_NAME}=\"$2\"; export {LISTEN_ADDRESS_NAME}; fi\n\
         case \"$1\" in hooks=*) export {LISTS_TOOL_HOOKS_NAME}=1 ;; esac\n  shift\ndone\n\
         {LAUNCH_RECORD_NAME}='{}'; export {LAUNCH_RECORD_NAME}\n\
         {OWNER_NAME}='{owner}'; export {OWNER_NAME}\n\
         {CONNECTION_RECORD_NAME}='{}'; export {CONNECTION_RECORD_NAME}\n{daemon_socket}\
         if [ -n \"${HANG_UP_IGNORED_NAME}${HANG_UP_GRACE_NAME}\" ]; then trap '' HUP; fi\n\
         if [ -n \"${STOP_IGNORED_NAME}\" ]; then trap '' TERM; fi\n\
         exec 3>&1\n\
         exec '{}' --exact {stand_in_test} --include-ignored >/dev/null 2>&1\n",
        folder.join(LAUNCH_ARGUMENTS_FILE).display(),
        folder.join(LAUNCHES_FILE).display(),
        folder.join(CONNECTIONS_FILE).display(),
        program.display()
    );
    replace_file_atomically(&path, body.as_bytes(), 0o755, LeftoverSweep::Unswept)
        .expect("the script is written");
    CodexServiceScript {
        path,
        launches: StandInLaunches::in_folder(folder),
    }
}

// This process's record, which a later process pins it by. Panics where it cannot be read.
fn own_process_record() -> ProcessRecord {
    pin_running_process(std::process::id())
        .and_then(|process| process.expect("this process runs").record())
        .expect("this process reads its own record")
        .expect("this process runs")
}

/// Serves as a Codex service where a stand-in's script started this program: on a real socket of
/// its own, with the path its `--listen` names made a link to it, its launch recorded first,
/// answering each connection as a start needs, a config read with the reply its test program
/// gives and a resume with the turn it gives, and recording each request in the script's record,
/// and whole in the test program's own record where one is named, until the test program that wrote
/// the script ends; or, started as Codex's executor on its standard input and output, as that
/// executor. Returns at once where no script started it or its test program has already ended.
/// Panics where its launch cannot be recorded, its socket cannot listen or its link cannot be made.
pub async fn serve_as_codex_service_stand_in() {
    let Ok(address) = std::env::var(LISTEN_ADDRESS_NAME) else {
        return;
    };
    if address == EXECUTOR_LISTEN_ADDRESS {
        serve_as_executor_stand_in();
        return;
    }
    let owner: ProcessRecord =
        serde_json::from_str(&std::env::var(OWNER_NAME).expect("the owner is named"))
            .expect("the owner's record reads");
    let Some(owner) = owner.pin().expect("the owner's process reads") else {
        return;
    };
    let codex_home = PathBuf::from(std::env::var(CODEX_HOME_NAME).expect("the home is named"));
    record_launch(&codex_home);
    let link = match address.strip_prefix("unix://").expect("a socket address") {
        "" => home_socket_path(&codex_home),
        path => PathBuf::from(path),
    };
    std::fs::create_dir_all(link.parent().expect("the link has a folder"))
        .expect("the link's folder is made");
    let real_socket = codex_home.join(format!("real-{}.sock", std::process::id()));
    let listener = bind_socket_listener(&real_socket).expect("the real socket listens");
    replace_socket_link(&link, &real_socket).expect("the link names the real socket");
    let record =
        PathBuf::from(std::env::var_os(CONNECTION_RECORD_NAME).expect("the record is named"));
    let daemon_socket = std::env::var_os(DAEMON_SOCKET_NAME).map(PathBuf::from);
    let request_record = std::env::var_os(REQUEST_RECORD_NAME).map(PathBuf::from);
    let replies = StandInReplies {
        lists_tool_hooks: std::env::var_os(LISTS_TOOL_HOOKS_NAME).is_some(),
        config_read: std::env::var(CONFIG_READ_REPLY_NAME)
            .ok()
            .map(|reply| serde_json::from_str(&reply).expect("the config read's reply is JSON")),
        saved_sign_in: std::env::var(SAVED_LOGIN_NAME).ok().map(|text| {
            (
                codex_home.join(crate::mcp::sign_in::CODEX_CREDENTIALS_FILE),
                serde_json::from_str(&text).expect("a saved sign-in is JSON"),
            )
        }),
        resumed_turn: std::env::var(RESUMED_TURN_NAME)
            .ok()
            .map(|turn| serde_json::from_str(&turn).expect("the resumed turn is JSON")),
        conversation_writers: std::env::var_os(CONVERSATION_WRITERS_NAME).map(PathBuf::from),
        is_writer_let_go: std::env::var_os(WRITER_LET_GO_NAME).is_some(),
    };
    let hang_up_grace = std::env::var(HANG_UP_GRACE_NAME).ok().map(|grace| {
        Duration::from_millis(grace.parse().expect("the grace is a count of milliseconds"))
    });
    let hung_up = end_after_hang_up(hang_up_grace);
    tokio::pin!(hung_up);
    let connections = Arc::new(AtomicUsize::new(0));
    // A stand-in outlives the daemon that launched it, so it ends with its test program however
    // that program ends, a kill included; a watch that fails ends it too.
    let owner_end = owner.wait_for_end();
    tokio::pin!(owner_end);
    loop {
        let stream = tokio::select! {
            accepted = listener.accept() => match accepted {
                Ok(stream) => stream,
                Err(_) => return,
            },
            _ = &mut owner_end => return,
            () = &mut hung_up => return,
        };
        let mut recording = ConnectionRecording {
            record: record.clone(),
            daemon_socket: daemon_socket.clone(),
            connections: Arc::clone(&connections),
            first_request: None,
        };
        let request_record = request_record.clone();
        tokio::spawn(answer_as_codex_service(
            stream,
            replies.clone(),
            move |request| {
                recording.record(request["method"].as_str().unwrap_or_default());
                if let Some(request_record) = &request_record {
                    record_request(request_record, request);
                }
            },
        ));
    }
}

// Waits for the hang-up and then `grace`, where one is given; never ends otherwise, nor on a
// system that sends no hang-up. Panics where the hang-up cannot be watched.
async fn end_after_hang_up(grace: Option<Duration>) {
    let Some(grace) = grace else {
        return std::future::pending().await;
    };
    let mut hang_up = listen_for_hang_up().expect("the hang-up is watched");
    hang_up.recv().await;
    tokio::time::sleep(grace).await;
}

// Appends `request` whole to `record`, in one write of a whole line to a file opened to append, so
// lines never interleave. Panics where it cannot be recorded.
fn record_request(record: &Path, request: &serde_json::Value) {
    let mut line = request.to_string();
    line.push('\n');
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(record)
        .and_then(|mut file| file.write_all(line.as_bytes()))
        .expect("the request is recorded");
}

#[cfg(test)]
impl CodexProgramResolver for ProgramPerHome {
    fn resolve<'call>(
        &'call self,
        home: &'call CodexServiceHome,
    ) -> BoxFuture<'call, Result<ResolvedProviderExecutable, DriverError>> {
        let mut environment: Vec<(String, String)> = self
            .program
            .environment
            .iter()
            .filter(|(name, _)| name != CODEX_HOME_NAME)
            .cloned()
            .collect();
        environment.extend([
            (
                CODEX_HOME_NAME.to_owned(),
                home.codex_home.display().to_string(),
            ),
            (
                REQUEST_RECORD_NAME.to_owned(),
                request_record(&self.records_folder, &home.codex_home)
                    .display()
                    .to_string(),
            ),
        ]);
        let resolved = ResolvedProviderExecutable {
            selection: None,
            guest: None,
            requested_command: "codex".to_owned(),
            resolved_executable_path: self.program.program.clone(),
            start: ProgramStart {
                program: self.program.program.clone(),
                leading_arguments: Vec::new(),
            },
            environment,
        };
        Box::pin(async move { Ok(resolved) })
    }
}

/// The file the requests of the service on `codex_home` are recorded in under [`ProgramPerHome`],
/// in `records_folder`.
#[cfg(test)]
pub(crate) fn request_record(records_folder: &Path, codex_home: &Path) -> PathBuf {
    let name = codex_home
        .file_name()
        .expect("a home names a folder")
        .to_string_lossy();
    records_folder.join(format!("{name}-requests"))
}

/// Every entry under `folder`, by path, with a file's bytes; a socket, a link or a folder by its
/// kind, so a tree read before and after an act compares whole. Panics where an entry cannot be
/// read.
#[cfg(test)]
pub(crate) fn read_tree(folder: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut tree = BTreeMap::new();
    let mut pending = vec![folder.to_owned()];
    while let Some(next) = pending.pop() {
        for entry in std::fs::read_dir(&next).expect("the folder lists") {
            let path = entry.expect("the entry reads").path();
            let file_type = std::fs::symlink_metadata(&path)
                .expect("the entry reads")
                .file_type();
            let content = if file_type.is_dir() {
                pending.push(path.clone());
                b"folder".to_vec()
            } else if file_type.is_file() {
                std::fs::read(&path).expect("the file reads")
            } else {
                format!("{file_type:?}").into_bytes()
            };
            tree.insert(path, content);
        }
    }
    tree
}

// Adds this process's launch on `codex_home` to the script's launches, in one write of a whole
// line to a file opened to append, so lines never interleave. Panics where it cannot be recorded.
fn record_launch(codex_home: &Path) {
    let launch = StandInLaunch {
        codex_home: codex_home.to_owned(),
        process: own_process_record(),
    };
    let mut line = serde_json::to_string(&launch).expect("a launch is written as JSON");
    line.push('\n');
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(std::env::var_os(LAUNCH_RECORD_NAME).expect("the launches are named"))
        .and_then(|mut launches| launches.write_all(line.as_bytes()))
        .expect("the launch is recorded");
}

// Answers as Codex's executor on its standard input and the script's kept output: the relay's
// `initialize` with an empty result, every other line left unanswered, until the input ends with
// the relay that started it. Panics where the kept output cannot be written.
fn serve_as_executor_stand_in() {
    let mut output = std::fs::OpenOptions::new()
        .write(true)
        .open(EXECUTOR_OUTPUT)
        .expect("the script kept its output");
    for line in io::stdin().lines() {
        let Ok(line) = line else {
            return;
        };
        let Ok(message) = serde_json::from_str::<serde_json::Value>(&line) else {
            continue;
        };
        if message["method"] == "initialize" {
            let answer = serde_json::json!({"id": message["id"], "result": {}});
            writeln!(output, "{answer}").expect("the answer is written");
        }
    }
}

impl ConnectionRecording {
    // Appends one line for a request of `method`: this process, the connection, the daemon
    // socket's presence at the connection's first request, and the method. Panics where the
    // record cannot be written.
    fn record(&mut self, method: &str) {
        let (connection, is_daemon_socket_bound) = *self.first_request.get_or_insert_with(|| {
            (
                self.connections.fetch_add(1, Ordering::Relaxed),
                self.daemon_socket.as_deref().is_some_and(Path::exists),
            )
        });
        // One write of a whole line to a file opened to append, so lines never interleave.
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.record)
            .and_then(|mut record| {
                record.write_all(
                    format!(
                        "{}\t{connection}\t{is_daemon_socket_bound}\t{method}\n",
                        std::process::id()
                    )
                    .as_bytes(),
                )
            })
            .expect("the request is recorded");
    }
}

impl StandInLaunches {
    /// The launches of the script in `folder`.
    pub(crate) fn in_folder(folder: &Path) -> Self {
        Self {
            file: folder.join(LAUNCHES_FILE),
        }
    }

    /// Every launch, in order; none while no service was launched. Fails where the record cannot
    /// be read or a line does not read as a launch.
    pub(crate) fn read(&self) -> io::Result<Vec<StandInLaunch>> {
        self.text()?
            .lines()
            .map(|line| serde_json::from_str(line).map_err(io::Error::other))
            .collect()
    }

    // The launches file's text, empty while no service was launched. Fails where it cannot be
    // read.
    fn text(&self) -> io::Result<String> {
        match std::fs::read_to_string(&self.file) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(String::new()),
            read => read,
        }
    }

    // Ends every launch still running, each line tried whatever the others met, one that does
    // not read as a launch among them; fails with every error met, once all are tried.
    fn end_running(&self) -> io::Result<()> {
        let errors: Vec<String> = self
            .text()?
            .lines()
            .filter_map(|line| {
                let ended = serde_json::from_str::<StandInLaunch>(line)
                    .map_err(io::Error::other)
                    .and_then(|launch| launch.process.pin())
                    .and_then(|process| process.map_or(Ok(false), |process| process.kill()));
                ended.err().map(|error| error.to_string())
            })
            .collect();
        if errors.is_empty() {
            return Ok(());
        }
        Err(io::Error::other(errors.join("; ")))
    }
}

impl Drop for StandInLaunches {
    fn drop(&mut self) {
        let ended = self.end_running();
        // A test already failing keeps its own failure; otherwise a launch left running fails it.
        if !std::thread::panicking() {
            ended.expect("every stand-in service the test launched ends");
        }
    }
}

impl CodexServiceStandIn {
    /// The environment a daemon's providers start in to take this folder as the person's own
    /// Codex folder and the stand-in's command as their `codex`.
    pub fn provider_environment(&self) -> Vec<(String, String)> {
        codex_folder_environment(&self.codex_home, &self.programs_folder)
    }

    /// The process of every service start but the capability read's, in order: the services
    /// launched on the person's own Codex folder, and any launched elsewhere. Panics where the
    /// record cannot be read.
    pub fn launches(&self) -> Vec<u32> {
        self.script
            .launches
            .read()
            .expect("the launches read")
            .into_iter()
            .filter(|launch| {
                launch.codex_home.parent() != Some(self.capability_read_parent.as_path())
            })
            .map(|launch| launch.process.id())
            .collect()
    }

    /// The process of every service start on `codex_home`, in order. Panics where the record
    /// cannot be read.
    pub fn launches_on(&self, codex_home: &Path) -> Vec<u32> {
        self.script
            .launches
            .read()
            .expect("the launches read")
            .into_iter()
            .filter(|launch| launch.codex_home == codex_home)
            .map(|launch| launch.process.id())
            .collect()
    }

    /// Each connection a service of [`Self::launches`] answered, in the order of its first
    /// request. Panics where the record cannot be read.
    pub fn connections(&self) -> Vec<StandInConnection> {
        let launches = self.launches();
        let lines = match std::fs::read_to_string(self.programs_folder.join(CONNECTIONS_FILE)) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => String::new(),
            read => read.expect("the connections read"),
        };
        let mut connections: Vec<((u32, usize), StandInConnection)> = Vec::new();
        for line in lines.lines() {
            let mut fields = line.split('\t');
            let mut field = || {
                fields
                    .next()
                    .expect("a request's line holds its four fields")
            };
            let process_id = field().parse().expect("a process reads");
            let connection = field().parse().expect("a connection reads");
            let is_daemon_socket_bound = field().parse().expect("the socket's presence reads");
            let method = field().to_owned();
            let key = (process_id, connection);
            match connections.iter_mut().find(|(seen, _)| *seen == key) {
                Some((_, seen)) => seen.methods.push(method),
                None => connections.push((
                    key,
                    StandInConnection {
                        process_id,
                        is_daemon_socket_bound,
                        methods: vec![method],
                    },
                )),
            }
        }
        connections
            .into_iter()
            .map(|(_, connection)| connection)
            .filter(|connection| launches.contains(&connection.process_id))
            .collect()
    }
}

/// A `codex` command whose service starts run this test program's `stand_in_test`, which serves
/// through [`serve_as_codex_service_stand_in`], recording at each connection's first request
/// whether `daemon_socket` is there, for a daemon on `data_folder`, whose capability read's
/// launch is told apart; `None` where the system links or binds no local socket. Panics where its
/// folders or its command cannot be made.
pub fn stand_in_codex_service(
    stand_in_test: &str,
    daemon_socket: &Path,
    data_folder: &Path,
) -> Option<CodexServiceStandIn> {
    if !CAN_LINK_A_SOCKET || !CAN_BIND_A_SOCKET_LISTENER {
        return None;
    }
    let folder = short_socket_folder().expect("a scratch folder is made");
    let codex_home = folder.path().join("c");
    let programs_folder = folder.path().join("bin");
    std::fs::create_dir(&codex_home).expect("the Codex folder is made");
    std::fs::create_dir(&programs_folder).expect("the programs folder is made");
    let script = write_codex_service_script(&programs_folder, stand_in_test, Some(daemon_socket));
    Some(CodexServiceStandIn {
        codex_home,
        programs_folder,
        capability_read_parent: data_folder.join(CODEX_CAPABILITY_READ_FOLDER),
        script,
        _folder: folder,
    })
}

impl CodexServicesBeside {
    /// Starts both under `folder` on the stand-in `script` runs, any child of the daemon's own
    /// recorded in `child_records`. Must be called within a multi-thread runtime. Panics where
    /// either does not start a process of its own.
    pub async fn start(
        folder: &Path,
        script: &Path,
        child_records: &Arc<dyn DaemonChildRecords>,
    ) -> Self {
        let start = |name: &str, kind: CodexHomeKind| {
            let codex_home = folder.join(name);
            std::fs::create_dir_all(&codex_home).expect("the home is made");
            let program = TestCodexProgram {
                program: script.to_path_buf(),
                environment: vec![(CODEX_HOME_NAME.to_owned(), codex_home.display().to_string())],
            };
            CodexServiceRegistry::new(
                Arc::new(OneHome(CodexServiceHome { codex_home, kind })),
                test_codex_service_dependencies(
                    folder,
                    Arc::new(program),
                    Arc::new(UnheardEvents),
                    Arc::clone(child_records),
                ),
            )
        };
        let account = start(
            "account",
            CodexHomeKind::Account(test_provider_account_id()),
        );
        let terminal = start("own", CodexHomeKind::PersonalFolder);
        let account_process_id = start_process(&account).await;
        let lasting_process_id = start_process(&terminal).await;
        Self {
            account,
            terminal,
            account_process_id,
            lasting_process_id,
        }
    }

    /// Stops both, the lasting service included.
    pub async fn stop(self) {
        let deadline = daemon_stop_deadline();
        self.account
            .shutdown(DaemonStopIntent::Stop, deadline)
            .await;
        self.terminal
            .shutdown(DaemonStopIntent::Stop, deadline)
            .await;
    }
}

// Starts the one service of `registry` and answers its process.
async fn start_process(registry: &CodexServiceRegistry) -> u32 {
    let service = registry
        .service_for(&test_provider_account_id())
        .await
        .expect("the home resolves");
    service
        .ensure_started(CODEX_SERVICE_STARTUP_TIMEOUT)
        .await
        .expect("the service starts");
    service
        .process_identity()
        .expect("the service runs a process of its own")
        .process_id
}

// Listens as Codex does, answering the daemon's start. Skips unless a test's script started it.
#[cfg(test)]
#[tokio::test]
#[ignore = "run only as a local Codex service"]
async fn an_app_server_stand_in() {
    serve_as_codex_service_stand_in().await;
}
