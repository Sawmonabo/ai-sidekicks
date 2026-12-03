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

use std::path::Path;
use std::sync::Arc;

use serde::Deserialize;
use serde_json::{Map, Value};
use sidekicks_platforms::{WRAPS_RELAYED_LOGIN_SHELLS_AS_NON_LOGIN, wraps_relayed_command};
use sidekicks_policy::shell_commands::PROVIDER_LINE_SHELLS;
use sidekicks_workspace::git::process::environment::{
    GIT_TERMINAL_PROMPT_OFF, NO_PROMPT_ENVIRONMENT,
};

use crate::command::askpass::command_prompt_environment;
use crate::driver::codex::exec_relay::executor::{CodexExecutor, WatchedAnswer};
use crate::driver::codex::exec_relay::{CodexExecRelay, RelayedCommand, forward};

/// The wrapper's flags ahead of a relayed command's own words.
const CONVERSATION_FLAG: &str = "--conversation";
const PROCESS_FLAG: &str = "--process";
const ARG0_FLAG: &str = "--arg0";
const TTY_FLAG: &str = "--tty";
const WORDS_SEPARATOR: &str = "--";

/// The flag of a login shell's line, and the one its non-login run takes.
const LOGIN_LINE_FLAG: &str = "-lc";
const LINE_FLAG: &str = "-c";

// The members of a start the relay reads.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct StartRead {
    process_id: String,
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
    tool_call_id: Option<String>,
}

/// What a relayed start runs under: the wrapper, the session's channel and the askpass.
pub(super) struct WrappedStart<'start> {
    /// The command wrapper's link.
    pub(super) wrapper_program: &'start Path,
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
    if WRAPS_RELAYED_LOGIN_SHELLS_AS_NON_LOGIN {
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

/// Codex's own id for a process it started under `own_process_id`, which Codex writes as that
/// id, a dash and a fresh UUID.
pub(super) fn terminal_process_id(own_process_id: &str) -> &str {
    own_process_id
        .split_once('-')
        .map_or(own_process_id, |(terminal, _fresh)| terminal)
}

impl CodexExecRelay {
    /// Passes the start in `line`, under the relay's own id for its process, on to `executor`,
    /// rewritten as this module says, keeping the command under its call so the person's acts
    /// reach it until its start is refused or its process ends; `own_process_id` is the id its
    /// connection gave the process, and `is_minted` whether this start minted its relay id, so a
    /// refusal of a start that reused a live process's id leaves that process's exit watched. A
    /// start that cannot be read passes as it came.
    pub(super) async fn forward_process_start(
        self: Arc<Self>,
        executor: Arc<CodexExecutor>,
        line: String,
        own_process_id: String,
        is_minted: bool,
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
        let started = self.relayed_start(&read, &own_process_id);
        if let Some(Value::Object(params)) = message.get_mut("params") {
            let is_wrapped = match &started {
                Some((command, false)) if wraps_relayed_command(read.tty) => {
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
        let Some((((command, _is_side_question), call), id)) = started.zip(call).zip(id) else {
            let sent = forward(&executor, Value::Object(message).to_string());
            drop(executor);
            sent.await;
            return;
        };
        let process_id = command.executor_process_id.clone();
        // Watched before the start goes out, so an end that comes first is kept.
        let mut exited = executor.watch_exit(&process_id);
        let answered = executor.watch_client_answer(id);
        self.record_command(call.clone(), command);
        let sent = forward(&executor, Value::Object(message).to_string());
        // An executor whose service let it go while it never answers the start is still ended.
        let executor = {
            let held = Arc::downgrade(&executor);
            drop(executor);
            held
        };
        let relay = Arc::downgrade(&self);
        drop(self);
        sent.await;
        let terminate = match answered.await {
            Ok(WatchedAnswer::Refused) => {
                // A refused start runs nothing, so nothing of it is kept.
                if is_minted && let Some(executor) = executor.upgrade() {
                    executor.forget_exit(&process_id);
                }
                if let Some(relay) = relay.upgrade() {
                    relay.forget_command(&call);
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
            relay.command_exited(&call, end);
        }
    }

    // The command a start a session's call made runs, and whether it is a side question's copy's;
    // `None` for a start no call of a session's conversation made.
    fn relayed_start(
        &self,
        read: &StartRead,
        own_process_id: &str,
    ) -> Option<(RelayedCommand, bool)> {
        let metadata = read.metadata.as_ref()?;
        metadata.tool_call_id.as_ref()?;
        let thread_id = metadata.thread_id.clone()?;
        let thread = (self.thread_sessions)(&thread_id)?;
        Some((
            RelayedCommand {
                session_id: thread.session_id,
                thread_id,
                executor_process_id: read.process_id.clone(),
                terminal_process_id: terminal_process_id(own_process_id).to_owned(),
                accepts_input: read.tty || read.pipe_stdin,
                has_terminal: read.tty,
                service_start: self.current_service_start(),
            },
            thread.is_side_question,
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
        wrap_start(
            params,
            &WrappedStart {
                wrapper_program: &self.dependencies.wrapper_program,
                askpass_program: &self.dependencies.askpass_program,
                channel_folder: channel.channel.folder(),
                channel_environment: &channel.environment,
                executor_process_id: &command.executor_process_id,
            },
        );
        true
    }
}

// Turns `[shell, "-lc", line, ...]` for a shell Codex derives a login line for, by file name, into
// `[shell, "-c", line, ...]`; any other start is left as it is.
fn run_login_line_without_login(words: &mut [String]) {
    let [shell, flag, _line, ..] = words else {
        return;
    };
    let is_login_shell = Path::new(shell.as_str())
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| PROVIDER_LINE_SHELLS.contains(&name));
    if is_login_shell && flag == LOGIN_LINE_FLAG {
        LINE_FLAG.clone_into(flag);
    }
}
