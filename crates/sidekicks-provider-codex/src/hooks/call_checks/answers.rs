//! A pre-tool hook can rewrite its own command or patch, unlike a server approval request.

use std::sync::Arc;

use serde_json::Value;
use sidekicks_contracts::run::id::RunId;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::mcp_server::status::McpBindingLifetime;
use sidekicks_provider::mcp::tool_name::TOOL_SERVER_TOOL_PREFIX;
use sidekicks_provider::port::permission_ask::{
    DECLINED_REFUSAL, McpToolAsk, ProviderAskAction, ProviderPermissionAnswer,
};

use super::{
    CODEX_HOOK_SHELL_TOOL, CodexCallChecks, CodexCallRuns, CodexHookAnswer, CodexHookCallRun,
    CodexHookInput, HookToolInput, PATCH_REFUSAL, patch_file_name,
};
use crate::mcp::proxy::CodexProxy;
use crate::session::errors::{CodexError, answer_delivery_failure};
use crate::tools::{
    CODEX_BUILT_IN_TOOLS, CODEX_COMMAND_TOOL, CODEX_PATCH_TOOL, CODEX_WEB_SEARCH_TOOL,
    CodexToolAccess,
};

const SERVER_REFUSAL: &str = "This Sidekick doesn’t have access to that tool server.";

fn server_denial() -> CodexHookAnswer {
    CodexHookAnswer::Deny {
        reason: SERVER_REFUSAL.to_owned(),
    }
}

/// A resource carries its wire name. A tool can reach the hook before its item arrives.
enum ServerTarget {
    Resource(Option<String>),
    Tool {
        id: Option<String>,
        original: Option<Box<McpToolAsk>>,
    },
}

/// A held card cannot approve another conversation's alias or a replaced registration.
pub(super) struct ServerGrant {
    target: ServerTarget,
    generation: McpBindingLifetime,
}

impl ServerGrant {
    /// Capture any live item before waiting on the session's approval rules.
    pub(super) fn resolve(
        access: &CodexToolAccess,
        proxy: Option<&CodexProxy>,
        hook: &CodexHookInput,
        input: Option<&HookToolInput>,
    ) -> Result<Option<Self>, CodexHookAnswer> {
        let tool = hook.tool_name.as_deref().unwrap_or_default();
        let name = match tool {
            CODEX_HOOK_SHELL_TOOL => CODEX_COMMAND_TOOL,
            // Codex flattens the standalone search function's namespace and name at hooks.
            "webrun" => CODEX_WEB_SEARCH_TOOL,
            _ => tool,
        };
        let target = match name {
            // Resource reads lose the caller's thread id before reaching an MCP server.
            "read_mcp_resource" | "list_mcp_resources" | "list_mcp_resource_templates" => {
                let server = match input.ok_or_else(server_denial)?.server.as_ref() {
                    Some(Value::String(server)) => Some(server.trim()).filter(|s| !s.is_empty()),
                    Some(Value::Null) | None => None,
                    _ => return Err(server_denial()),
                };
                if name == "read_mcp_resource" && server.is_none() {
                    return Err(server_denial());
                }
                ServerTarget::Resource(server.map(str::to_owned))
            }
            _ if name.starts_with(TOOL_SERVER_TOOL_PREFIX) => ServerTarget::Tool {
                id: hook.tool_use_id.clone(),
                original: proxy
                    .ok_or_else(server_denial)?
                    .call_destination(
                        hook.turn_id.as_deref().ok_or_else(server_denial)?,
                        hook.tool_use_id.as_deref(),
                    )
                    .map(Box::new),
            },
            _ if CODEX_BUILT_IN_TOOLS.iter().any(|(tool, _)| *tool == name)
                && !access.denies(name) =>
            {
                return Ok(None);
            }
            _ => {
                return Err(CodexHookAnswer::Deny {
                    reason: match name {
                        CODEX_PATCH_TOOL => PATCH_REFUSAL.to_owned(),
                        "" => "Codex did not identify the tool.".to_owned(),
                        _ => format!("{name} is not in this agent's tool list."),
                    },
                });
            }
        };
        Ok(Some(Self {
            target,
            generation: proxy.ok_or_else(server_denial)?.generation(),
        }))
    }

    /// Keep the destination even when the first item arrived during the session rule read.
    pub(super) fn check(
        &mut self,
        runs: &dyn CodexCallRuns,
        run: &CodexHookCallRun,
        thread: &str,
        turn: &str,
    ) -> Result<(), CodexHookAnswer> {
        let current = self.permitted_tool(runs, run, thread, turn)?;
        if let ServerTarget::Tool { original, .. } = &mut self.target
            && original.is_none()
        {
            *original = current.map(Box::new);
        }
        Ok(())
    }

    fn permitted_tool(
        &self,
        runs: &dyn CodexCallRuns,
        run: &CodexHookCallRun,
        thread: &str,
        turn: &str,
    ) -> Result<Option<McpToolAsk>, CodexHookAnswer> {
        let proxy = runs
            .proxy(run.session_id, thread)
            .ok_or_else(server_denial)?;
        let access = run.tools.as_ref().ok_or_else(server_denial)?;
        if self.generation != proxy.generation() {
            return Err(server_denial());
        }
        match &self.target {
            ServerTarget::Resource(server) => proxy
                .permits_resource(server.as_deref(), access)
                .then_some(None)
                .ok_or_else(server_denial),
            ServerTarget::Tool { id, original } => {
                let current = proxy.call_destination(turn, id.as_deref());
                if let Some(original) = original
                    && !current.as_ref().is_some_and(|tool| {
                        tool.binding == original.binding
                            && tool.lifetime == original.lifetime
                            && tool.server_name == original.server_name
                            && tool.tool_name == original.tool_name
                    })
                {
                    return Err(server_denial());
                }
                proxy
                    .permits_call(current.as_ref(), access)
                    .then_some(current)
                    .ok_or_else(server_denial)
            }
        }
    }
}

/// The exact conversation, turn and input held until this hook is answered.
pub(super) struct HookTarget {
    pub(super) run: CodexHookCallRun,
    thread: String,
    turn: String,
    editable: Option<Editable>,
    server: Option<ServerGrant>,
}

enum Editable {
    Command,
    Patch(String),
}

impl HookTarget {
    pub(super) fn new(
        input: &CodexHookInput,
        run: CodexHookCallRun,
        action: &ProviderAskAction,
        tool_input: &Value,
        server: Option<ServerGrant>,
    ) -> Self {
        let editable = match action {
            ProviderAskAction::Command { .. } => Some(Editable::Command),
            ProviderAskAction::FileChange { paths } if paths.len() == 1 => tool_input
                .get("command")
                .and_then(Value::as_str)
                .map(|patch| Editable::Patch(patch.to_owned())),
            ProviderAskAction::CommandInput { .. }
            | ProviderAskAction::FileChange { .. }
            | ProviderAskAction::FileRead { .. }
            | ProviderAskAction::Search { .. }
            | ProviderAskAction::Network { .. }
            | ProviderAskAction::Tool { .. } => None,
        };
        Self {
            run,
            thread: input.thread_id.clone(),
            turn: input
                .turn_id
                .clone()
                .expect("only an attributed turn holds a hook"),
            editable,
            server,
        }
    }
}

impl CodexCallChecks {
    /// Deliver only to this live admission. An unrelated request goes to the server request
    /// handler. A closed receiver or a replacement refusal must never report a successful edit.
    pub(crate) async fn settle(
        &self,
        run_id: RunId,
        request_id: &str,
        answer: &ProviderPermissionAnswer,
    ) -> Result<bool, DriverError> {
        let Some(target) = self
            .lock()
            .get(request_id)
            .map(|held| Arc::clone(&held.target))
        else {
            return Ok(false);
        };
        let withdrawn = || CodexError::Transport {
            detail: "This run no longer holds the Codex hook.".to_owned(),
            cause: None,
        };
        if run_id != target.run.run_id {
            return Err(withdrawn().into());
        }
        let outcome = match answer {
            ProviderPermissionAnswer::Refuse { reason, .. } => Ok(CodexHookAnswer::Deny {
                reason: reason
                    .clone()
                    .unwrap_or_else(|| DECLINED_REFUSAL.to_owned()),
            }),
            ProviderPermissionAnswer::Allow { correction, .. } => {
                let update = match correction {
                    None => Ok(CodexHookAnswer::Pass),
                    Some(edit) => self.correct(&target, &edit.edited_action).await,
                };
                let runs = &self.dependencies.runs;
                if runs
                    .find_call_run(target.run.session_id, &target.thread, &target.turn)
                    .as_ref()
                    != Some(&target.run)
                {
                    Err("The original Codex turn is no longer available.".to_owned())
                } else if let Some(reason) = runs.read_limit_refusal(&target.run) {
                    Err(reason)
                } else if target.server.as_ref().is_some_and(|server| {
                    server
                        .permitted_tool(runs.as_ref(), &target.run, &target.thread, &target.turn)
                        .is_err()
                }) {
                    Err(SERVER_REFUSAL.to_owned())
                } else {
                    update
                }
            }
        };
        let held = self.lock().remove(request_id).ok_or_else(withdrawn)?;
        let (reply, failure) = match outcome {
            Ok(reply) => (reply, None),
            Err(reason) => (
                CodexHookAnswer::Deny {
                    reason: reason.clone(),
                },
                Some(reason),
            ),
        };
        // A closed receiver returns the unsent answer, which can hold a private edit.
        if held.answer.send(reply).is_err() {
            return Err(withdrawn().into());
        }
        if let Some(reason) = failure {
            return Err(answer_delivery_failure(
                "The Codex hook refused the action instead of applying the approval.",
                CodexError::Transport {
                    detail: reason,
                    cause: None,
                },
            ));
        }
        Ok(true)
    }

    async fn correct(&self, target: &HookTarget, edit: &str) -> Result<CodexHookAnswer, String> {
        let command = match &target.editable {
            Some(Editable::Command) => {
                if let Some(reason) = self
                    .refuse_shell_command(edit.to_owned(), target.run.tools.as_ref())
                    .await
                {
                    return Err(reason);
                }
                Some(edit.to_owned())
            }
            Some(Editable::Patch(patch)) => corrected_patch(patch, edit),
            None => None,
        };
        command
            .map(|command| CodexHookAnswer::Rewrite { command })
            .ok_or_else(|| "The approved edit could not be applied to this call.".to_owned())
    }
}

// Use the same header that supplied the card. Change exactly its path, never a matching
// occurrence in a hunk. Line breaks could add another change to this approval.
fn corrected_patch(patch: &str, edit: &str) -> Option<String> {
    if edit.trim() != edit || edit.is_empty() || edit.contains(['\r', '\n']) {
        return None;
    }
    let mut offset = 0;
    let mut destination = None;
    for line in patch.split_inclusive('\n') {
        if let Some(name) = patch_file_name(line) {
            if name.is_empty() || destination.is_some() {
                return None;
            }
            let end = offset + line.trim_end().len();
            destination = Some(end - name.len()..end);
        }
        offset += line.len();
    }
    let mut corrected = patch.to_owned();
    corrected.replace_range(destination?, edit);
    Some(corrected)
}
