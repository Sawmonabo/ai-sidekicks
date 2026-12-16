//! The command line a Codex service the daemon starts runs: the listener and the `-c` switches
//! every conversation on it shares, which its kind decides; and the two command hooks the terminal
//! service on the person's own Codex folder runs while the daemon's program dispatches its hook
//! mode, which run that program. Each `-c` value is TOML, whose integers are 64-bit, so the holds
//! below exceed what a JSON number keeps exactly.

use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::Serialize;
use sidekicks_platforms::{
    PathRules, RunningProgramPath, ShellWordRefused, quote_powershell_literal,
    read_running_program_path,
};

use crate::DESCRIPTOR;
use crate::service::home::CodexServiceKind;
use crate::shells::CodexShellKind;

/// The hold of a daemon hook, 10^12 seconds, which no call outlasts and Codex runs without fault:
/// a hook command's `timeout` on the terminal service, a hook row's on the account services, and
/// the hooks entry's tool timeout, since Codex cuts a row's call at the smaller of the two; the
/// code-mode yield takes the same hold in milliseconds, 10^15.
pub(crate) const CODEX_HOOK_TIMEOUT: Duration = Duration::from_secs(1_000_000_000_000);

/// How long a conversation no client holds stays loaded, so a moved one is free to resume soon.
const CODEX_THREAD_UNLOAD_DELAY: Duration = Duration::from_secs(5);

/// The config key of that delay, in whole seconds, which a conversation's own start may also set.
const THREAD_UNLOAD_DELAY_KEY: &str = "thread_unload_delay_secs";

/// The switch that turns Codex's own browser tool off.
const CODEX_BROWSER_OFF_OVERRIDE: &str = "features.browser_use=false";

/// The hook event before each tool call.
const PRE_TOOL_USE_EVENT: &str = "PreToolUse";

/// The hook event after each tool call.
const POST_TOOL_USE_EVENT: &str = "PostToolUse";

/// The terminal service's two command hooks, as the command lines Codex runs for each tool call;
/// each runs the daemon's program, which asks the daemon for the answer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CodexHookCommands {
    /// Runs before each tool call; the daemon may hold or deny the call.
    pub(crate) pre_tool_use: String,
    /// Runs after each tool call.
    pub(crate) post_tool_use: String,
}

/// The hooks the daemon starts the terminal service with.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum TerminalServiceHooks {
    /// None, while the daemon's program dispatches no hook mode.
    NoHooks,
    /// The daemon's two command hooks, running its program as it started.
    Daemon(CodexHookCommands),
    /// The daemon's program was replaced on disk, so no hook of the daemon's can run it.
    ProgramReplaced,
}

/// One hook a running service's command line set, as its `hooks/list` reply lists it: the members
/// the daemon compares.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CodexListedHook {
    /// The hook's event (`PreToolUse`).
    pub(crate) event_name: String,
    /// The command line the service runs.
    pub(crate) command: String,
    /// The hook's timeout, in seconds.
    pub(crate) timeout_seconds: u64,
}

/// What a daemon does with a lasting service it finds running.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LastingServiceVerdict {
    /// Its command line set the hooks this daemon would start it with, so the daemon joins it.
    Adopt,
    /// Its hooks differ from those, or run a program no longer on disk, so it is replaced.
    Restart,
}

/// Why the daemon's hook commands could not be written.
#[derive(Debug, thiserror::Error)]
pub(crate) enum HookCommandError {
    /// The program is no longer the daemon answering this session.
    #[error("the daemon's own program was replaced before its hook could run")]
    ProgramReplaced,
    /// The daemon's program path is not UTF-8 text, which a command line carries.
    #[error("the daemon's program path is not UTF-8 text: {}", .0.display())]
    ProgramPathNotText(PathBuf),
    /// A word cannot be written for the shell Codex runs the hooks in.
    #[error("a hook command word cannot be written for the shell Codex runs it in")]
    Word(#[from] ShellWordRefused),
    /// The system could not name the daemon's own program.
    #[error("the daemon's own program could not be read")]
    ProgramUnread(#[source] io::Error),
}

/// What one service start carries beyond the switches every service the daemon starts shares.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CodexServiceCommandLineInput {
    /// The kind of service it is, which decides the switches every conversation on it shares.
    pub(crate) kind: CodexServiceKind,
    /// `unix://` for the home's own control socket, or `unix://<path>` for a second service that
    /// starts beside the first on one home.
    pub(crate) listen_address: String,
    /// More `key=value` switches another part of the daemon adds, such as the telemetry export or
    /// the terminal service's hooks.
    pub(crate) additional_config_overrides: Vec<String>,
}

/// One matcher group of a hook event, as Codex's `hooks` table reads it.
#[derive(Serialize)]
struct CodexHookMatcher<'command> {
    matcher: &'static str,
    hooks: [CodexCommandHook<'command>; 1],
}

/// One command hook, whose line Codex runs on every system.
#[derive(Serialize)]
struct CodexCommandHook<'command> {
    #[serde(rename = "type")]
    hook_type: &'static str,
    command: &'command str,
    timeout: i64,
}

/// The terminal service's hook commands that run `daemon_program`, the daemon's own program as it
/// started, in its hidden `hook provider` mode for each tool event: the program and its arguments
/// alone, quoted for `shell_kind`, the session's shell. Codex runs a session's hooks in the shell
/// of its one local environment, zsh, bash and sh with `-c`, PowerShell with `-NoProfile -Command`
/// and cmd with `/c`, and through `$SHELL -lc`, `/bin/sh` or `%COMSPEC% /C` only while a session
/// has no single local environment. Fails when the path is not UTF-8 text or a word cannot be
/// written for that shell.
pub(crate) fn compose_daemon_hook_commands(
    daemon_program: &Path,
    shell_kind: CodexShellKind,
) -> Result<CodexHookCommands, HookCommandError> {
    let program = daemon_program
        .to_str()
        .ok_or_else(|| HookCommandError::ProgramPathNotText(daemon_program.to_owned()))?;
    Ok(CodexHookCommands {
        pre_tool_use: compose_daemon_hook_command(program, PRE_TOOL_USE_EVENT, shell_kind)?,
        post_tool_use: compose_daemon_hook_command(program, POST_TOOL_USE_EVENT, shell_kind)?,
    })
}

/// The hooks the daemon starts the terminal service with: none while its program dispatches no
/// hook mode, as `dispatches_hook_mode` says, else the hooks that run that program as it started,
/// read from where it runs now, quoted for `shell_kind`, the session's shell. Fails when the system
/// cannot name the program or its hook commands cannot be written.
pub(crate) fn read_terminal_service_hooks(
    dispatches_hook_mode: bool,
    shell_kind: CodexShellKind,
) -> Result<TerminalServiceHooks, HookCommandError> {
    if !dispatches_hook_mode {
        return Ok(TerminalServiceHooks::NoHooks);
    }
    match read_running_program_path().map_err(HookCommandError::ProgramUnread)? {
        RunningProgramPath::OnDisk(path) => Ok(TerminalServiceHooks::Daemon(
            compose_daemon_hook_commands(&path, shell_kind)?,
        )),
        RunningProgramPath::Replaced => Ok(TerminalServiceHooks::ProgramReplaced),
    }
}

/// Whether the lasting service a daemon finds running can be joined, from `listed`, the hooks its
/// command line set: with `hooks` none, only when it lists none; with the daemon's, only when each
/// of the daemon's events has a hook listed whose command and timeout are the ones composed; never
/// once the daemon's program was replaced. Any difference answers
/// [`LastingServiceVerdict::Restart`], which the daemon's start hands to the planned restart.
/// Never reproduces Codex's own hook hash.
pub(crate) fn compare_daemon_hook_commands(
    listed: &[CodexListedHook],
    hooks: &TerminalServiceHooks,
) -> LastingServiceVerdict {
    let composed = match hooks {
        TerminalServiceHooks::NoHooks if listed.is_empty() => return LastingServiceVerdict::Adopt,
        TerminalServiceHooks::NoHooks | TerminalServiceHooks::ProgramReplaced => {
            return LastingServiceVerdict::Restart;
        }
        TerminalServiceHooks::Daemon(composed) => composed,
    };
    let timeout_seconds = CODEX_HOOK_TIMEOUT.as_secs();
    let is_every_event_listed = composed.events().iter().all(|(event_name, command)| {
        listed.iter().any(|hook| {
            hook.event_name == *event_name
                && hook.command == *command
                && hook.timeout_seconds == timeout_seconds
        })
    });
    if is_every_event_listed {
        LastingServiceVerdict::Adopt
    } else {
        LastingServiceVerdict::Restart
    }
}

/// The daemon's command hooks a running service's command line set, read from `listed`: the
/// command listed on each of the daemon's events; `None` where either event lists none.
pub(crate) fn read_listed_hook_commands(listed: &[CodexListedHook]) -> Option<CodexHookCommands> {
    let command_on = |event_name: &str| {
        listed
            .iter()
            .find(|hook| hook.event_name == event_name)
            .map(|hook| hook.command.clone())
    };
    Some(CodexHookCommands {
        pre_tool_use: command_on(PRE_TOOL_USE_EVENT)?,
        post_tool_use: command_on(POST_TOOL_USE_EVENT)?,
    })
}

/// The arguments after the Codex command for one service the daemon starts: the switches every
/// service shares, Codex's own browser tool off on a service of a kind that turns it off, then
/// the input's. A conversation on a managed account home gets its hooks from its own start, so no
/// hook switch is composed here.
pub(crate) fn compose_codex_service_arguments(input: &CodexServiceCommandLineInput) -> Vec<String> {
    let shared_overrides = [
        format!(
            "features.code_mode.default_exec_yield_time_ms={}",
            CODEX_HOOK_TIMEOUT.as_millis()
        ),
        compose_thread_unload_override(CODEX_THREAD_UNLOAD_DELAY),
        // The session's compaction bound is a share of the whole window, so the limit counts the
        // whole context, Codex's own default, even where a config file chose only what follows
        // the prefix.
        "model_auto_compact_token_limit_scope=\"total\"".to_owned(),
    ];
    let browser_override = input
        .kind
        .is_codex_browser_off()
        .then(|| CODEX_BROWSER_OFF_OVERRIDE.to_owned());
    let overrides = shared_overrides
        .into_iter()
        .chain(browser_override)
        .chain(input.additional_config_overrides.iter().cloned());
    [
        "app-server".to_owned(),
        "--listen".to_owned(),
        input.listen_address.clone(),
    ]
    .into_iter()
    .chain(overrides.flat_map(|config_override| ["-c".to_owned(), config_override]))
    .collect()
}

/// The switch that unloads a conversation no client holds `delay` after its last client left, in
/// whole seconds; a later one on the same command line wins over an earlier one.
pub(crate) fn compose_thread_unload_override(delay: Duration) -> String {
    format!("{THREAD_UNLOAD_DELAY_KEY}={}", delay.as_secs())
}

/// The config entry a throwaway conversation of the driver's own starts with, which unloads it as
/// soon as its last client leaves.
pub(crate) fn compose_own_thread_unload() -> (String, serde_json::Value) {
    (
        THREAD_UNLOAD_DELAY_KEY.to_owned(),
        serde_json::Value::from(0),
    )
}

/// The `key=value` text of one `-c` switch, `value` written by TOML's own writer so any string,
/// quotes, reverse solidi and control characters included, reads back unchanged. Panics on a value
/// TOML cannot write, such as a JSON null.
pub(crate) fn write_config_override(key: &str, value: &impl Serialize) -> String {
    let mut written = String::new();
    value
        .serialize(toml::ser::ValueSerializer::new(&mut written))
        .expect("a config override's value is a TOML value");
    format!("{key}={written}")
}

impl CodexHookCommands {
    // Each event's name and its command line.
    fn events(&self) -> [(&'static str, &str); 2] {
        [
            (PRE_TOOL_USE_EVENT, &self.pre_tool_use),
            (POST_TOOL_USE_EVENT, &self.post_tool_use),
        ]
    }

    /// The `-c` switches, one per event, that the terminal service starts with beside the ones
    /// [`compose_codex_service_arguments`] composes.
    pub(crate) fn config_overrides(&self) -> [String; 2] {
        self.events()
            .map(|(event_name, command)| compose_hook_override(event_name, command))
    }
}

// One event's command, every word quoted for a shell of `shell_kind`: single-quoted for zsh, bash
// and sh, a PowerShell string after its call operator, which runs a quoted program, and cmd's
// quotes. One command per event, so Codex lists and trusts each, and the program knows its event
// even when its input is unread.
fn compose_daemon_hook_command(
    program: &str,
    event_name: &str,
    shell_kind: CodexShellKind,
) -> Result<String, ShellWordRefused> {
    quote_hook_words(
        [
            program,
            "hook",
            "provider",
            "--provider",
            DESCRIPTOR.id,
            "--event",
            event_name,
        ],
        shell_kind,
    )
}

/// A helper command gate receives only the private path. The event arrives on standard input.
pub(crate) fn compose_agent_hook_command(
    file: &Path,
    event_name: &str,
    shell_kind: CodexShellKind,
) -> Result<String, HookCommandError> {
    let RunningProgramPath::OnDisk(program) =
        read_running_program_path().map_err(HookCommandError::ProgramUnread)?
    else {
        return Err(HookCommandError::ProgramReplaced);
    };
    let program = program
        .to_str()
        .ok_or_else(|| HookCommandError::ProgramPathNotText(program.clone()))?;
    let file = file
        .to_str()
        .ok_or_else(|| HookCommandError::ProgramPathNotText(file.to_owned()))?;
    Ok(quote_hook_words(
        [
            program,
            "hook",
            "provider",
            "--provider",
            DESCRIPTOR.id,
            "--event",
            event_name,
            "--hooks",
            file,
        ],
        shell_kind,
    )?)
}

fn quote_hook_words<const N: usize>(
    words: [&str; N],
    shell_kind: CodexShellKind,
) -> Result<String, ShellWordRefused> {
    let words = words.into_iter();
    let quoted = match shell_kind {
        CodexShellKind::Zsh | CodexShellKind::Bash | CodexShellKind::Sh => words
            .map(|word| PathRules::Posix.quote_shell_word(word))
            .collect::<Result<Vec<_>, _>>()?,
        CodexShellKind::PowerShell => ["&".to_owned()]
            .into_iter()
            .chain(words.map(quote_powershell_literal))
            .collect(),
        CodexShellKind::Cmd => words
            .map(|word| PathRules::Windows.quote_shell_word(word))
            .collect::<Result<Vec<_>, _>>()?,
    };
    Ok(quoted.join(" "))
}

/// One hook event's switch, its value written by [`write_config_override`].
fn compose_hook_override(event_name: &str, command: &str) -> String {
    let hook = [CodexHookMatcher {
        matcher: "*",
        hooks: [CodexCommandHook {
            hook_type: "command",
            command,
            timeout: i64::try_from(CODEX_HOOK_TIMEOUT.as_secs())
                .expect("10^12 seconds is a 64-bit integer"),
        }],
    }];
    write_config_override(&format!("hooks.{event_name}"), &hook)
}
