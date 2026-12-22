//! Matches calls to the server and tool Claude Code reports separately from its delivered name.

use serde_json::{Value, json};
use sidekicks_contracts::mcp::server::{McpApprovalMode, McpServerName, McpToolName};
use sidekicks_provider::driver::mcp_server::status::McpServerReading;
use sidekicks_provider::port::permission_ask::McpToolAsk;
use sidekicks_provider::tool_server_name::DAEMON_TOOL_SERVER_NAME;
use sidekicks_std::mutex_lock::lock;

use crate::session::state::LiveClaudeSession;
use crate::session::transport::declarations::ClaudeInboundFrameObservation;

impl LiveClaudeSession {
    /// Keeps a tool's own name between the assistant's call and its matching result.
    pub(crate) fn observe_mcp_tool_calls(
        &self,
        observation: &ClaudeInboundFrameObservation,
        ended: bool,
    ) {
        if observation.handshake.is_some() {
            lock(&self.mcp_server_readings)
                .invalid_servers
                .clone_from(&observation.invalid_mcp_servers);
        }
        if ended {
            lock(&self.mcp_server_readings).calls.clear();
            return;
        }
        if observation.mcp_tool_calls.is_empty() && observation.answered_call_ids.is_empty() {
            return;
        }
        let mut readings = lock(&self.mcp_server_readings);
        for (id, name) in &observation.mcp_tool_calls {
            if let Some(name) = name
                .as_ref()
                .and_then(|name| McpToolName::new(name.clone()).ok())
            {
                readings.calls.insert(id.clone(), name);
            } else {
                readings.calls.remove(id);
            }
        }
        for id in &observation.answered_call_ids {
            readings.calls.remove(id);
        }
    }

    /// Reads the tool on its original binding. A missing own name leaves all matching
    /// overrides unresolved, so the person decides even when a standing allow exists.
    pub(crate) fn mcp_tool_ask(
        &self,
        server: Option<&str>,
        source: Option<&str>,
        call_id: Option<&str>,
    ) -> Option<McpToolAsk> {
        let name =
            server.filter(|name| *name != DAEMON_TOOL_SERVER_NAME || source != Some("sdk"))?;
        let server_name = McpServerName::new(name.to_owned()).ok()?;
        let readings = lock(&self.mcp_server_readings);
        let tool_name = call_id.and_then(|id| readings.calls.get(id)).cloned();
        let binding = readings.bindings.get(&server_name).cloned();
        let overrides = readings
            .overrides
            .as_ref()
            .and_then(|rows| rows.get(&server_name));
        let setting = overrides.and_then(|rows| {
            rows.iter()
                .find(|row| Some(&row.tool_name) == tool_name.as_ref())
        });
        let fronted = self.fronted_status(&readings, &server_name);
        // Never let the native copy answer for the signed-in one or a retired SDK copy run.
        let wrong_source = (source == Some("sdk")) != fronted.is_some();
        let switched_off = readings.last_readings.get(name) == Some(&McpServerReading::SwitchedOff);
        let annotations = fronted
            .as_ref()
            .and_then(|status| status.tools.as_ref())
            .or_else(|| readings.tools.get(&server_name))
            .and_then(|tools| {
                tools
                    .iter()
                    .find(|tool| Some(&tool.name) == tool_name.as_ref())
            })
            .map_or_default(|tool| tool.annotations);
        let unresolved = binding.is_none()
            || readings.overrides.is_none()
            || (tool_name.is_none() && overrides.is_some());
        Some(McpToolAsk {
            binding,
            server_name,
            tool_name,
            enabled: if wrong_source || switched_off {
                Some(false)
            } else {
                setting.and_then(|row| row.enabled)
            },
            approval_mode: if unresolved {
                Some(McpApprovalMode::Prompt)
            } else {
                setting.and_then(|row| row.approval_mode)
            },
            annotations,
        })
    }

    /// Routes an override through the approval gate even when a native allow would skip it.
    pub(crate) fn mcp_tool_check(
        &self,
        server: Option<&str>,
        source: Option<&str>,
        call_id: Option<&str>,
    ) -> Value {
        let Some(tool) = self.mcp_tool_ask(server, source, call_id) else {
            return json!({});
        };
        if tool.enabled == Some(false) {
            return json!({"hookSpecificOutput": {
                "hookEventName": "PreToolUse", "permissionDecision": "deny",
                "permissionDecisionReason": "This tool is switched off."
            }});
        }
        if tool.approval_mode.is_some() {
            return json!({"hookSpecificOutput": {
                "hookEventName": "PreToolUse", "permissionDecision": "ask"
            }});
        }
        json!({})
    }
}
