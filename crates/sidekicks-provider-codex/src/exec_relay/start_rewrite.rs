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
use sidekicks_platforms::{PathRules, WRAPS_RELAYED_LOGIN_SHELLS_AS_NON_LOGIN};
use sidekicks_policy::shell_commands::{PROVIDER_LINE_SHELLS, unwrap_shell_command_line};
use sidekicks_provider::command::askpass::command_prompt_environment;
use sidekicks_provider::port::command_capture::{
    CommandCapture, CommandWindowEnd, CommandWindowId, CommandWindowOpenError, CommandWindowStart,
};
use sidekicks_std::mutex_lock::lock;
use sidekicks_workspace::git::process::attribution::{CommandOwner, command_environment};
use sidekicks_workspace::git::process::environment::{
    GIT_TERMINAL_PROMPT_OFF, NO_PROMPT_ENVIRONMENT,
};
use tokio::sync::{oneshot, watch};
use tokio_util::sync::CancellationToken;

use crate::exec_relay::channel::ChannelReservation;
use crate::exec_relay::executor::{CodexExecutor, ProcessEnd, RelayConnectionId, WatchedAnswer};
use crate::exec_relay::session_environments::SessionEnvironmentKind;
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

/// A start held through capture and enqueue. The stop token belongs to its exact
/// connection, including across restarts where an executor can reuse a connection id.
pub(super) struct HeldStart {
    stopped: CancellationToken,
    settled: oneshot::Receiver<()>,
}

/// The start's task's side of a hold: the token a stop cancels, and the sender it drops once the
/// hold settled, its window closed empty where it was stopped.
struct StartHold {
    stopped: CancellationToken,
    _settled: oneshot::Sender<()>,
}

// The request's connection, thread and original reservation, captured before spawning.
// A retry receives its own admission. No wait can move this start to another channel.
struct StartAdmission {
    closed: CancellationToken,
    kind: SessionEnvironmentKind,
    channel: Option<Arc<ChannelReservation>>,
    hold: Option<StartHold>,
}

impl StartAdmission {
    // Do not keep the channel lock across a provider, capture or filesystem wait.
    // Both publishing a command and delivering its start serialize with retirement.
    fn commit<T>(
        &self,
        relay: &CodexExecRelay,
        executor: &CodexExecutor,
        command: &RelayedCommand,
        commit: impl FnOnce() -> T,
    ) -> Option<T> {
        let current = (relay.thread_sessions)(&command.thread_id, command.turn_id.as_deref())?;
        if current.session_id != command.session_id || current.kind != self.kind {
            return None;
        }
        let channels = lock(&relay.channels);
        if let Some(expected) = &self.channel {
            let slot = channels.get(&command.session_id)?;
            if !Arc::ptr_eq(expected, slot) || slot.opened.get()?.ended.is_cancelled() {
                return None;
            }
        }
        if self.closed.is_cancelled()
            || self
                .hold
                .as_ref()
                .is_some_and(|hold| hold.stopped.is_cancelled())
            || command.service_start != relay.current_service_start()
            || !executor.is_running()
            || !lock(&relay.executor)
                .as_deref()
                .is_some_and(|live| std::ptr::eq(live, executor))
        {
            return None;
        }
        Some(commit())
    }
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
    /// Capture the request's owner and install its stop hold before returning the task.
    /// A service process has no session grant. It can still report a command for observation.
    pub(super) fn forward_process_start(
        self: Arc<Self>,
        executor: Arc<CodexExecutor>,
        line: String,
        is_minted: bool,
        connection: RelayConnectionId,
    ) -> impl Future<Output = ()> + Send {
        let mut message = serde_json::from_str::<Map<String, Value>>(&line).ok();
        let read = message
            .as_ref()
            .and_then(|message| message.get("params"))
            .filter(|params| params.is_object())
            .and_then(|params| StartRead::deserialize(params).ok());
        let started = read.as_ref().and_then(|read| self.relayed_start(read));
        let client = executor.process_connection(connection);
        let admission = started.as_ref().and_then(|(command, owner)| {
            let (environment, closed) = client.as_ref()?;
            if closed.is_cancelled() {
                return None;
            }
            let mut channel = None;
            let mut hold = None;
            if let Some(environment) = environment {
                if environment.session_id != command.session_id || environment.kind != owner.kind {
                    return None;
                }
                if owner.kind != SessionEnvironmentKind::Copy {
                    if self.dependencies.command_output.port().is_some()
                        && executor.process().is_some()
                    {
                        channel = Some(self.channel_for_start(command.session_id)?);
                    }
                    if is_minted && self.dependencies.command_capture.port().is_some() {
                        hold = Some(self.hold_start(&command.executor_process_id, closed));
                    }
                }
            }
            Some(StartAdmission {
                closed: closed.clone(),
                kind: owner.kind,
                channel,
                hold,
            })
        });
        async move {
            let Some(id) = message
                .as_ref()
                .and_then(|message| message.get("id"))
                .map(Value::to_string)
            else {
                let sent = forward(&executor, line);
                drop(executor);
                sent.await;
                return;
            };
            let Some((command, _)) = started else {
                // Service tools can start without a thread. A session start naming a
                // conversation and a tool call must still have that registered owner.
                let named = read
                    .as_ref()
                    .and_then(|read| read.metadata.as_ref())
                    .is_some_and(|meta| meta.thread_id.is_some() && meta.tool_call_id.is_some());
                if client
                    .as_ref()
                    .is_none_or(|(env, closed)| closed.is_cancelled() || (named && env.is_some()))
                {
                    executor.refuse_client_request(&id, STOPPED_START_MESSAGE);
                    return;
                }
                if let Some(Value::Object(params)) = message
                    .as_mut()
                    .and_then(|message| message.get_mut("params"))
                {
                    add_no_prompt_environment(params);
                }
                let sent = forward(
                    &executor,
                    message.map_or(line, |message| Value::Object(message).to_string()),
                );
                drop(executor);
                sent.await;
                return;
            };
            let Some(admission) = admission else {
                executor.refuse_client_request(&id, STOPPED_START_MESSAGE);
                return;
            };
            let mut message = message.expect("a named start has a message");
            let read = read.expect("a named start has parameters");
            let call = read
                .metadata
                .and_then(|metadata| metadata.tool_call_id)
                .expect("a relayed command has a call");
            let process_id = command.executor_process_id.clone();
            let session_id = command.session_id;
            let params = message
                .get_mut("params")
                .and_then(Value::as_object_mut)
                .expect("the start was read from an object");
            if let Some(slot) = &admission.channel {
                if let Err(error) = self
                    .wrap_relayed_start(params, &executor, &command, slot)
                    .await
                {
                    tracing::warn!(
                        %session_id,
                        error = &error as &(dyn std::error::Error + 'static),
                        "a Codex command could not use its reserved channel"
                    );
                    if admission.hold.is_some() {
                        lock(&self.held_starts).remove(&process_id);
                    }
                    executor.refuse_client_request(&id, STOPPED_START_MESSAGE);
                    return;
                }
            } else {
                add_no_prompt_environment(params);
            }
            // Install the exit watch before publishing the row, even if capture is disabled.
            let mut exited = executor.watch_exit(&process_id);
            let answered = executor.watch_client_answer(id.clone());
            let published = admission.commit(&self, &executor, &command, || {
                self.record_command(call.clone(), command.clone(), exited.clone())
            });
            let held_end = if let Some(inserted) = published {
                if inserted && let Some(service) = self.service.upgrade() {
                    let _closed = service.push_thread_item(
                        &session_id,
                        &command.thread_id,
                        CodexSessionInbound::Lifecycle(CodexLifecycleCall::RefreshCommand {
                            item_id: call.clone(),
                        }),
                    );
                }
                if let Some(hold) = &admission.hold {
                    let capture = self
                        .dependencies
                        .command_capture
                        .port()
                        .cloned()
                        .expect("capture stays registered through its hold");
                    let start = CommandWindowStart {
                        session_id,
                        apart_run: None,
                        executing_run_id: command.executing_run_id,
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
                    self.capture_before_start(&executor, &id, hold.stopped.clone(), capture, start)
                        .await
                } else {
                    HeldStartEnd::Released(None)
                }
            } else {
                executor.refuse_client_request(&id, STOPPED_START_MESSAGE);
                HeldStartEnd::Stopped
            };
            // A full input queue cannot retain the executor or move a start to a later grant.
            let stopped = admission
                .hold
                .as_ref()
                .map(|hold| hold.stopped.clone())
                .unwrap_or_default();
            let reserved = executor.reserve_line(admission.closed.clone(), stopped);
            let relay = Arc::downgrade(&self);
            let weak = Arc::downgrade(&executor);
            drop(self);
            drop(executor);
            let executor = weak;
            let window = match held_end {
                HeldStartEnd::Released(window) => {
                    let line = Value::Object(message).to_string();
                    let permit = reserved.await;
                    let live = executor.upgrade();
                    let relay = relay.upgrade();
                    let sent =
                        if let (Some(relay), Some(live), Some(permit)) = (&relay, &live, permit) {
                            admission.commit(relay, live, &command, || {
                                if admission.hold.is_some()
                                    && lock(&relay.held_starts).remove(&process_id).is_none()
                                {
                                    return false;
                                }
                                permit.send(line);
                                true
                            }) == Some(true)
                        } else {
                            false
                        };
                    if !sent {
                        if admission.hold.is_some()
                            && let Some(relay) = relay
                        {
                            lock(&relay.held_starts).remove(&process_id);
                        }
                        if let Some(live) = live {
                            live.refuse_client_request(&id, STOPPED_START_MESSAGE);
                        }
                    }
                    window
                }
                HeldStartEnd::Stopped => {
                    if admission.hold.is_some()
                        && let Some(relay) = relay.upgrade()
                    {
                        lock(&relay.held_starts).remove(&process_id);
                    }
                    None
                }
            };
            let answer = answered.await;
            // Told began only once the executor took the start; with no answer, its end came first
            // and nothing ran, so the window closes empty.
            let window = match (window, &answer) {
                (
                    Some((capture, window)),
                    Ok(WatchedAnswer::Taken | WatchedAnswer::TakenUnowned),
                ) => {
                    capture.command_began(&window, true).await;
                    Some((capture, window))
                }
                (Some((capture, window)), Ok(WatchedAnswer::Refused) | Err(_)) => {
                    capture.close_window(window, CommandWindowEnd::Unrun).await;
                    None
                }
                (None, _answer) => None,
            };
            drop(admission);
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

    // Dropping the connection queue cancels exactly its children.
    fn hold_start(&self, process_id: &str, closed: &CancellationToken) -> StartHold {
        let stopped = closed.child_token();
        let (settled, settling) = oneshot::channel();
        lock(&self.held_starts).insert(
            process_id.to_owned(),
            HeldStart {
                stopped: stopped.clone(),
                settled: settling,
            },
        );
        StartHold {
            stopped,
            _settled: settled,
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
        stopped: CancellationToken,
        capture: Arc<dyn CommandCapture>,
        start: CommandWindowStart,
    ) -> HeldStartEnd {
        let mut opening = capture.open_window(start);
        let opened = tokio::select! {
            opened = &mut opening => Some(opened),
            () = stopped.cancelled() => None,
        };
        // Keep the hold through any remaining wait on the executor's queue.
        match (opened, !stopped.is_cancelled()) {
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
    ) -> bool {
        let key = (command.session_id, call);
        {
            let mut commands = lock(&self.commands);
            if let Some(previous) = commands.get(&key) {
                let prior = &previous.command;
                if previous.end().is_none()
                    || prior.service_start != command.service_start
                    || command.executing_run_id.is_none()
                    || prior.executing_run_id != command.executing_run_id
                    || prior.thread_id != command.thread_id
                    || prior.turn_id != command.turn_id
                {
                    return false;
                }
            }
            commands.insert(
                key,
                CommandRecord {
                    command,
                    exited,
                    detached: false,
                },
            );
        }
        true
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

    // Only the known absence of a process or running commands allows this path
    // to run unwrapped. A failed channel never grants a different way to run.
    async fn wrap_relayed_start(
        &self,
        params: &mut Map<String, Value>,
        executor: &CodexExecutor,
        command: &RelayedCommand,
        slot: &Arc<ChannelReservation>,
    ) -> std::io::Result<()> {
        let Some(channel) = self
            .session_channel(command.session_id, executor, slot)
            .await?
        else {
            add_no_prompt_environment(params);
            return Ok(());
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
        if let Some(run) = command.executing_run_id
            && let Some(env) = params.get_mut("env").and_then(Value::as_object_mut)
        {
            let pairs = command_environment(
                CommandOwner {
                    session_id: command.session_id,
                    run_id: run,
                },
                wrapper_program,
                if executor.runs_in_distribution() {
                    PathRules::Posix
                } else {
                    PathRules::NATIVE
                },
                |name| env.get(name)?.as_str().map(str::to_owned),
            );
            for (name, value) in pairs {
                env.insert(name, Value::String(value));
            }
        }
        Ok(())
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
