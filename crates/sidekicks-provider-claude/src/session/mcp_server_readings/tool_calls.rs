//! Matches calls to the server and tool Claude Code reports separately from its delivered name.

use serde_json::{Value, json};
use sidekicks_contracts::mcp::server::{McpApprovalMode, McpServerName};
use sidekicks_policy::tool_call_approval::ASKING_TOOL_REFUSAL;
use sidekicks_provider::driver::mcp_server::status::McpServerReading;
use sidekicks_provider::port::permission_ask::{
    DISABLED_TOOL_REFUSAL, McpToolAsk, McpToolDecision,
};
use sidekicks_provider::tool_server_name::DAEMON_TOOL_SERVER_NAME;
use sidekicks_std::mutex_lock::lock;

use crate::delivery::requests::answers::compose_pre_tool_use_allow;
use crate::event_normalizer::ClaudeSubagentSignal;
use crate::hooks::pause::ClaudeHookAnswer;
use crate::session::state::LiveClaudeSession;
use crate::session::transport::control::ClaudePermissionMode;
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
        if let Some(helper) = &observation.subagent_lifecycle
            && helper.signal == ClaudeSubagentSignal::SubagentStop
        {
            lock(&self.mcp_server_readings)
                .calls
                .remove(&Some(helper.subagent_id.clone()));
        }
        if ended {
            lock(&self.mcp_server_readings)
                .calls
                .remove(&observation.subagent_id);
            return;
        }
        if observation.mcp_tool_calls.is_empty() && observation.answered_call_ids.is_empty() {
            return;
        }
        let mut readings = lock(&self.mcp_server_readings);
        let calls = readings
            .calls
            .entry(observation.subagent_id.clone())
            .or_default();
        for (id, name) in &observation.mcp_tool_calls {
            // Conflicting repeats stay unresolved until this thread answers the call.
            calls
                .entry(id.clone())
                .and_modify(|known| {
                    if known.as_ref() != name.as_ref() {
                        *known = None;
                    }
                })
                .or_insert_with(|| name.clone());
        }
        for id in &observation.answered_call_ids {
            calls.remove(id);
        }
        if calls.is_empty() {
            readings.calls.remove(&observation.subagent_id);
        }
    }

    /// Reads the tool on its original binding. A missing own name leaves all matching
    /// overrides unresolved, so the person decides even when a standing allow exists.
    pub(crate) fn mcp_tool_ask(
        &self,
        server: Option<&str>,
        source: Option<&str>,
        call_id: Option<&str>,
        agent_id: Option<&str>,
        delivered: Option<&str>,
    ) -> Option<McpToolAsk> {
        let name =
            server.filter(|name| *name != DAEMON_TOOL_SERVER_NAME || source != Some("sdk"))?;
        let server_name = McpServerName::new(name.to_owned()).ok()?;
        let readings = lock(&self.mcp_server_readings);
        let tool_name = call_id.and_then(|id| {
            // Without an explicit helper id, a shared call id cannot establish ownership.
            if agent_id.is_none()
                && readings
                    .calls
                    .iter()
                    .any(|(owner, calls)| owner.is_some() && calls.contains_key(id))
            {
                return None;
            }
            let calls = readings.calls.get(&agent_id.map(str::to_owned))?;
            let tool = calls.get(id)?.as_ref()?;
            (tool.delivered.as_str() == delivered?).then(|| tool.name.clone())
        });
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
        let switched_off = readings.blocked_for_runs.contains(&server_name)
            || readings.last_readings.get(name) == Some(&McpServerReading::SwitchedOff);
        let tools = match &fronted {
            Some(status) => status.tools.as_ref(),
            None => readings.tools.get(&server_name),
        };
        let annotations = tools
            .and_then(|tools| {
                tools
                    .iter()
                    .find(|tool| Some(&tool.name) == tool_name.as_ref())
            })
            .map_or_default(|tool| tool.annotations);
        let unresolved =
            readings.overrides.is_none() || (tool_name.is_none() && overrides.is_some());
        Some(McpToolAsk {
            lifetime: readings.lifetimes.get(&server_name).cloned(),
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

    /// Answers an override before the never-ask mode can refuse it. Other modes route the
    /// override through the approval gate even when a native allow would skip it.
    pub(crate) fn mcp_tool_check(
        &self,
        server: Option<&str>,
        source: Option<&str>,
        call_id: Option<&str>,
        agent_id: Option<&str>,
        delivered: Option<&str>,
        mode: ClaudePermissionMode,
    ) -> Value {
        let Some(tool) = self.mcp_tool_ask(server, source, call_id, agent_id, delivered) else {
            return json!({});
        };
        let mut decision = tool.decision();
        if decision == McpToolDecision::Provider
            && mode != ClaudePermissionMode::BypassPermissions
            && lock(&self.mcp_server_readings)
                .restrictions
                .needs_tool_approval(tool.server_name.as_str(), delivered)
        {
            decision = McpToolDecision::Ask;
        }
        let refusal = match decision {
            McpToolDecision::Provider => return json!({}),
            McpToolDecision::Disabled => DISABLED_TOOL_REFUSAL,
            McpToolDecision::Allow if mode == ClaudePermissionMode::DontAsk => {
                return compose_pre_tool_use_allow(None);
            }
            McpToolDecision::Ask if mode == ClaudePermissionMode::DontAsk => ASKING_TOOL_REFUSAL,
            McpToolDecision::Allow | McpToolDecision::Ask => {
                return json!({"hookSpecificOutput": {
                    "hookEventName": "PreToolUse", "permissionDecision": "ask"
                }});
            }
        };
        serde_json::to_value(ClaudeHookAnswer::Deny {
            reason: refusal.to_owned(),
        })
        .expect("a hook refusal of strings always serializes")
    }
}
