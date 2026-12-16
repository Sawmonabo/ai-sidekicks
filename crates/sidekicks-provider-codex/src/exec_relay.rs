//! The daemon's relay between a Codex service and the executor that runs its commands. Each
//! account's service gets one relay for its life: the executor, `codex exec-server`, is the
//! daemon's own child on standard input and output, and each environment of the service reaches it
//! through a loopback WebSocket the relay serves, under a token of that environment's own minted
//! at every start of the service: the service's own, and each session's two, its conversation's and
//! its copies', added at its first ask after the start and retired at its close. The relay serves
//! many connections onto its one executor: it answers each one's `initialize` from its own, under a
//! session of the connection's own whose processes a dropped connection's resume by the same
//! environment takes back, and sends each one's requests, processes, open files and http requests
//! on under ids of its own, so every connection's answers and the executor's messages naming its
//! ids come back to it alone under its own ids; every connection's missing-path watch joins one on
//! the executor. A method the relay does not carry specially goes on for the executor to answer,
//! and a client's notification other than `initialized` is dropped, so no connection's message
//! closes the executor's one connection. A file write from a session's conversation is held until
//! its file's copy is kept, and a read of a path it holds waits behind it. Every other message
//! passes unchanged but two: a command's start, rewritten to run under the command wrapper and,
//! from a session's conversation, held until its before-capture is written, and a terminate, held
//! until the wrapper ended the command.
//! A command whose service was restarted while it ran is ended by the relay at its process's end,
//! since the new service never reports the old one's items. A dropped connection's hold ends at
//! its window, or once its environment opens afresh, ending every process it kept but a command
//! the relay started under a call, which runs to its end; a process whose start is answered once
//! its connection or its hold is gone is ended the same way. Once the executor ends, the relay
//! answers its connections itself, as `executor_end` says, and asks its service to start again.

use std::collections::HashMap;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};

use serde_json::json;
use serde_json::value::RawValue;
use sidekicks_contracts::command::{CommandId, ExitCode};
use sidekicks_contracts::jsonrpc::error_code::JsonRpcErrorCode;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_ipc::caller_process::contract::CallerProcessReader;
use sidekicks_platforms::{PinnedProcess, Spawner};
use sidekicks_provider::bearer_token::BearerToken;
use sidekicks_provider::command::channel::CommandChannel;
use sidekicks_provider::command::channel::follower::CommandChannelFollower;
use sidekicks_provider::command::channel::records::LineCapture;
use sidekicks_provider::command::running_set::RunningCommandSets;
use sidekicks_provider::command::waiting_checks::InputWaitReader;
use sidekicks_provider::port::command_capture::CommandCapture;
use sidekicks_provider::port::edit_checkpoint::EditCheckpoint;
use sidekicks_provider::port::running_command_publisher::{
    ProviderCommandEnd, RunningCommandPublisher as _,
};
use sidekicks_std::mutex_lock::lock;
use sidekicks_std::port_registration::PortRegistration;
use tokio::sync::{OnceCell, mpsc};
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

use self::endpoint::RelayEndpoint;
use self::executor::{
    CodexExecutor, ConnectionHold, DETACHED_CONNECTION_HOLD, DetachedClient, ProcessEnd,
    RelayConnectionId,
};
use self::message::{ClientParams, MessageHead, RoutedMessage};
use self::methods::{ClientMethod, INITIALIZED_METHOD};
use self::session_environments::{SessionEnvironment, SessionEnvironmentKind};
use self::start_rewrite::HeldStart;
use self::write_hold::WriteHolds;
use crate::app_server_protocol::EnvironmentAddParams;
use crate::service::home::CodexHomeKind;
use crate::service::registry::home_exec_switches;
use crate::session::errors::CodexError;

mod command_acts;
mod endpoint;
mod executor;
mod executor_end;
mod message;
mod methods;
pub(crate) mod session_environments;
mod start_rewrite;
mod terminate_hold;
mod write_hold;

pub(crate) use self::write_hold::RelayedFileChange;

/// The id of the service's own environment on the relay, which each session's environment's id
/// begins with.
pub(crate) const CODEX_RELAY_ENVIRONMENT_ID: &str = "sidekicks-relay";

/// The folder under a session's channel folder that its relayed commands' channel opens in.
const RELAY_CHANNEL_FOLDER: &str = "codex-relay";

/// What every relay of one driver starts and reports through.
pub(crate) struct CodexExecRelayDependencies {
    /// The daemon's spawner thread, which starts the executor.
    pub(crate) spawner: Spawner,
    /// The folder each session's command channel opens under.
    pub(crate) command_channel_root: PathBuf,
    /// Reads where a channel party's process sits, for its admission.
    pub(crate) caller_processes: Arc<dyn CallerProcessReader>,
    /// Reads whether a command waits for input.
    pub(crate) input_waits: Arc<dyn InputWaitReader>,
    /// The running commands every channel's records reach.
    pub(crate) command_output: Arc<PortRegistration<Arc<RunningCommandSets>>>,
    /// The capture around each line's command a channel's wrapper runs.
    pub(crate) command_capture: Arc<PortRegistration<Arc<dyn CommandCapture>>>,
    /// The keeping of each file's copy before a session's file write reaches the executor.
    pub(crate) edit_checkpoint: Arc<PortRegistration<Arc<dyn EditCheckpoint>>>,
    /// The command wrapper's link, absolute.
    pub(crate) wrapper_program: PathBuf,
    /// The command askpass's link, absolute.
    pub(crate) askpass_program: PathBuf,
    /// The driver's tracked tasks, which run what each executor's end does.
    pub(crate) tasks: TaskTracker,
}

/// The session a conversation of the relay's service belongs to and what kind it is; `None` for
/// one the service holds for no session.
pub(crate) type CodexThreadSessions = Arc<dyn Fn(&str) -> Option<RelayedThread> + Send + Sync>;

/// A conversation of a session, as the relay reads it for a start.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct RelayedThread {
    /// The session.
    pub(crate) session_id: SessionId,
    /// Whether it is a side question's read-only copy, whose commands ask the person nothing.
    pub(crate) is_side_question: bool,
}

/// A command the relay started under its call's id: its session and the executor's process. Its
/// conversation and Codex's terminal id are the command item's, which the session's row keeps.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RelayedCommand {
    /// The session.
    pub(crate) session_id: SessionId,
    /// The executor's handle on its process, the relay's own id for it.
    pub(crate) executor_process_id: String,
    /// Whether the executor writes the person's input to it: it runs on a terminal or keeps its
    /// input open.
    pub(crate) accepts_input: bool,
    /// Whether this input runs through the executor's terminal.
    pub(crate) has_terminal: bool,
    /// The start of the service it was started for.
    pub(crate) service_start: u64,
}

/// A started command as the relay keeps it until its item ended or, for a command of a former
/// start of the service, its process did.
struct CommandRecord {
    command: RelayedCommand,
    end: Option<ProcessEnd>,
}

/// One session's channel for its relayed commands, and the follower of its records.
struct SessionChannel {
    channel: Arc<CommandChannel>,
    environment: Vec<(String, String)>,
    follower: CommandChannelFollower,
}

/// One service's relay.
pub(crate) struct CodexExecRelay {
    dependencies: Arc<CodexExecRelayDependencies>,
    thread_sessions: CodexThreadSessions,
    on_executor_ended: Arc<dyn Fn() + Send + Sync>,
    me: Weak<Self>,
    starting: tokio::sync::Mutex<()>,
    executor: Mutex<Option<Arc<CodexExecutor>>>,
    endpoint: Mutex<Option<RelayEndpoint>>,
    service_start: AtomicU64,
    commands: Mutex<HashMap<String, CommandRecord>>,
    channels: Mutex<HashMap<SessionId, Arc<OnceCell<Arc<SessionChannel>>>>>,
    // The sessions' environments, each set once it was added since the service's start.
    session_environments: Mutex<HashMap<SessionEnvironment, Arc<OnceCell<()>>>>,
    // The starts held until their before-capture, by the relay's id for their process.
    held_starts: Mutex<HashMap<String, HeldStart>>,
    // Conversations' active file changes and file requests waiting on their copies.
    write_holds: WriteHolds,
    // The process starts Codex sent through the relay, which a test reads.
    #[cfg(test)]
    process_starts: AtomicU64,
}

/// The arguments that start Codex's executor on its standard input and output on a home of
/// `kind`: the home's own switches first, every exporter off among them.
pub(crate) fn compose_codex_executor_arguments(kind: &CodexHomeKind) -> Vec<String> {
    let mut arguments = home_exec_switches(kind);
    arguments.extend(["exec-server", "--listen", "stdio"].map(str::to_owned));
    arguments
}

/// The channel folder of `session_id`'s relayed commands under `command_channel_root`, which the
/// session's command sandbox lets commands write.
pub(crate) fn compose_codex_command_channel_folder(
    command_channel_root: &Path,
    session_id: SessionId,
) -> PathBuf {
    command_channel_root
        .join(session_id.to_string())
        .join(RELAY_CHANNEL_FOLDER)
}

impl CodexExecRelay {
    /// A relay that has not started, resolving conversations through `thread_sessions` and
    /// calling `on_executor_ended` when a running executor ends, so its service starts again.
    pub(crate) fn new(
        dependencies: Arc<CodexExecRelayDependencies>,
        thread_sessions: CodexThreadSessions,
        on_executor_ended: Arc<dyn Fn() + Send + Sync>,
    ) -> Arc<Self> {
        Arc::new_cyclic(|me| Self {
            dependencies,
            thread_sessions,
            on_executor_ended,
            me: me.clone(),
            starting: tokio::sync::Mutex::new(()),
            executor: Mutex::new(None),
            endpoint: Mutex::new(None),
            service_start: AtomicU64::new(0),
            commands: Mutex::new(HashMap::new()),
            channels: Mutex::new(HashMap::new()),
            session_environments: Mutex::new(HashMap::new()),
            held_starts: Mutex::new(HashMap::new()),
            write_holds: WriteHolds::default(),
            #[cfg(test)]
            process_starts: AtomicU64::new(0),
        })
    }

    /// Readies the relay for one start of its service: starts the executor `command` runs where
    /// none runs, opens the listener once, retires every token of the service's former start and
    /// admits the service's own environment by a new one, which the answered `environment/add`
    /// hands the service. The commands of the service's former start that already ended are ended
    /// now, since no item of theirs will be reported. Fails with `CodexError::Transport` when the
    /// executor cannot be started, the port bound or the token minted. Each session's environment
    /// is added again at its next ask, since a new service holds none.
    pub(crate) async fn start(
        &self,
        command: tokio::process::Command,
    ) -> Result<EnvironmentAddParams, CodexError> {
        let _starting = self.starting.lock().await;
        self.service_start.fetch_add(1, Ordering::AcqRel);
        let ended: Vec<_> = {
            let mut commands = lock(&self.commands);
            let calls: Vec<String> = commands
                .iter()
                .filter(|(_call, record)| record.end.is_some())
                .map(|(call, _record)| call.clone())
                .collect();
            calls
                .into_iter()
                .filter_map(|call| commands.remove_entry(&call))
                .collect()
        };
        for (call, record) in ended {
            self.end_row(&call, &record.command, record.end);
        }
        let is_running = lock(&self.executor)
            .as_ref()
            .is_some_and(|executor| executor.is_running());
        if !is_running {
            let executor = CodexExecutor::start(&self.dependencies.spawner, command).await?;
            self.take_executor(executor);
        }
        let has_endpoint = lock(&self.endpoint).is_some();
        if !has_endpoint {
            let endpoint =
                RelayEndpoint::listen(self.me.clone()).map_err(|error| CodexError::Transport {
                    detail: "The Codex relay could not listen.".to_owned(),
                    cause: Some(Box::new(error)),
                })?;
            *lock(&self.endpoint) = Some(endpoint);
        } else if let Some(endpoint) = lock(&self.endpoint).as_ref() {
            endpoint.retire_every_token();
        }
        lock(&self.session_environments).clear();
        self.environment(None)
    }

    /// Admits the session environment `session_environment` or, for `None`, the service's own by
    /// a token of its own, minted now in place of any it had, and answers what `environment/add`
    /// hands the service for it; each connection that token admits serves that environment. Fails
    /// with `CodexError::Transport` when the token cannot be minted or the relay has not started.
    pub(crate) fn environment(
        &self,
        session_environment: Option<SessionEnvironment>,
    ) -> Result<EnvironmentAddParams, CodexError> {
        let environment_id = session_environment.map_or_else(
            || CODEX_RELAY_ENVIRONMENT_ID.to_owned(),
            |environment| environment.environment_id(),
        );
        let token = BearerToken::mint().map_err(|error| CodexError::Transport {
            detail: "The Codex relay's token could not be minted.".to_owned(),
            cause: Some(Box::new(error)),
        })?;
        let auth_bearer_token = token.text().as_str().to_owned();
        let endpoint = lock(&self.endpoint);
        let endpoint = endpoint.as_ref().ok_or_else(|| CodexError::Transport {
            detail: "The Codex relay has not started.".to_owned(),
            cause: None,
        })?;
        endpoint.admit(&environment_id, session_environment, token);
        Ok(EnvironmentAddParams {
            auth_bearer_token: Some(auth_bearer_token),
            connect_timeout_ms: None,
            environment_id,
            exec_server_url: endpoint.url(),
            skills: None,
            websocket_request_id: None,
        })
    }

    /// The command the relay started for `session_id` under the call `command_id`; `None` for one
    /// it did not start, or whose process has ended.
    pub(crate) fn relayed_command(
        &self,
        session_id: SessionId,
        command_id: &CommandId,
    ) -> Option<RelayedCommand> {
        lock(&self.commands)
            .get(command_id.as_str())
            .filter(|record| record.command.session_id == session_id && record.end.is_none())
            .map(|record| record.command.clone())
    }

    /// The command the relay started for `session_id` under the call `command_id` whose process
    /// has exited while its item is still open; `None` for any other.
    pub(crate) fn exited_command(
        &self,
        session_id: SessionId,
        command_id: &CommandId,
    ) -> Option<RelayedCommand> {
        lock(&self.commands)
            .get(command_id.as_str())
            .filter(|record| record.command.session_id == session_id && record.end.is_some())
            .map(|record| record.command.clone())
    }

    /// Forgets the command of the call `command_id`, whose item ended.
    pub(crate) fn command_completed(&self, command_id: &CommandId) {
        lock(&self.commands).remove(command_id.as_str());
    }

    /// Retires `session_id`'s tokens, so a connection presenting one is refused at its handshake,
    /// and closes the connections they admitted, closes its channel, removing the session's folder
    /// once nothing else is in it, and forgets its commands, once the session has closed.
    /// Fails with the system's error when a folder cannot be removed.
    pub(crate) async fn forget_session(&self, session_id: SessionId) -> std::io::Result<()> {
        self.retire_session_environments(session_id);
        lock(&self.commands).retain(|_call, record| record.command.session_id != session_id);
        let channel = lock(&self.channels).remove(&session_id);
        let Some(channel) = channel.and_then(|cell| cell.get().cloned()) else {
            return Ok(());
        };
        self.close_session_channel(session_id, &channel).await
    }

    /// Attaches `client`, the queue of a connection `environment`'s token admitted, the session
    /// environment `session_environment` or the service's own for `None`, onto the running
    /// executor, answering the executor and the connection's id; `None` while no executor runs.
    /// `closed` is cancelled once the queue falls behind its bound, for the connection to close.
    fn attach_client(
        &self,
        client: mpsc::Sender<String>,
        closed: CancellationToken,
        environment: Arc<str>,
        session_environment: Option<SessionEnvironment>,
    ) -> Option<(Arc<CodexExecutor>, RelayConnectionId)> {
        let executor = lock(&self.executor).clone()?;
        let connection =
            executor.attach_client(client, closed, environment, session_environment)?;
        Some((executor, connection))
    }

    /// Lets the connection `connection`, whose socket closed, go from `executor`, holding a
    /// session it opened for its resume until [`DETACHED_CONNECTION_HOLD`] has passed; a
    /// connection that opened none has its live processes ended at once, as a hold's end does.
    /// Each start it sent that is still held for its before-capture is refused and never runs.
    async fn let_go(&self, executor: &Arc<CodexExecutor>, connection: RelayConnectionId) {
        let detached = executor.detach_client(connection);
        self.stop_held_starts_of(connection);
        match detached {
            DetachedClient::Held(hold) => self.end_hold_at_its_window(executor, hold),
            DetachedClient::Released(processes) => {
                self.end_unowned_processes(executor, processes).await;
            }
        }
    }

    /// Carries one of the connection `connection`'s messages to `executor`: an `initialize` is
    /// answered to that connection with the executor's own under a session of the connection's,
    /// opened, or resumed with a dropped connection's processes, a missing-path watch joins the
    /// executor's one on a task of its own, every other request goes on under a relay id and the
    /// relay's id for any process, file or http request it names, for the executor to answer, a
    /// start and a terminate through their tasks, a start from a session's conversation held until
    /// its before-capture, and an answer only to a request asked of the connection. Of its params
    /// only the members the relay uses are read; a request the relay carries specially whose
    /// members do not read is answered `-32602`, a line that is no message `-32600`, and a relayed
    /// request once the executor ended the error naming its end; a notification is dropped, since
    /// the relay sent its own `initialized` and the executor closes its one connection at any
    /// other.
    async fn take_client_message(
        &self,
        executor: &Arc<CodexExecutor>,
        connection: RelayConnectionId,
        text: String,
    ) {
        let line = one_line(text);
        let Some(message) = RoutedMessage::<ClientParams<'_>>::read(&line) else {
            pass_or_refuse_unreadable(executor, connection, &line).await;
            return;
        };
        let Some(relay) = self.me.upgrade() else {
            return;
        };
        let (id, method) = match (message.id, message.method.as_deref()) {
            (Some(id), Some(name)) => (id, ClientMethod::of(name)),
            (Some(id), None) => {
                if executor.takes_client_answer(connection, id) {
                    forward(executor, line).await;
                } else {
                    tracing::debug!("a Codex relay client answered a request not asked of it");
                }
                return;
            }
            // The relay sent its own `initialized`, and the executor closes its one connection at
            // any other notification.
            (None, Some(name)) => {
                if name != INITIALIZED_METHOD {
                    tracing::debug!(
                        method = name,
                        "a Codex relay client's notification was dropped"
                    );
                }
                return;
            }
            (None, None) => {
                pass_or_refuse_unreadable(executor, connection, &line).await;
                return;
            }
        };
        if method == ClientMethod::Initialize {
            let resume_session_id = message
                .params
                .as_ref()
                .and_then(|params| params.resume_session_id)
                .map(|raw| serde_json::from_str::<Option<String>>(raw.get()))
                .transpose();
            let Ok(resume_session_id) = resume_session_id.map(Option::flatten) else {
                refuse_unread_params(executor, connection, id);
                return;
            };
            let answer =
                match executor.initialize_connection(connection, resume_session_id.as_deref()) {
                    Ok(initialized) => {
                        relay
                            .end_unowned_processes(executor, initialized.released_processes)
                            .await;
                        json!({ "id": id, "result": initialized.result })
                    }
                    Err(refusal) => json!({ "id": id, "error": {
                        "code": refusal.code,
                        "message": refusal.message,
                    }}),
                };
            executor.answer_connection(connection, answer.to_string());
            return;
        }
        if method == ClientMethod::WatchMissing {
            tokio::spawn(executor.join_missing_watch(connection, id, message.params.as_ref()));
            return;
        }
        let (line, is_minted) = match executor.relay_client_request(
            connection,
            &line,
            id,
            method,
            message.params.as_ref(),
        ) {
            Ok(relayed) => relayed,
            Err(answer) => {
                executor.answer_connection(connection, answer);
                return;
            }
        };
        let Some(line) = self
            .take_file_touch(executor, connection, &message, line)
            .await
        else {
            return;
        };
        match method {
            ClientMethod::ProcessStart => {
                #[cfg(test)]
                self.process_starts.fetch_add(1, Ordering::Relaxed);
                // A start under a live process's id, which the executor refuses, is not held, so
                // a stop of that process never takes it for this start.
                let is_held = is_minted
                    && executor
                        .session_environment_of(connection)
                        .is_some_and(|environment| {
                            environment.kind == SessionEnvironmentKind::Conversation
                        });
                let held = is_held
                    .then(|| relay.hold_session_start(connection, &line))
                    .flatten();
                tokio::spawn(relay.forward_process_start(
                    Arc::clone(executor),
                    line,
                    is_minted,
                    held,
                ));
            }
            ClientMethod::ProcessTerminate => {
                tokio::spawn(relay.forward_terminate(Arc::clone(executor), line));
            }
            // An `initialized` sent as a request is the executor's to refuse.
            ClientMethod::Initialize
            | ClientMethod::Initialized
            | ClientMethod::ProcessNamed
            | ClientMethod::FileOpen
            | ClientMethod::FileNamed
            | ClientMethod::FileClose
            | ClientMethod::HttpRequest
            | ClientMethod::WatchMissing
            | ClientMethod::Passed => forward(executor, line).await,
        }
    }

    // Closes `session_id`'s `channel`, which a session's close and an open that found its session
    // gone can both reach, and removes the session's folder once nothing else is in it; a folder
    // the other already removed is no failure.
    async fn close_session_channel(
        &self,
        session_id: SessionId,
        channel: &SessionChannel,
    ) -> std::io::Result<()> {
        match channel.follower.close_channel().await {
            Err(error) if error.kind() != ErrorKind::NotFound => return Err(error),
            Err(_) | Ok(()) => {}
        }
        let session_folder = compose_codex_command_channel_folder(
            &self.dependencies.command_channel_root,
            session_id,
        );
        match session_folder.parent().map(tokio::fs::remove_dir) {
            Some(removed) => match removed.await {
                Err(error)
                    if !matches!(
                        error.kind(),
                        ErrorKind::NotFound | ErrorKind::DirectoryNotEmpty
                    ) =>
                {
                    Err(error)
                }
                _ => Ok(()),
            },
            None => Ok(()),
        }
    }

    // The start of the service now, which a command started now is stamped with.
    fn current_service_start(&self) -> u64 {
        self.service_start.load(Ordering::Acquire)
    }

    // Keeps `command`, the call `call`, until its item or its process ends.
    fn record_command(&self, call: String, command: RelayedCommand) {
        lock(&self.commands).insert(call, CommandRecord { command, end: None });
    }

    // Forgets the call `call`, whose start the executor refused.
    fn forget_command(&self, call: &str) {
        lock(&self.commands).remove(call);
    }

    // The process of the call `call` ended as `end`: a command of the service's current start
    // waits for its item, which ends its row; one of a former start ends its row now.
    fn command_exited(&self, call: &str, end: Option<ProcessEnd>) {
        let current = self.current_service_start();
        let ended = {
            let mut commands = lock(&self.commands);
            let Some(record) = commands.get_mut(call) else {
                return;
            };
            if record.command.service_start == current {
                record.end = end;
                return;
            }
            commands.remove(call)
        };
        if let Some(record) = ended {
            self.end_row(call, &record.command, end);
        }
    }

    // Ends the row of `command`, the call `call`, with the exit code its process ended with.
    fn end_row(&self, call: &str, command: &RelayedCommand, end: Option<ProcessEnd>) {
        let (Some(sets), Some(command_id)) = (
            self.dependencies.command_output.port(),
            CommandId::new(call.to_owned()),
        ) else {
            return;
        };
        let exit_code = end
            .and_then(|end| end.exit_code)
            .and_then(|code| ExitCode::new(i64::from(code)));
        sets.command_ended(
            command.session_id,
            command_id,
            ProviderCommandEnd {
                exit_code,
                is_stopped_by_provider: false,
                summary: None,
            },
        );
    }

    // Makes `executor` the relay's: every open channel admits the parties under it, and its end
    // starts the service again and settles its connections. The former executor's commands end as
    // its connection did.
    fn take_executor(&self, executor: Arc<CodexExecutor>) {
        if let Some(process) = executor.process() {
            for channel in lock(&self.channels).values().filter_map(|cell| cell.get()) {
                channel.channel.bind(process.clone());
            }
        }
        let mut ended = executor.ended();
        // Weak, so a relay let go of with its executor running still drops it, which ends it.
        let watched = Arc::downgrade(&executor);
        let on_executor_ended = Arc::clone(&self.on_executor_ended);
        let tasks = self.dependencies.tasks.clone();
        // The wait itself is no tracked task, since an executor outlives the driver's shutdown,
        // which waits for its tracked tasks; what the end does is one, so a shutdown waits for it.
        tokio::spawn(async move {
            if ended.wait_for(|is_ended| *is_ended).await.is_err() {
                return;
            }
            tasks.spawn(async move {
                on_executor_ended();
                if let Some(executor) = watched.upgrade() {
                    executor.settle_clients();
                }
            });
        });
        *lock(&self.executor) = Some(executor);
    }

    // Ends `hold` once its window passed, unless the connection's resume or a fresh open of its
    // environment came first. Weak both ways, so the wait keeps neither the relay nor its
    // executor; no tracked task, so a driver's shutdown never waits out the window.
    fn end_hold_at_its_window(&self, executor: &Arc<CodexExecutor>, hold: ConnectionHold) {
        let relay = self.me.clone();
        let executor = Arc::downgrade(executor);
        tokio::spawn(async move {
            tokio::time::sleep(DETACHED_CONNECTION_HOLD).await;
            let (Some(relay), Some(executor)) = (relay.upgrade(), executor.upgrade()) else {
                return;
            };
            let Some(processes) = executor.end_hold(&hold) else {
                return;
            };
            let terminated = relay.end_unowned_processes(&executor, processes);
            drop((relay, executor));
            terminated.await;
        });
    }

    // Ends each of `processes`, by their relay ids, that no connection owns any more, an ended
    // hold's or a sessionless connection's: every one is terminated but a command the relay
    // started under a call, which runs to its end. The terminates are composed at once and their
    // sends hold neither the relay nor the executor.
    fn end_unowned_processes(
        &self,
        executor: &CodexExecutor,
        processes: Vec<String>,
    ) -> impl Future<Output = ()> + Send + use<> {
        let terminates: Vec<_> = processes
            .into_iter()
            .filter(|relay_id| !self.runs_command(relay_id))
            .map(|relay_id| forward(executor, executor.compose_process_terminate(&relay_id)))
            .collect();
        async move {
            for terminate in terminates {
                terminate.await;
            }
        }
    }

    // Whether the executor's process `relay_id` is a command the relay started under a call and
    // still holds, which runs to its end once no connection owns it.
    fn runs_command(&self, relay_id: &str) -> bool {
        lock(&self.commands)
            .values()
            .any(|record| record.end.is_none() && record.command.executor_process_id == relay_id)
    }

    /// `session_id`'s channel for its relayed commands, opened and followed at its first command,
    /// once for the session however many commands start at once; `None` while the running
    /// commands are not registered or no executor runs.
    async fn session_channel(
        &self,
        session_id: SessionId,
        executor: &CodexExecutor,
    ) -> std::io::Result<Option<Arc<SessionChannel>>> {
        let (Some(sets), Some(process)) = (
            self.dependencies.command_output.port().cloned(),
            executor.process().cloned(),
        ) else {
            return Ok(None);
        };
        let cell = Arc::clone(lock(&self.channels).entry(session_id).or_default());
        let channel = Arc::clone(
            cell.get_or_try_init(|| self.open_session_channel(session_id, sets, process))
                .await?,
        );
        // Read once the cell holds the channel: a session forgotten before then keeps none, so
        // nothing else would close it.
        let is_kept = lock(&self.channels)
            .get(&session_id)
            .is_some_and(|kept| Arc::ptr_eq(kept, &cell));
        if is_kept {
            return Ok(Some(channel));
        }
        self.close_session_channel(session_id, &channel).await?;
        Err(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            "the session closed while its command channel opened",
        ))
    }

    // Opens `session_id`'s channel for the pinned executor and follows its records into
    // `sets`; a channel that cannot be followed takes its folder with it.
    async fn open_session_channel(
        &self,
        session_id: SessionId,
        sets: Arc<RunningCommandSets>,
        process: PinnedProcess,
    ) -> std::io::Result<Arc<SessionChannel>> {
        let folder = compose_codex_command_channel_folder(
            &self.dependencies.command_channel_root,
            session_id,
        );
        let caller_processes = Arc::clone(&self.dependencies.caller_processes);
        let wrapper = self.dependencies.wrapper_program.clone();
        let askpass = self.dependencies.askpass_program.clone();
        let channel = tokio::task::spawn_blocking(move || {
            CommandChannel::open(folder, caller_processes, &wrapper, &askpass)
        })
        .await
        .map_err(std::io::Error::other)??;
        let channel = Arc::new(channel);
        match self
            .follow_session_channel(session_id, &channel, sets, process)
            .await
        {
            Ok(followed) => Ok(followed),
            Err(error) => {
                if let Err(close_error) = channel.close().await {
                    tracing::warn!(
                        %session_id,
                        error = &close_error as &(dyn std::error::Error + 'static),
                        "a command channel that could not be followed left its folder behind"
                    );
                }
                Err(error)
            }
        }
    }

    // The opened `channel` bound to the pinned executor and followed into `sets`.
    async fn follow_session_channel(
        &self,
        session_id: SessionId,
        channel: &Arc<CommandChannel>,
        sets: Arc<RunningCommandSets>,
        process: PinnedProcess,
    ) -> std::io::Result<Arc<SessionChannel>> {
        let environment = channel
            .environment()
            .into_iter()
            .map(|(name, value)| {
                value
                    .into_string()
                    .map(|value| (name.to_owned(), value))
                    .map_err(|value| {
                        std::io::Error::new(
                            std::io::ErrorKind::InvalidData,
                            format!("the path {} is no text", value.to_string_lossy()),
                        )
                    })
            })
            .collect::<std::io::Result<Vec<_>>>()?;
        let watch = channel.watch().await?;
        channel.bind(process);
        // The relay's channel serves the session's own service, never a run's process apart.
        let followed = sidekicks_provider::command::channel::records::follow_channel_records(
            session_id,
            None,
            Arc::clone(channel),
            watch,
            sets,
            Arc::clone(&self.dependencies.input_waits),
            LineCapture {
                capture: Arc::clone(&self.dependencies.command_capture),
                noted_calls: None,
            },
        );
        let follower = tokio::spawn(async move {
            // The watch failing ends the following; the rows keep what Codex reports of them.
            if let Err(error) = followed.await {
                tracing::error!(
                    %session_id,
                    error = &error as &(dyn std::error::Error + 'static),
                    "a Codex session's relayed command channel stopped being followed"
                );
            }
        });
        Ok(Arc::new(SessionChannel {
            channel: Arc::clone(channel),
            environment,
            follower: CommandChannelFollower::new(Arc::clone(channel), Some(follower)),
        }))
    }

    /// Acts as the relay does once its running executor ended, without ending one.
    #[cfg(test)]
    pub(crate) fn report_executor_ended(&self) {
        (self.on_executor_ended)();
    }
}

// `text` as one line: a raw line break in JSON can only be whitespace between its tokens.
fn one_line(text: String) -> String {
    if text.contains(['\n', '\r']) {
        text.replace(['\n', '\r'], " ")
    } else {
        text
    }
}

// Carries the connection `connection`'s `line` the relay cannot read: a request whose id and
// method read and whose method the relay only passes on goes on under a relay id, whatever its
// params, for the executor to answer; one the relay carries specially is answered under its own id
// as params the executor refuses, so its caller is not left waiting; any other as the executor
// answers a line that is no JSON-RPC message, under the id -1.
async fn pass_or_refuse_unreadable(
    executor: &CodexExecutor,
    connection: RelayConnectionId,
    line: &str,
) {
    let request_id = MessageHead::read(line).and_then(|head| head.id.zip(head.method));
    let refusal = match request_id {
        // A passed method names no id the relay mints, so none of its params is read.
        Some((id, method)) if ClientMethod::of(&method) == ClientMethod::Passed => {
            match executor.relay_client_request(connection, line, id, ClientMethod::Passed, None) {
                Ok((relayed, _is_minted)) => forward(executor, relayed).await,
                Err(answer) => {
                    executor.answer_connection(connection, answer);
                }
            }
            return;
        }
        Some((id, _method)) => {
            refuse_unread_params(executor, connection, id);
            return;
        }
        None => json!({ "id": -1, "error": {
            "code": JsonRpcErrorCode::InvalidRequest.code(),
            "message": "The message is no JSON-RPC message.",
        }}),
    };
    executor.answer_connection(connection, refusal.to_string());
}

// Answers the connection `connection`'s request `id` as params the executor refuses, so its caller
// is not left waiting.
fn refuse_unread_params(executor: &CodexExecutor, connection: RelayConnectionId, id: &RawValue) {
    let refusal = json!({ "id": id, "error": {
        "code": JsonRpcErrorCode::InvalidParams.code(),
        "message": "The request's params cannot be read.",
    }});
    executor.answer_connection(connection, refusal.to_string());
}

// Passes `line` on to the executor as it came; the send holds no handle on the executor.
fn forward(executor: &CodexExecutor, line: String) -> impl Future<Output = ()> + Send + use<> {
    let sent = executor.send_line(line);
    async move {
        if let Err(error) = sent.await {
            tracing::warn!(
                error = &error as &(dyn std::error::Error + 'static),
                "a message for the Codex executor could not be sent"
            );
        }
    }
}

#[cfg(test)]
mod tests;
