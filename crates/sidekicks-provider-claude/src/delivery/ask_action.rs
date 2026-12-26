//! What a Claude Code tool call held on a permission ask would do, read from its tool and input,
//! and the scopes a rule on it may take: Claude Code keeps a rule of every kind for the session and
//! in the project's `.claude/settings.local.json`, but none on a call its own safety check flagged
//! (`suppress_always_allow_rule`), which only a person may allow, each time.

use serde_json::{Map, Value};
use sidekicks_contracts::approval::RememberedScopeKind;
use sidekicks_provider::port::permission_ask::{CommandSyntax, ProviderAskAction};
use sidekicks_provider::record_readers::{read_non_empty_string, read_url_host};

use crate::delivery::file_tool_writes::ClaudeFileTool;
use crate::hooks::command_capture::{CLAUDE_BASH_TOOLS, CLAUDE_POWERSHELL_TOOL_NAME};

const CLAUDE_RULE_SCOPES: [RememberedScopeKind; 2] =
    [RememberedScopeKind::Session, RememberedScopeKind::Project];

// What an ask's `decision_reason_type` says when one of Claude Code's ask rules raised it.
const CLAUDE_RULE_REASON: &str = "rule";

/// What a held Claude Code call would do, the scopes a rule on it may take, whether Claude Code
/// flagged it as one no standing allow may answer, and whether an ask rule raised it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ClaudeAskReading {
    /// What the call would do.
    pub(crate) action: ProviderAskAction,
    /// Exact input member that supplied the editable subject, when present.
    pub(crate) editable_member: Option<&'static str>,
    /// The scopes a standing rule on the call may take; none on a flagged call.
    pub(crate) rule_scopes: Vec<RememberedScopeKind>,
    /// Whether Claude Code's own safety check flagged the call.
    pub(crate) is_provider_flagged: bool,
    /// Whether one of Claude Code's ask rules raised the ask.
    pub(crate) is_asked_by_rule: bool,
}

/// Reads a held call's action from its `can_use_tool` request's tool name and input, with whether
/// Claude Code's safety check flagged it and the `decision_reason_type` it says raised it; the
/// input is untrusted provider output.
pub(crate) fn read_claude_ask_action(
    tool_name: &str,
    input: &Map<String, Value>,
    is_provider_flagged: bool,
    decision_reason_type: Option<&str>,
) -> ClaudeAskReading {
    let (action, editable_member) = read_action(tool_name, input);
    let editable_member = editable_member.filter(|_| action.corrected_subject().is_some());
    ClaudeAskReading {
        action,
        editable_member,
        rule_scopes: if is_provider_flagged {
            Vec::new()
        } else {
            CLAUDE_RULE_SCOPES.to_vec()
        },
        is_provider_flagged,
        is_asked_by_rule: decision_reason_type == Some(CLAUDE_RULE_REASON),
    }
}

/// What a call to `tool_name` with `input` would do, as its ask names it: a command, a changed or
/// read file, a search's pattern and folder, a fetched address, else the tool itself.
pub(super) fn read_action(
    tool_name: &str,
    input: &Map<String, Value>,
) -> (ProviderAskAction, Option<&'static str>) {
    if (CLAUDE_BASH_TOOLS.contains(&tool_name) || tool_name == CLAUDE_POWERSHELL_TOOL_NAME)
        && let Some(command) = read_non_empty_string(input, "command")
    {
        return (
            ProviderAskAction::Command {
                syntax: if tool_name == CLAUDE_POWERSHELL_TOOL_NAME {
                    CommandSyntax::PowerShell
                } else {
                    CommandSyntax::Shell
                },
                command: command.to_owned(),
            },
            Some("command"),
        );
    }
    if let Some(tool) = ClaudeFileTool::of(tool_name) {
        let member = tool.path_field("file_path", "notebook_path");
        if let Some(path) = read_non_empty_string(input, member) {
            return (
                ProviderAskAction::FileChange {
                    paths: vec![path.to_owned()],
                },
                Some(member),
            );
        }
    }
    if tool_name == "Read"
        && let Some(path) = read_non_empty_string(input, "file_path")
    {
        return (
            ProviderAskAction::FileRead {
                path: path.to_owned(),
            },
            Some("file_path"),
        );
    }
    if matches!(tool_name, "Grep" | "Glob")
        && let Some(pattern) = read_non_empty_string(input, "pattern")
    {
        let path = read_non_empty_string(input, "path");
        return (
            ProviderAskAction::Search {
                pattern: pattern.to_owned(),
                path: path.map(str::to_owned),
            },
            path.map(|_| "path"),
        );
    }
    if tool_name == "WebFetch"
        && let Some(host) = read_url_host(input.get("url"))
    {
        // Claude Code's own prompt shows the URL whole, so the card does too.
        return (
            ProviderAskAction::Network {
                host,
                url: read_non_empty_string(input, "url").map(str::to_owned),
            },
            None,
        );
    }
    (
        ProviderAskAction::Tool {
            tool_name: tool_name.to_owned(),
        },
        None,
    )
}
