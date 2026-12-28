//! Codex passes the lead's command rows to helpers. The private file fixes the command
//! and its owner. Codex's event selects the owner, with the child's rollout resolving
//! the default name Codex also supplies for a child without a role.

use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sidekicks_contracts::agent::definition::AgentHooks;
use sidekicks_platforms::{PathRules, real_path, shell_line_command};
use sidekicks_provider::port::agent_hook::{AgentCommand, AgentCommandScope};
use sidekicks_store::database::stored_column::StoredJsonFault;
use tokio::process::Command;

use crate::session::helper_roles::DEFAULT_ROLE;
use crate::shells::{CodexShellKind, read_codex_shells};
use crate::telemetry::rollouts::file::read_helper_role;

mod decision;

#[derive(Deserialize, Serialize)]
enum Commands {
    Lead {
        event: String,
        command: String,
        command_windows: Option<String>,
    },
    Helpers(BTreeMap<String, AgentHooks>),
}

/// Codex sends these events on the lead and independently on each helper. Root lifecycle
/// events and a lead's explicit subscriptions to child starts and stops are distinct.
pub(crate) fn shared_event(event: &str) -> bool {
    matches!(
        event,
        "PreToolUse"
            | "PostToolUse"
            | "PermissionRequest"
            | "UserPromptSubmit"
            | "PreCompact"
            | "PostCompact"
            | "PreModelRequest"
            | "PostModelRequest"
    )
}

/// Takes only the command lines from the native row. Invalid or duplicate variants fail
/// instead of letting an unscoped Windows override survive in Codex's configuration.
pub(super) fn lead_commands(event: &str, handler: &mut Map<String, Value>) -> Option<Vec<u8>> {
    let (command, command_windows) = take_lines(handler)?;
    serde_json::to_vec(&Commands::Lead {
        event: event.to_owned(),
        command,
        command_windows,
    })
    .ok()
}

/// Choose the command on the actual helper host, which can be a POSIX guest.
pub(super) fn helper_command(
    mut handler: Map<String, Value>,
    windows: bool,
) -> Option<Map<String, Value>> {
    let (command, command_windows) = take_lines(&mut handler)?;
    if handler
        .get("async")
        .is_some_and(|value| !value.is_boolean())
    {
        return None;
    }
    if let Some(args) = handler.get("args").filter(|args| !args.is_null())
        && !args.as_array()?.iter().all(Value::is_string)
    {
        return None;
    }
    if let Some(policy) = handler.get("onFailure").filter(|policy| !policy.is_null()) {
        match policy.as_str()? {
            "continue" => {}
            "block" if handler.get("async").and_then(Value::as_bool) != Some(true) => {}
            _ => return None,
        }
    }
    // SessionEnd and Interrupt are dispatched separately. All command rows that
    // reach the helper file use Codex's standard ten-minute default and one-second floor.
    let timeout = match handler.get("timeout") {
        None | Some(Value::Null) => 600,
        Some(seconds) => seconds.as_u64()?.max(1),
    };
    Instant::now().checked_add(Duration::from_secs(timeout))?;
    handler.insert("timeout".to_owned(), Value::from(timeout));
    let selected = if windows {
        command_windows.unwrap_or(command)
    } else {
        command
    };
    handler.insert("command".to_owned(), Value::from(selected));
    Some(handler)
}

fn take_lines(handler: &mut Map<String, Value>) -> Option<(String, Option<String>)> {
    let command = handler.remove("command")?.as_str()?.to_owned();
    let command_windows = match (
        handler.remove("commandWindows"),
        handler.remove("command_windows"),
    ) {
        (Some(Value::String(line)), None) | (None, Some(Value::String(line)))
            if !line.trim().is_empty() =>
        {
            Some(line)
        }
        (None, None) => None,
        _ => return None,
    };
    if command.trim().is_empty() {
        return None;
    }
    Some((command, command_windows))
}

/// Checks the helper declarations in their provider event groups before writing them.
pub(super) fn helper_commands(roles: Map<String, Value>) -> Option<(Vec<u8>, BTreeSet<String>)> {
    let definitions = serde_json::from_value(Value::Object(roles)).ok()?;
    let blocking = blocking_events(&definitions);
    let bytes = serde_json::to_vec(&Commands::Helpers(definitions)).ok()?;
    Some((bytes, blocking))
}

fn blocking_events(roles: &BTreeMap<String, AgentHooks>) -> BTreeSet<String> {
    roles
        .values()
        .flat_map(AgentHooks::as_map)
        .filter(|(_, groups)| {
            groups
                .iter()
                .flat_map(|group| group.hooks.as_slice())
                .any(|row| {
                    row.as_map().get("onFailure").and_then(|v| v.0.as_str()) == Some("block")
                })
        })
        .map(|(name, _)| name.as_str().to_owned())
        .collect()
}

#[derive(Debug, thiserror::Error)]
#[error("Invalid agent hook or event.")]
struct InvalidHook(#[source] Option<StoredJsonFault>);

/// Select the local command by the provider's event envelope. Skip another agent's row
/// before opening its file. Fail if the selected file or the event cannot be verified.
pub fn select_agent_command(
    file: &Path,
    event: &str,
    input: &Map<String, Value>,
) -> io::Result<Option<AgentCommand>> {
    let invalid = || io::Error::new(io::ErrorKind::InvalidData, InvalidHook(None));
    if input.get("hook_event_name").and_then(Value::as_str) != Some(event) {
        return Err(invalid());
    }
    let role = input.get("agent_type").and_then(Value::as_str);
    let scope = if input.contains_key("agent_id") || input.contains_key("agent_type") {
        AgentCommandScope::Helpers
    } else {
        AgentCommandScope::Lead
    };
    let Some(bytes) = scope.read(file)? else {
        return Ok(None);
    };
    let commands: Commands = serde_json::from_slice(&bytes).map_err(|error| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            InvalidHook(Some(StoredJsonFault::from(error))),
        )
    })?;
    match (commands, scope) {
        (Commands::Helpers(mut definitions), AgentCommandScope::Helpers) => {
            let blocks_failure = blocking_events(&definitions).contains(event);
            let Some(hooks) = role.and_then(|name| definitions.remove(name)) else {
                return Ok(None);
            };
            if role == Some(DEFAULT_ROLE)
                && (!hooks.as_map().keys().any(|name| name.as_str() == event)
                    || !uses_default_role(event, input)?)
            {
                return Ok(None);
            }
            Ok(Some(AgentCommand::Handlers {
                hooks,
                shell: shell_command,
                classify: decision::classify,
                blocks_failure,
            }))
        }
        (
            Commands::Lead {
                event: saved,
                command,
                command_windows,
            },
            AgentCommandScope::Lead,
        ) => {
            if saved != event
                || !shared_event(event)
                || ["session_id", "turn_id"].iter().any(|key| {
                    input
                        .get(*key)
                        .and_then(Value::as_str)
                        .is_none_or(str::is_empty)
                })
            {
                return Err(invalid());
            }
            let line = match PathRules::NATIVE {
                PathRules::Posix => command,
                PathRules::Windows => command_windows.unwrap_or(command),
            };
            Ok(Some(AgentCommand::Native(Box::new(shell_command(&line)))))
        }
        _ => Err(invalid()),
    }
}

// The private command runs on the provider's host, with the same selected home.
// SubagentStop names the parent transcript first and the child's separately.
fn uses_default_role(event: &str, input: &Map<String, Value>) -> io::Result<bool> {
    let invalid = || {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "Codex couldn't confirm the Sidekick's role.",
        )
    };
    let field = |key: &str| {
        input
            .get(key)
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .ok_or_else(invalid)
    };
    let session = field("session_id")?;
    let thread = field("agent_id")?;
    field("turn_id")?;
    if thread == session
        || input
            .get("thread_id")
            .is_some_and(|id| id.as_str() != Some(thread))
    {
        return Err(invalid());
    }
    let path = field(if event == "SubagentStop" {
        "agent_transcript_path"
    } else {
        "transcript_path"
    })?;
    let home = std::env::var_os("CODEX_HOME")
        .map(PathBuf::from)
        .filter(|home| home.is_absolute())
        .ok_or_else(invalid)?;
    let role = read_helper_role(&real_path(&home)?, Path::new(path), session, thread)?;
    Ok(role.as_deref() == Some(DEFAULT_ROLE))
}

// Resolve the shell on the machine running the hook, including inside a distribution.
fn shell_command(line: &str) -> Command {
    let search_path = std::env::var("PATH").unwrap_or_default();
    let shells = read_codex_shells(&[("PATH".to_owned(), search_path)]);
    if shells.session_kind != CodexShellKind::PowerShell {
        return shell_line_command(&shells.session_program, line);
    }
    let mut command = Command::new(shells.session_program);
    command.args(["-NoProfile", "-Command"]);
    // As in Codex's command runner, retain a native program's exit 2 through PowerShell.
    // A script with named blocks cannot take trailing top-level statements.
    if PathRules::NATIVE != PathRules::Windows || has_named_blocks(line) {
        command.arg(line);
    } else {
        command.arg(format!(
            "{line}\nif ($?) {{ exit 0 }}\nif ($LASTEXITCODE) {{ exit $LASTEXITCODE }}\nexit 1"
        ));
    }
    command
}

fn has_named_blocks(line: &str) -> bool {
    let mut script = line.trim_start();
    loop {
        let after = if script.starts_with('#') {
            script.split_once('\n')
        } else if script.starts_with("<#") {
            script.split_once("#>")
        } else {
            break;
        };
        let Some((_, tail)) = after else { break };
        script = tail.trim_start();
    }
    if !script.contains('{') {
        return false;
    }
    let mut words = script.split(|c: char| c.is_whitespace() || "{();<>".contains(c));
    let first = words.next().unwrap_or_default();
    let block = |word: &str| {
        ["begin", "process", "end", "clean", "dynamicparam"]
            .iter()
            .any(|name| word.eq_ignore_ascii_case(name))
    };
    let declared = first.eq_ignore_ascii_case("param")
        || first.eq_ignore_ascii_case("using")
        || first.starts_with('[');
    block(first) || (declared && words.any(block))
}
