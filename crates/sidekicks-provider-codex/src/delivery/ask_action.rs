//! The full command goes on the card and into the provider's session cache. Only the prefix
//! proposed by the provider belongs in the project's rule file.

use std::path::PathBuf;

use serde_json::{Map, Value};
use sidekicks_contracts::approval::RememberedScopeKind;
use sidekicks_contracts::mcp::server::McpToolName;
use sidekicks_policy::shell_commands::{ShellLineReader, unwrap_shell_command_line};
use sidekicks_provider::background_work::{BackgroundWorkForms, refuse_shell_command};
use sidekicks_provider::port::permission_ask::{
    CommandRuleOffer, CommandSyntax, McpToolAsk, ProviderAskAction,
};
use sidekicks_provider::record_readers::read_non_empty_string;

use crate::app_server_protocol::{
    ITEM_COMMAND_EXECUTION_REQUEST_APPROVAL_METHOD, ITEM_FILE_CHANGE_REQUEST_APPROVAL_METHOD,
    MCP_SERVER_ELICITATION_REQUEST_METHOD,
};
use crate::written_names::qualify_codex_tool_names;

// The answer that keeps an allow for the rest of the conversation, on a command's ask.
const CODEX_SESSION_DECISION: &str = "acceptForSession";

// A tool server's approval names the scopes it keeps an allow for in `_meta.persist`.
const CODEX_PERSIST_SESSION: &str = "session";

/// What a held Codex approval would do, and the scopes a rule on it may take.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CodexAskReading {
    /// What the held call would do.
    pub(crate) action: ProviderAskAction,
    /// The scopes a standing rule on it may take.
    pub(crate) rule_scopes: Vec<RememberedScopeKind>,
    /// The exact session choice and proposed project prefix, if any.
    pub(crate) command_rule: Option<CommandRuleOffer>,
    /// The refusal of a command that starts a provider's background work, read from the line the
    /// ask runs; `None` for every other ask.
    pub(crate) command_refusal: Option<&'static str>,
}

/// Reads one approval from its method and its untrusted params. `changed_paths` are the files the
/// change item a file-change ask names will touch, read from that item, since such an ask names no
/// file itself. `called_tool` is the identity resolved from the elicitation and open calls.
/// No other ask reads them. A command's line is read on `reader`, the ask's own, which runs on the
/// daemon-wide shell-line bound's blocking thread, and shown without the `-lc` wrapper of any of
/// `line_shells`, the shells Codex starts a command's line with, or of a system shell.
pub(crate) fn read_codex_ask_action(
    method: &str,
    params: &Map<String, Value>,
    changed_paths: &[String],
    called_tool: Option<&McpToolAsk>,
    background_work: &BackgroundWorkForms,
    line_shells: &[PathBuf],
    reader: &mut ShellLineReader,
) -> CodexAskReading {
    match method {
        ITEM_COMMAND_EXECUTION_REQUEST_APPROVAL_METHOD => {
            read_command_ask(params, background_work, line_shells, reader)
        }
        ITEM_FILE_CHANGE_REQUEST_APPROVAL_METHOD => CodexAskReading {
            action: ProviderAskAction::FileChange {
                paths: changed_paths.to_vec(),
            },
            rule_scopes: if changed_paths.len() == 1 {
                vec![RememberedScopeKind::Session]
            } else {
                Vec::new()
            },
            command_rule: None,
            command_refusal: None,
        },
        MCP_SERVER_ELICITATION_REQUEST_METHOD => read_tool_server_ask(method, params, called_tool),
        _ => CodexAskReading {
            action: ProviderAskAction::Tool {
                tool_name: method.to_owned(),
            },
            rule_scopes: Vec::new(),
            command_rule: None,
            command_refusal: None,
        },
    }
}

fn read_command_ask(
    params: &Map<String, Value>,
    background_work: &BackgroundWorkForms,
    line_shells: &[PathBuf],
    reader: &mut ShellLineReader,
) -> CodexAskReading {
    let command = read_non_empty_string(params, "command").unwrap_or_default();
    if params.get("kind").and_then(Value::as_str) == Some("writeStdin") {
        return CodexAskReading {
            action: ProviderAskAction::CommandInput {
                input: read_written_input(command),
            },
            rule_scopes: Vec::new(),
            command_rule: None,
            command_refusal: None,
        };
    }
    let decisions = params.get("availableDecisions").and_then(Value::as_array);
    let offers_session = decisions.is_some_and(|choices| {
        choices
            .iter()
            .any(|choice| choice.as_str() == Some(CODEX_SESSION_DECISION))
    });
    // A network approval carries no command, so its host is read first.
    let host = params
        .get("networkApprovalContext")
        .and_then(Value::as_object)
        .and_then(|network| read_non_empty_string(network, "host"));
    if let Some(host) = host {
        return CodexAskReading {
            action: ProviderAskAction::Network {
                host: host.to_owned(),
                url: None,
            },
            rule_scopes: if decisions.is_none() || offers_session {
                vec![RememberedScopeKind::Session, RememberedScopeKind::Project]
            } else {
                Vec::new()
            },
            command_rule: None,
            command_refusal: None,
        };
    }
    // Ordinary asks offer a lasting amendment even when the session choice is implicit.
    // Human-only prompts, added permissions and prompts from existing rules do not.
    let amendment = decisions.and_then(|choices| {
        choices
            .iter()
            .find_map(|choice| choice.get("acceptWithExecpolicyAmendment"))
    });
    let project_prefix = amendment.and_then(|amendment| {
        let proposal = params
            .get("proposedExecpolicyAmendment")
            .or_else(|| amendment.get("execpolicy_amendment"))?;
        let words = proposal.as_array()?;
        let words = words
            .iter()
            .map(Value::as_str)
            .collect::<Option<Vec<_>>>()?;
        words.first().filter(|program| !program.is_empty())?;
        shlex::try_join(words).ok()
    });
    let mut rule_scopes = Vec::new();
    if !command.is_empty() && (offers_session || project_prefix.is_some()) {
        rule_scopes.push(RememberedScopeKind::Session);
        if project_prefix.is_some() {
            rule_scopes.push(RememberedScopeKind::Project);
        }
    }
    let reading = reader.read(command);
    CodexAskReading {
        action: ProviderAskAction::Command {
            syntax: CommandSyntax::Shell,
            command: unwrap_shell_command_line(command, line_shells).into_owned(),
        },
        command_rule: (!rule_scopes.is_empty())
            .then_some(CommandRuleOffer::Exact { project_prefix }),
        rule_scopes,
        command_refusal: refuse_shell_command(background_work, &[], reader, &reading),
    }
}

// An input ask's command is `write_stdin --session-id <n> <input>`, shell-quoted: its last word is
// the input. A command that does not split is shown as it came, so the card never reads empty.
fn read_written_input(command: &str) -> String {
    shlex::split(command)
        .and_then(|mut words| words.pop())
        .unwrap_or_else(|| command.to_owned())
}

// Keep the server's spelling for display even when its binding is ambiguous.
fn read_tool_server_ask(
    method: &str,
    params: &Map<String, Value>,
    called_tool: Option<&McpToolAsk>,
) -> CodexAskReading {
    let meta = params.get("_meta").and_then(Value::as_object);
    let keeps_for_session = meta
        .and_then(|meta| meta.get("persist"))
        .is_some_and(|persist| match persist {
            Value::String(scope) => scope == CODEX_PERSIST_SESSION,
            Value::Array(scopes) => scopes
                .iter()
                .any(|scope| scope.as_str() == Some(CODEX_PERSIST_SESSION)),
            Value::Null | Value::Bool(_) | Value::Number(_) | Value::Object(_) => false,
        });
    let server_name = read_non_empty_string(params, "serverName");
    let server_tool_name = meta
        .and_then(|meta| read_non_empty_string(meta, "tool_name"))
        .or_else(|| called_tool?.tool_name.as_ref().map(McpToolName::as_str));
    let tool_name = match (server_name, server_tool_name) {
        (Some(server_name), Some(server_tool_name)) => {
            qualify_codex_tool_names(&[(server_name, server_tool_name)])
                .pop()
                .expect("one qualified name")
        }
        (Some(server_name), None) => server_name.to_owned(),
        (None, _) => method.to_owned(),
    };
    let can_remember = keeps_for_session && called_tool.is_some_and(McpToolAsk::can_remember);
    CodexAskReading {
        action: ProviderAskAction::Tool { tool_name },
        rule_scopes: if can_remember {
            vec![RememberedScopeKind::Session]
        } else {
            Vec::new()
        },
        command_rule: None,
        command_refusal: None,
    }
}
