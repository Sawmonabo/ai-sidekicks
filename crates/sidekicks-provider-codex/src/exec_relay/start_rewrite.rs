//! A command's start as the relay passes it on. A start a session's call made runs under the
//! command wrapper, which tells the session's channel of it: its own name moved to the wrapper's
//! `--arg0`, a login shell's line run by a non-login shell, and its git and ssh prompts sent to the
//! askpass. Every other start, a side question's copy's among them, runs with the environment that
//! keeps git and ssh from asking anyone.
//!
//! No shell snapshot is taken: every conversation's policy inherits nothing and the daemon composes
//! each command's environment itself, so a snapshot would carry nothing a command reads. The line
//! runs non-login, as Codex's own path runs it beside a snapshot, so no login profile
//! (`.zprofile`, `.bash_profile`, `.profile`) runs over that environment.
//!
//! A start a session's conversation sent is held until its command window's before-capture is
//! written, then sent on; a failed capture lets it run uncovered. A terminate, the undo's stop or
//! its connection's drop while it is held answers it with an error, and it never runs. Its window
//! closes at its process's end, the executor's end included, which takes the after-capture; the
//! wrapper's channel opens no window for a relayed command, so there is no second one.

use std::path::Path;
use std::sync::Arc;

use serde::Deserialize;
use serde_json::{Map, Value};
use sidekicks_contracts::provider::tool_call::ToolCallId;
use sidekicks_platforms::WRAPS_RELAYED_LOGIN_SHELLS_AS_NON_LOGIN;
use sidekicks_policy::shell_commands::{PROVIDER_LINE_SHELLS, unwrap_shell_command_line};
use sidekicks_provider::command::askpass::command_prompt_environment;
use sidekicks_provider::port::command_capture::{
    CommandCapture, CommandWindowEnd, CommandWindowId, CommandWindowOpenError, CommandWindowStart,
};
use sidekicks_std::mutex_lock::lock;
use sidekicks_workspace::git::process::environment::{
    GIT_TERMINAL_PROMPT_OFF, NO_PROMPT_ENVIRONMENT,
};
use tokio::sync::{oneshot, watch};
use tokio_util::sync::CancellationToken;

use crate::exec_relay::executor::{CodexExecutor, ProcessEnd, RelayConnectionId, WatchedAnswer};
use crate::exec_relay::{CodexExecRelay, CommandRecord, RelayedCommand, RelayedThread, forward};
use crate::session::inbound::CodexSessionInbound;
use crate::session::lifecycle_call::CodexLifecycleCall;

/// The wrapper's flags ahead of a relayed command's own words.
const CONVERSATION_FLAG: &str = "--conversation";
const PROCESS_FLAG: &str = "--process";
const ARG0_FLAG: &str = "--arg0";
const TTY_FLAG: &str = "--tty";
const WORDS_SEPARATOR: &str = "--";

/// The flag of a login shell's line, and the one its non-login run takes.
const LOGIN_LINE_FLAG: &str = "-lc";
const LINE_FLAG: &str = "-c";

/// The refusal a held start that was stopped before it ran is answered with.
const STOPPED_START_MESSAGE: &str = "The command was stopped before it started.";

/// A start held until its before-capture: the connection that sent it, the token its stop, a
/// terminate or that connection's drop cancels, and the end of its hold, which a stop waits for.
pub(super) struct HeldStart {
    connection: RelayConnectionId,
    stopped: CancellationToken,
    settled: oneshot::Receiver<()>,
}

/// The start's task's side of a hold: the token a stop cancels, and the sender it drops once the
/// hold settled, its window closed empty where it was stopped.
pub(super) struct StartHold {
    owner: RelayedThread,
    service_start: u64,
    stopped: CancellationToken,
    settled: oneshot::Sender<()>,
}

// How a held start's hold ended.
enum HeldStartEnd {
    // Its before-capture settled, so it goes on, with the window its end closes, `None` where it
    // runs uncovered.
    Released(Option<(Arc<dyn CommandCapture>, CommandWindowId)>),
    // It was stopped, answered with an error and its window closed empty; it never runs.
    Stopped,
}

// The members of a start the relay reads.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct StartRead {
    process_id: String,
    #[serde(default)]
    argv: Vec<String>,
    metadata: Option<StartMetadata>,
    #[serde(default)]
    tty: bool,
    #[serde(default)]
    pipe_stdin: bool,
}

// A start as the relay reads it before its task runs.
#[derive(Deserialize)]
struct StartMessage {
    params: StartRead,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct StartMetadata {
    thread_id: Option<String>,
    turn_id: Option<String>,
    tool_call_id: Option<String>,
}

/// What a relayed start runs under: the wrapper, the session's channel and the askpass.
pub(super) struct WrappedStart<'start> {
    /// The command wrapper's link.
    pub(super) wrapper_program: &'start Path,
    pub(super) guest: bool,
    /// The command askpass's link, which the command's git and ssh prompts run.
    pub(super) askpass_program: &'start Path,
    /// The session's channel folder.
    pub(super) channel_folder: &'start Path,
    /// The variables that reach the channel.
    pub(super) channel_environment: &'start [(String, String)],
    /// The relay's id for the command's process, unique on the executor, which the wrapper pairs
    /// its row by.
    pub(super) executor_process_id: &'start str,
}

/// Adds to the start `params` the environment that keeps git and ssh from asking anyone, for a
/// start no wrapper runs.
pub(super) fn add_no_prompt_environment(params: &mut Map<String, Value>) {
    let environment = params
        .entry("env")
        .or_insert_with(|| Value::Object(Map::new()));
    if let Value::Object(environment) = environment {
        for (name, value) in NO_PROMPT_ENVIRONMENT {
            environment.insert(name.to_owned(), Value::String(value.to_owned()));
        }
    }
}

/// Rewrites the start `params` to run under the wrapper as `wrapped` says: the channel's and the
/// askpass's variables join its environment with git's terminal prompt off, a login shell's line
/// runs non-login with no snapshot the start asks the executor for, and its own name and terminal
/// move to the wrapper's flags.
pub(super) fn wrap_start(params: &mut Map<String, Value>, wrapped: &WrappedStart<'_>) {
    let mut environment = match params.remove("env") {
        Some(Value::Object(environment)) => environment,
        _ => Map::new(),
    };
    for (name, value) in wrapped.channel_environment {
        environment.insert(name.clone(), Value::String(value.clone()));
    }
    let (prompt_variable, prompt_off) = GIT_TERMINAL_PROMPT_OFF;
    environment.insert(
        prompt_variable.to_owned(),
        Value::String(prompt_off.to_owned()),
    );
    for (name, value) in command_prompt_environment(wrapped.askpass_program) {
        environment.insert(name.to_owned(), Value::String(value));
    }
    // The executor restores its own snapshot only for a login shell's words, which the wrapper's
    // now stand ahead of.
    params.remove("shellSnapshot");
    let mut words: Vec<String> =
        params
            .get("argv")
            .and_then(Value::as_array)
            .map_or_default(|words| {
                words
                    .iter()
                    .filter_map(|word| word.as_str().map(str::to_owned))
                    .collect()
            });
    if wrapped.guest || WRAPS_RELAYED_LOGIN_SHELLS_AS_NON_LOGIN {
        run_login_line_without_login(&mut words);
    }
    let mut rewritten = vec![
        wrapped.wrapper_program.to_string_lossy().into_owned(),
        CONVERSATION_FLAG.to_owned(),
        wrapped.channel_folder.to_string_lossy().into_owned(),
        PROCESS_FLAG.to_owned(),
        wrapped.executor_process_id.to_owned(),
    ];
    if let Some(arg0) = params.get("arg0").and_then(Value::as_str) {
        rewritten.extend([ARG0_FLAG.to_owned(), arg0.to_owned()]);
    }
    if params.get("tty").and_then(Value::as_bool) == Some(true) {
        rewritten.push(TTY_FLAG.to_owned());
    }
    rewritten.push(WORDS_SEPARATOR.to_owned());
    rewritten.extend(words);
    params.insert(
        "argv".to_owned(),
        Value::Array(rewritten.into_iter().map(Value::String).collect()),
    );
    params.insert("arg0".to_owned(), Value::Null);
    params.insert("env".to_owned(), Value::Object(environment));
}

impl CodexExecRelay {
    /// Passes the start in `line`, under the relay's own id for its process, on to `executor`,
    /// rewritten as this module says, keeping the command under its call so the person's acts
    /// reach it until its start is refused or its process ends; `is_minted` is whether this start
    /// minted its relay id, so a refusal of a start that reused a live process's id leaves that
    /// process's exit watched. A start held by `held`, the token
    /// [`Self::hold_session_start`] answered, waits until its window's before-capture is written,
    /// its window told it began once the executor took it, and
    /// closed at its process's end, or empty where no start ran. A start that cannot be read
    /// passes as it came.
    pub(super) async fn forward_process_start(
        self: Arc<Self>,
        executor: Arc<CodexExecutor>,
        line: String,
        is_minted: bool,
        held: Option<StartHold>,
    ) {
        // No send below holds the executor, so one that stays alive and never reads lets go of it.
        let Ok(mut message) = serde_json::from_str::<Map<String, Value>>(&line) else {
            let sent = forward(&executor, line);
            drop(executor);
            sent.await;
            return;
        };
        let Some(read) = message
            .get("params")
            .and_then(|params| StartRead::deserialize(params).ok())
        else {
            let sent = forward(&executor, line);
            drop(executor);
            sent.await;
            return;
        };
        let mut started = self.relayed_start(&read);
        if let Some(hold) = &held {
            // A delayed start cannot be reattributed after its session or
            // service changes. A turn change alone keeps the original owner.
            let Some((command, _)) = started.as_mut().filter(|(command, _)| {
                command.session_id == hold.owner.session_id
                    && command.service_start == hold.service_start
            }) else {
                lock(&self.held_starts).remove(&read.process_id);
                if let Some(id) = message.get("id") {
                    executor.refuse_client_request(&id.to_string(), STOPPED_START_MESSAGE);
                }
                return;
            };
            command.executing_run_id = hold.owner.executing_run_id;
        }
        if let Some(Value::Object(params)) = message.get_mut("params") {
            let is_wrapped = match &started {
                Some((command, thread)) if !thread.is_side_question => {
                    self.wrap_relayed_start(params, &executor, command).await
                }
                _ => false,
            };
            if !is_wrapped {
                add_no_prompt_environment(params);
            }
        }
        let call = read.metadata.and_then(|metadata| metadata.tool_call_id);
        let id = message.get("id").map(Value::to_string);
        let Some((((command, thread), call), id)) = started.zip(call).zip(id) else {
            let sent = forward(&executor, Value::Object(message).to_string());
            drop(executor);
            sent.await;
            return;
        };
        let process_id = command.executor_process_id.clone();
        let session_id = command.session_id;
        // Watched before the start goes out, so an end that comes first is kept.
        let mut exited = executor.watch_exit(&process_id);
        let answered = executor.watch_client_answer(id.clone());
        let held = held.map(|hold| {
            let capture = self.dependencies.command_capture.port().cloned();
            (
                hold,
                capture.expect("a capture held a start and stays registered"),
            )
        });
        let service_start = self.current_service_start();
        self.record_command(call.clone(), command.clone(), exited.clone());
        let held_end = match held {
            Some((
                StartHold {
                    stopped,
                    settled,
                    owner,
                    service_start: admitted,
                },
                capture,
            )) => {
                let start = CommandWindowStart {
                    session_id,
                    apart_run: None,
                    // A delayed task must never adopt the next caller on a reused thread.
                    executing_run_id: owner
                        .executing_run_id
                        .filter(|_| owner == thread && admitted == service_start),
                    command: compose_window_command(
                        &read.argv,
                        &self.dependencies.shells.snapshot().line_shells,
                    ),
                    tool_call_id: ToolCallId::new(call.clone())
                        .inspect_err(|error| {
                            tracing::warn!(
                                error = error as &(dyn std::error::Error + 'static),
                                "a relayed command's window names no tool call"
                            );
                        })
                        .ok(),
                };
                let held_end = self
                    .capture_before_start(&executor, &id, &process_id, stopped, capture, start)
                    .await;
                // The stop that waits on the hold hears it settled.
                drop(settled);
                held_end
            }
            None => HeldStartEnd::Released(None),
        };
        let (sent, window) = match held_end {
            HeldStartEnd::Released(window) => (
                Some(forward(&executor, Value::Object(message).to_string())),
                window,
            ),
            // Already answered with an error, so it is never sent on.
            HeldStartEnd::Stopped => (None, None),
        };
        // An executor whose service let it go while it never answers the start is still ended.
        let executor = {
            let held = Arc::downgrade(&executor);
            drop(executor);
            held
        };
        let relay = Arc::downgrade(&self);
        drop(self);
        if let Some(sent) = sent {
            sent.await;
        }
        let answer = answered.await;
        // Told began only once the executor took the start; with no answer, its end came first
        // and nothing ran, so the window closes empty.
        let window = match (window, &answer) {
            (Some((capture, window)), Ok(WatchedAnswer::Taken | WatchedAnswer::TakenUnowned)) => {
                capture.command_began(&window, true).await;
                Some((capture, window))
            }
            (Some((capture, window)), Ok(WatchedAnswer::Refused) | Err(_)) => {
                capture.close_window(window, CommandWindowEnd::Unrun).await;
                None
            }
            (None, _answer) => None,
        };
        let terminate = match answer {
            Ok(WatchedAnswer::Refused) => {
                // A refused start runs nothing, so nothing of it is kept.
                if is_minted && let Some(executor) = executor.upgrade() {
                    executor.forget_exit(&process_id);
                }
                if let Some(relay) = relay.upgrade() {
                    relay.forget_command(&call, &command);
                }
                return;
            }
            // Answered once no connection owned it: it runs on only as a command the relay still
            // holds under its call, as a hold's end judges one.
            Ok(WatchedAnswer::TakenUnowned) => {
                let is_command = relay
                    .upgrade()
                    .is_some_and(|relay| relay.runs_command(&process_id));
                executor.upgrade().filter(|_| !is_command).map(|executor| {
                    forward(&executor, executor.compose_process_terminate(&process_id))
                })
            }
            Ok(WatchedAnswer::Taken) | Err(_) => None,
        };
        if let Some(terminate) = terminate {
            terminate.await;
        }
        let end = exited
            .wait_for(Option::is_some)
            .await
            .ok()
            .and_then(|end| *end);
        if let Some(relay) = relay.upgrade() {
            relay.command_exited(&call, &command, end);
        }
        // The exit, or the executor's end, closes the window, which takes the after-capture.
        if let Some((capture, window)) = window {
            let window_end = match end.and_then(|end| end.exit_code) {
                Some(exit_code) => CommandWindowEnd::Exited {
                    exit_code: Some(exit_code),
                    signal: None,
                },
                None => CommandWindowEnd::Untold,
            };
            capture.close_window(window, window_end).await;
        }
    }

    /// Stops the start of the relay's process `executor_process_id` where it is still held for
    /// its before-capture, answering, where it was, the receiver that ends once its hold settled:
    /// the start is then answered with an error, never runs, and its window closes empty.
    pub(super) fn stop_held_start(
        &self,
        executor_process_id: &str,
    ) -> Option<oneshot::Receiver<()>> {
        let held = lock(&self.held_starts).remove(executor_process_id)?;
        held.stopped.cancel();
        Some(held.settled)
    }

    /// Stops, as [`Self::stop_held_start`] does, every start the connection `connection` sent
    /// that is still held.
    pub(super) fn stop_held_starts_of(&self, connection: RelayConnectionId) {
        lock(&self.held_starts).retain(|_process, held| {
            let is_kept = held.connection != connection;
            if !is_kept {
                held.stopped.cancel();
            }
            is_kept
        });
    }

    /// Holds the start in `line`, the relayed request the connection `connection` of a session's
    /// conversation sent under a minted id, until its before-capture, answering the task's side of
    /// the hold; `None`, holding nothing, for a start no session's call made or while no capture is
    /// registered. Taken before the start's task runs, so a terminate or a drop handled first
    /// finds it.
    pub(super) fn hold_session_start(
        &self,
        connection: RelayConnectionId,
        line: &str,
    ) -> Option<StartHold> {
        self.dependencies.command_capture.port()?;
        let read = serde_json::from_str::<StartMessage>(line).ok()?.params;
        let (command, owner) = self.relayed_start(&read)?;
        Some(self.hold_start(&read.process_id, connection, owner, command.service_start))
    }

    // Holds the start of the relay's process `process_id`, which the connection `connection`
    // sent, answering the task's side of the hold.
    fn hold_start(
        &self,
        process_id: &str,
        connection: RelayConnectionId,
        owner: RelayedThread,
        service_start: u64,
    ) -> StartHold {
        let stopped = CancellationToken::new();
        let (settled, settling) = oneshot::channel();
        lock(&self.held_starts).insert(
            process_id.to_owned(),
            HeldStart {
                connection,
                stopped: stopped.clone(),
                settled: settling,
            },
        );
        StartHold {
            stopped,
            settled,
            owner,
            service_start,
        }
    }

    // Opens `start`'s window on `capture` while the start of the relay's process `process_id`,
    // the request `id` on `executor`, is held, and lets the hold go once the open settled: the
    // start goes on with the window, or with none where the open failed, which the capture
    // recorded as run uncovered. Where `stopped` is cancelled first, the start is answered with an
    // error at once and its window, once opened, closed empty.
    async fn capture_before_start(
        &self,
        executor: &CodexExecutor,
        id: &str,
        process_id: &str,
        stopped: CancellationToken,
        capture: Arc<dyn CommandCapture>,
        start: CommandWindowStart,
    ) -> HeldStartEnd {
        let mut opening = capture.open_window(start);
        let opened = tokio::select! {
            opened = &mut opening => Some(opened),
            () = stopped.cancelled() => None,
        };
        // Whichever takes the hold out first decides: the open going on, or a stop.
        let is_released = lock(&self.held_starts).remove(process_id).is_some();
        match (opened, is_released) {
            (Some(opened), true) => HeldStartEnd::Released(
                opened_window(opened).map(|window| (Arc::clone(&capture), window)),
            ),
            (opened, _is_released) => {
                executor.refuse_client_request(id, STOPPED_START_MESSAGE);
                let opened = match opened {
                    Some(opened) => opened,
                    None => opening.await,
                };
                if let Ok(window) = opened {
                    capture.close_window(window, CommandWindowEnd::Unrun).await;
                }
                HeldStartEnd::Stopped
            }
        }
    }

    // An approval can follow item/started. Let that same conversation pair
    // its provisional row, including a retry after a denied sandbox attempt.
    pub(super) fn record_command(
        &self,
        call: String,
        command: RelayedCommand,
        exited: watch::Receiver<Option<ProcessEnd>>,
    ) {
        let session = command.session_id;
        let thread = command.thread_id.clone();
        let key = (session, call.clone());
        {
            let mut commands = lock(&self.commands);
            if let Some(previous) = commands.get(&key) {
                let prior = &previous.command;
                if previous.end().is_none()
                    || prior.service_start != command.service_start
                    || command.executing_run_id.is_none()
                    || prior.executing_run_id != command.executing_run_id
                    || prior.thread_id != thread
                    || prior.turn_id != command.turn_id
                {
                    return;
                }
            }
            commands.insert(key, CommandRecord { command, exited });
        }
        if let Some(service) = self.service.upgrade() {
            let _closed = service.push_thread_item(
                &session,
                &thread,
                CodexSessionInbound::Lifecycle(CodexLifecycleCall::RefreshCommand {
                    item_id: call,
                }),
            );
        }
    }

    // The command a start a session's call made runs and its admitted thread;
    // `None` for a start no call of a session's conversation made.
    fn relayed_start(&self, read: &StartRead) -> Option<(RelayedCommand, RelayedThread)> {
        let metadata = read.metadata.as_ref()?;
        metadata.tool_call_id.as_ref()?;
        let thread =
            (self.thread_sessions)(metadata.thread_id.as_deref()?, metadata.turn_id.as_deref())?;
        Some((
            RelayedCommand {
                session_id: thread.session_id,
                executing_run_id: thread.executing_run_id,
                thread_id: metadata.thread_id.clone()?,
                turn_id: metadata.turn_id.clone(),
                executor_process_id: read.process_id.clone(),
                accepts_input: read.tty || read.pipe_stdin,
                has_terminal: read.tty,
                service_start: self.current_service_start(),
            },
            thread,
        ))
    }

    // Wraps the start in `params` for its session's channel, answering whether it did: left as it
    // is, logged, where the channel cannot be opened, or while no running commands are registered
    // or no executor runs.
    async fn wrap_relayed_start(
        &self,
        params: &mut Map<String, Value>,
        executor: &CodexExecutor,
        command: &RelayedCommand,
    ) -> bool {
        let session_id = command.session_id;
        let channel = match self.session_channel(session_id, executor).await {
            Ok(Some(channel)) => channel,
            Ok(None) => {
                tracing::debug!(
                    %session_id,
                    "a Codex session's command channel has no running commands or executor to \
                     follow; its command runs unwrapped"
                );
                return false;
            }

            Err(error) => {
                tracing::warn!(
                    %session_id,
                    error = &error as &(dyn std::error::Error + 'static),
                    "a Codex session's command channel could not be opened; its command runs \
                     unwrapped"
                );
                return false;
            }
        };
        let (wrapper_program, askpass_program) = channel.channel.programs(
            &self.dependencies.wrapper_program,
            &self.dependencies.askpass_program,
        );
        wrap_start(
            params,
            &WrappedStart {
                wrapper_program,
                askpass_program,
                guest: executor.runs_in_distribution(),
                channel_folder: channel.channel.folder(),
                channel_environment: &channel.environment,
                executor_process_id: &command.executor_process_id,
            },
        );
        true
    }
}

// The window `opened` answers, `None` where the command runs with none, logged as the open went.
fn opened_window(
    opened: Result<CommandWindowId, CommandWindowOpenError>,
) -> Option<CommandWindowId> {
    match opened {
        Ok(window) => Some(window),
        Err(CommandWindowOpenError::Refused(refusal)) => {
            tracing::debug!(
                error = &refusal as &(dyn std::error::Error + 'static),
                "a relayed command runs with no capture window to cover"
            );
            None
        }
        Err(error @ CommandWindowOpenError::CaptureFailed(_)) => {
            tracing::warn!(
                error = &error as &(dyn std::error::Error + 'static),
                "a relayed command runs with no capture window"
            );
            None
        }
    }
}

// Interpret the original argv exactly as a stored provider command. The runtime
// rewrite of login flags happens only on the executor's copy.
fn compose_window_command(words: &[String], line_shells: &[impl AsRef<Path>]) -> String {
    let Ok(command) = shlex::try_join(words.iter().map(String::as_str)) else {
        return words.join(" ");
    };
    unwrap_shell_command_line(&command, line_shells).into_owned()
}

// Turns `[shell, "-lc", line, ...]` for a shell Codex derives a login line for, by file name, into
// `[shell, "-c", line, ...]`; any other start is left as it is.
fn run_login_line_without_login(words: &mut [String]) {
    let [shell, flag, _line, ..] = words else {
        return;
    };
    if is_line_shell(shell) && flag == LOGIN_LINE_FLAG {
        LINE_FLAG.clone_into(flag);
    }
}

// Whether `shell` is, by file name, a shell Codex derives a line for.
fn is_line_shell(shell: &str) -> bool {
    Path::new(shell)
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| PROVIDER_LINE_SHELLS.contains(&name))
}
