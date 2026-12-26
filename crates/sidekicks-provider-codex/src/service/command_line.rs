//! The command line a Codex service the daemon starts runs: the listener and the `-c` switches
//! every conversation on it shares, which its kind decides; and the two command hooks the terminal
//! service on the person's own Codex folder runs while the daemon's program dispatches its hook
//! mode, which run that program. Each `-c` value is TOML, whose integers are 64-bit, so the holds
//! below exceed what a JSON number keeps exactly.

use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::Serialize;
use serde_json::{Map, Value};
use sidekicks_platforms::{
    PathRules, RunningProgramPath, ShellWordRefused, quote_powershell_literal,
    read_running_program_path,
};
use sidekicks_provider::wsl::GuestHome;

use crate::DESCRIPTOR;
use crate::service::home::CodexServiceKind;
use crate::service::supervisor::CodexService;
use crate::shells::CodexShellKind;
use crate::thread::settings::hook_rows::CodexHookRow;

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

/// The terminal service's hook commands that run `daemon_program`, the daemon's own program as it
/// started, in its hidden `hook provider` mode for each tool event, quoted for the
/// session's `shell_kind`. Codex runs a session's hooks in the shell
/// of its one local environment, zsh, bash and sh with `-c`, PowerShell with `-NoProfile -Command`
/// and cmd with `/c`, and through `$SHELL -lc`, `/bin/sh` or `%COMSPEC% /C` only while a session
/// has no single local environment. Fails when the path is not UTF-8 text or a word cannot be
/// written for that shell.
fn compose_daemon_hook_commands(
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

// Guest paths and commands belong to the same distribution as the provider.
fn hook_program(guest: Option<&GuestHome>) -> Result<RunningProgramPath, HookCommandError> {
    match guest {
        Some(guest) => Ok(RunningProgramPath::OnDisk(guest.daemon_program.clone())),
        None => read_running_program_path().map_err(HookCommandError::ProgramUnread),
    }
}

/// The commands this daemon can dispatch, quoted for the service's shell.
/// Fails when the program cannot be named or a word cannot be quoted.
pub(crate) fn read_terminal_service_hooks(
    dispatches_hook_mode: bool,
    shell_kind: CodexShellKind,
    guest: Option<&GuestHome>,
) -> Result<TerminalServiceHooks, HookCommandError> {
    if !dispatches_hook_mode {
        return Ok(TerminalServiceHooks::NoHooks);
    }
    match hook_program(guest)? {
        RunningProgramPath::OnDisk(path) => Ok(TerminalServiceHooks::Daemon(
            compose_daemon_hook_commands(&path, shell_kind)?,
        )),
        RunningProgramPath::Replaced => Ok(TerminalServiceHooks::ProgramReplaced),
    }
}

/// The arguments after the Codex command for one service the daemon starts: the switches every
/// service shares, Codex's own browser tool off on a service of a kind that turns it off, then
/// the input's. A conversation on a managed account home gets its hooks from its own start, so no
/// hook switch is composed here.
pub(crate) fn compose_codex_service_arguments(input: &CodexServiceCommandLineInput) -> Vec<String> {
    let mut overrides = vec![format!(
        "features.code_mode.default_exec_yield_time_ms={}",
        CODEX_HOOK_TIMEOUT.as_millis()
    )];
    if matches!(
        input.kind,
        CodexServiceKind::Account | CodexServiceKind::Transient
    ) {
        overrides.push(compose_thread_unload_override(CODEX_THREAD_UNLOAD_DELAY));
        // A managed session's compaction bound is a share of the whole window.
        overrides.push("model_auto_compact_token_limit_scope=\"total\"".to_owned());
    }
    if input.kind.is_codex_browser_off() {
        overrides.push(CODEX_BROWSER_OFF_OVERRIDE.to_owned());
    }
    overrides.extend_from_slice(&input.additional_config_overrides);
    [
        "app-server".to_owned(),
        "--listen".to_owned(),
        input.listen_address.clone(),
    ]
    .into_iter()
    .chain(
        overrides
            .into_iter()
            .flat_map(|config_override| ["-c".to_owned(), config_override]),
    )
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
    /// Both declarations used for discovery, launch and verification.
    pub(crate) fn rows(&self) -> Vec<CodexHookRow> {
        vec![
            self.pre_tool_gate("*".to_owned()),
            command_row(POST_TOOL_USE_EVENT, &self.post_tool_use, "*".to_owned()),
        ]
    }

    /// A read-only copy needs only the gate matching its restricted tool set.
    pub(crate) fn pre_tool_gate(&self, matcher: String) -> CodexHookRow {
        command_row(PRE_TOOL_USE_EVENT, &self.pre_tool_use, matcher)
    }
}

fn command_row(event: &str, command: &str, matcher: String) -> CodexHookRow {
    CodexHookRow {
        event: event.to_owned(),
        matcher: Some(matcher),
        handler: Map::from_iter([
            ("type".to_owned(), Value::from("command")),
            ("command".to_owned(), Value::from(command)),
            (
                "timeout".to_owned(),
                Value::from(CODEX_HOOK_TIMEOUT.as_secs()),
            ),
        ]),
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
    let mut command = quote_hook_words(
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
    )?;
    // The IPC check pins both the shell and its parent service. A shell may
    // replace itself with a final external command. Keep it until the child exits.
    if matches!(
        shell_kind,
        CodexShellKind::Zsh | CodexShellKind::Bash | CodexShellKind::Sh
    ) {
        command.push_str("; exit \"$?\"");
    }
    Ok(command)
}

/// A helper command gate receives only the private path. The event arrives on standard input.
pub(crate) fn compose_agent_hook_command(
    file: &Path,
    event_name: &str,
    service: &CodexService,
) -> Result<String, HookCommandError> {
    let dependencies = service.dependencies();
    let RunningProgramPath::OnDisk(program) = hook_program(dependencies.guest.as_deref())? else {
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
        (dependencies.session_shell_kind)(),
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
