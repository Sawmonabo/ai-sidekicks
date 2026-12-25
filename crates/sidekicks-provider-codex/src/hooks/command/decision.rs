//! Pick the first effective stop when several helper commands share a Codex row.
//! Codex still receives the chosen command's original streams and exit status.

use serde::Deserialize;
use serde_json::Value;
use sidekicks_platforms::ChildTreeOutput;
use sidekicks_provider::port::agent_hook::AgentCommandResult;

/// Classifies a synchronous reply only when the command runner must choose between
/// handlers or keep a nonblocking failure out of a shared blocking row.
pub(super) fn classify(event: &str, output: &ChildTreeOutput) -> AgentCommandResult {
    if !output.status.success() {
        let denial = output.status.code() == Some(2)
            && matches!(
                event,
                "PreToolUse"
                    | "PermissionRequest"
                    | "PostToolUse"
                    | "UserPromptSubmit"
                    | "SubagentStop"
            )
            && !String::from_utf8_lossy(&output.stderr).trim().is_empty();
        return if denial {
            AgentCommandResult::Block
        } else {
            AgentCommandResult::Failed
        };
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let text = stdout.trim();
    if text.is_empty() || matches!(event, "PreModelRequest" | "PostModelRequest") {
        return AgentCommandResult::Continue;
    }
    if !text.starts_with(['{', '[']) {
        return if event == "SubagentStop" {
            AgentCommandResult::Failed
        } else {
            AgentCommandResult::Continue
        };
    }
    match stops(event, text) {
        Some(true) => AgentCommandResult::Block,
        Some(false) => AgentCommandResult::Continue,
        None => AgentCommandResult::Failed,
    }
}

// Codex requires an object before decoding the event-specific fields. A field
// unsupported by this event is invalid even when it carries JSON null.
fn stops(event: &str, text: &str) -> Option<bool> {
    let value: Value = serde_json::from_str(text).ok()?;
    let members = value.as_object()?;
    let legacy = matches!(
        event,
        "PreToolUse" | "PostToolUse" | "UserPromptSubmit" | "SubagentStop"
    );
    if !legacy && (members.contains_key("decision") || members.contains_key("reason")) {
        return None;
    }
    if matches!(event, "PreCompact" | "PostCompact" | "SubagentStop")
        && members.contains_key("hookSpecificOutput")
    {
        return None;
    }
    serde_json::from_value::<Answer>(value).ok()?.stops(event)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Answer {
    #[serde(default = "keep_going")]
    r#continue: bool,
    #[serde(default)]
    suppress_output: bool,
    stop_reason: Option<String>,
    #[serde(rename = "systemMessage")]
    _message: Option<String>,
    decision: Option<String>,
    reason: Option<String>,
    hook_specific_output: Option<Value>,
}

fn keep_going() -> bool {
    true
}

impl Answer {
    fn stops(self, event: &str) -> Option<bool> {
        let tool = matches!(event, "PreToolUse" | "PermissionRequest");
        if (tool && (!self.r#continue || self.stop_reason.is_some()))
            || ((tool || (event == "PostToolUse" && self.r#continue)) && self.suppress_output)
        {
            return None;
        }
        if let Some(decision) = self.decision.as_deref()
            && decision != "block"
            && !(event == "PreToolUse" && decision == "approve")
        {
            return None;
        }
        if let Some(specific) = self.hook_specific_output {
            // Codex reads a known event tag and interprets the fields according
            // to the *invoked* event. A mismatched tag cannot hide a valid denial.
            if !matches!(
                specific.get("hookEventName")?.as_str()?,
                "PreToolUse"
                    | "PostToolUse"
                    | "PermissionRequest"
                    | "PreCompact"
                    | "PostCompact"
                    | "SessionStart"
                    | "UserPromptSubmit"
                    | "SubagentStart"
                    | "SubagentStop"
                    | "Stop"
                    | "Interrupt"
            ) {
                return None;
            }
            match event {
                "PreToolUse" => {
                    let tool: Tool = serde_json::from_value(specific).ok()?;
                    if tool.permission_decision.is_some()
                        || tool.permission_decision_reason.is_some()
                        || tool.updated_input.is_some()
                    {
                        return tool.stops();
                    }
                }
                "PermissionRequest" => {
                    let permission: Permission = serde_json::from_value(specific).ok()?;
                    return permission.stops();
                }
                "PostToolUse" | "UserPromptSubmit" | "SubagentStart" => {
                    let mut context = specific;
                    if event == "PostToolUse"
                        && let Some(update) =
                            context.as_object_mut()?.remove("updatedMCPToolOutput")
                        && !update.is_null()
                        && self.r#continue
                    {
                        return None;
                    }
                    serde_json::from_value::<Context>(context).ok()?;
                }
                _ => return None,
            }
        }
        if !self.r#continue {
            return Some(event != "SubagentStart");
        }
        match self.decision.as_deref() {
            Some("block") => valid_reason(self.reason),
            Some(_) => None,
            None if self.reason.is_some() && matches!(event, "PreToolUse" | "PostToolUse") => None,
            None => Some(false),
        }
    }
}

fn valid_reason(reason: Option<String>) -> Option<bool> {
    (!reason?.trim().is_empty()).then_some(true)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Context {
    #[serde(rename = "hookEventName")]
    _event: String,
    #[serde(rename = "additionalContext")]
    _context: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Tool {
    #[serde(rename = "hookEventName")]
    _event: String,
    #[serde(rename = "additionalContext")]
    _context: Option<String>,
    permission_decision: Option<String>,
    permission_decision_reason: Option<String>,
    updated_input: Option<Value>,
}

impl Tool {
    // A tool decision takes precedence over the legacy decision.
    fn stops(self) -> Option<bool> {
        match self.permission_decision.as_deref() {
            Some("allow") if self.updated_input.is_some() => Some(false),
            Some("deny") if self.updated_input.is_none() => {
                valid_reason(self.permission_decision_reason)
            }
            _ => None,
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Permission {
    #[serde(rename = "hookEventName")]
    _event: String,
    decision: Option<PermissionDecision>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct PermissionDecision {
    behavior: String,
    #[serde(rename = "message")]
    _message: Option<String>,
    updated_input: Option<Value>,
    updated_permissions: Option<Value>,
    #[serde(default)]
    interrupt: bool,
}

impl Permission {
    fn stops(self) -> Option<bool> {
        let Some(decision) = self.decision else {
            return Some(false);
        };
        if decision.interrupt
            || decision.updated_input.is_some()
            || decision.updated_permissions.is_some()
        {
            return None;
        }
        match decision.behavior.as_str() {
            "allow" => Some(false),
            "deny" => Some(true),
            _ => None,
        }
    }
}
