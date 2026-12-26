//! Matches calls to the server and tool Claude Code reports separately from its delivered name.

use std::sync::Arc;

use serde_json::{Value, json};
use sidekicks_contracts::mcp::server::{McpApprovalMode, McpServerName};
use sidekicks_policy::tool_call_approval::ASKING_TOOL_REFUSAL;
use sidekicks_provider::driver::mcp_server::status::{McpBindingLifetime, McpServerReading};
use sidekicks_provider::port::permission_ask::{
    DISABLED_TOOL_REFUSAL, McpToolAsk, McpToolDecision,
};
use sidekicks_provider::thread_frame_router::SubagentLifecycleEventType;
use sidekicks_provider::tool_server_name::DAEMON_TOOL_SERVER_NAME;
use sidekicks_std::mutex_lock::lock;
use tokio::time::Instant;

use super::ClaudeMcpServerReadings;
use crate::delivery::requests::answers::compose_pre_tool_use_allow;
use crate::frame_routing::ClaudeCallRegistration;
use crate::hooks::pause::ClaudeHookAnswer;
use crate::run::routes::ClaudeRunRoutes;
use crate::session::arrivals::ClaudeRoutedFrame;
use crate::session::state::{
    CLAUDE_THREAD_FRAME_ROUTER_CONFIG, ClaudeToolCallThread, LiveClaudeSession,
};
use crate::session::transport::control::ClaudePermissionMode;
use crate::session::transport::declarations::ClaudeMcpTool;

/// Repeating a frame does not create a new opening. Only this entry owns its lifetime.
#[derive(Debug)]
pub(super) struct ClaudeMcpOpening {
    owner: Arc<()>,
    tool: Option<ClaudeMcpTool>,
    conflicted: bool,
    registration: ClaudeCallRegistration,
}

impl ClaudeMcpOpening {
    fn observe(&mut self, reported: &Option<ClaudeMcpTool>) {
        if self.conflicted || reported.is_none() {
            return;
        }
        if self.tool.is_none() {
            self.tool.clone_from(reported);
        } else if &self.tool != reported {
            self.tool = None;
            self.conflicted = true;
        }
    }

    fn lifetime(&self) -> McpBindingLifetime {
        McpBindingLifetime::new(&self.owner)
    }

    fn merge(&mut self, other: &Self) {
        if other.conflicted {
            self.tool = None;
            self.conflicted = true;
        } else {
            self.observe(&other.tool);
        }
    }
}

impl ClaudeMcpServerReadings {
    // Parent-only calls wait within the same limits. Explicit helper frames follow the
    // router's actual hold, including eviction by frames which carry no calls.
    fn prune_pending_calls(&mut self) -> usize {
        let mut room = CLAUDE_THREAD_FRAME_ROUTER_CONFIG.max_pending_hold_frames;
        let now = Instant::now();
        self.calls.retain(|owner, calls| {
            match owner {
                ClaudeToolCallThread::UnresolvedParent(_) => {
                    calls.retain(|_, call| now < call.registration.deadline);
                    room = room.saturating_sub(calls.len());
                }
                ClaudeToolCallThread::Helper(_) => {
                    calls.retain(|_, call| !call.registration.was_shed());
                }
                ClaudeToolCallThread::Session(_) => {}
            }
            !calls.is_empty()
        });
        room
    }

    fn resolve_parent(&mut self, parent: &str, thread: ClaudeToolCallThread) {
        self.prune_pending_calls();
        let pending = ClaudeToolCallThread::UnresolvedParent(parent.to_owned());
        if let Some(held) = self.calls.remove(&pending) {
            let calls = self.calls.entry(thread).or_default();
            for (id, call) in held {
                // An explicit opening retains its lifetime and any compatible name.
                calls
                    .entry(id)
                    .and_modify(|known| known.merge(&call))
                    .or_insert(call);
            }
        }
    }
}

/// The names on a server request and a hook come from different sides of the provider's alias.
#[derive(Clone, Copy)]
pub(crate) enum ClaudeMcpCallName<'a> {
    /// The actual name on the server's request.
    Server(&'a str),
    /// The provider's possibly aliased name on its hook.
    Delivered(Option<&'a str>),
}

impl LiveClaudeSession {
    /// The session task takes each frame before the following request, even for a helper
    /// whose registration has not yet released the frame to the transcript.
    pub(crate) fn observe_mcp_tool_calls(
        &self,
        frame: &ClaudeRoutedFrame,
        routes: &ClaudeRunRoutes,
    ) {
        let observation = &frame.frame.observation;
        if observation.handshake.is_some() {
            lock(&self.mcp_server_readings)
                .invalid_servers
                .clone_from(&observation.invalid_mcp_servers);
        }
        for helper in &frame.routed.helper_lifecycle {
            let mut readings = lock(&self.mcp_server_readings);
            let thread = ClaudeToolCallThread::Helper(helper.subagent_id.clone());
            match helper.event_type {
                SubagentLifecycleEventType::Completed => {
                    readings.calls.remove(&thread);
                }
                SubagentLifecycleEventType::Started => {
                    if let Some(parent) = &frame.routed.original_parent {
                        readings.resolve_parent(parent, thread);
                    }
                }
            }
        }
        if frame.is_turn_ending {
            lock(&self.mcp_server_readings)
                .calls
                .retain(|owner, _| matches!(owner, ClaudeToolCallThread::Helper(_)));
            return;
        }
        if observation.mcp_tool_calls.is_empty() && observation.answered_call_ids.is_empty() {
            return;
        }
        let thread = match &observation.subagent_id {
            Some(parent) if observation.unresolved_parent => {
                ClaudeToolCallThread::UnresolvedParent(parent.clone())
            }
            Some(helper) => ClaudeToolCallThread::Helper(helper.clone()),
            None => {
                let lead = frame
                    .turn_at_read
                    .lead
                    .clone()
                    .or_else(|| routes.lead_run_on(self.session_id));
                ClaudeToolCallThread::Session(lead.map(|run| run.run_id))
            }
        };
        let mut readings = lock(&self.mcp_server_readings);
        let room = readings.prune_pending_calls();
        let registration = &frame.routed.call_registration;
        if registration.was_shed()
            || (observation.unresolved_parent && Instant::now() >= registration.deadline)
        {
            return;
        }
        let mut room = if observation.unresolved_parent {
            room
        } else {
            observation.mcp_tool_calls.len()
        };
        let calls = readings.calls.entry(thread.clone()).or_default();
        for (id, name) in &observation.mcp_tool_calls {
            if let Some(call) = calls.get_mut(id) {
                call.observe(name);
            } else if room > 0 {
                room -= 1;
                calls.insert(
                    id.clone(),
                    ClaudeMcpOpening {
                        owner: Arc::new(()),
                        tool: name.clone(),
                        conflicted: false,
                        registration: registration.clone(),
                    },
                );
            }
        }
        for id in &observation.answered_call_ids {
            calls.remove(id);
        }
        if calls.is_empty() {
            readings.calls.remove(&thread);
        }
    }

    /// An id alone suffices for one opening. On reuse, a name can decide only when it
    /// distinguishes the request from every other opening, including unnamed ones.
    pub(crate) fn mcp_opening(
        &self,
        id: &str,
        name: ClaudeMcpCallName<'_>,
    ) -> Option<(ClaudeToolCallThread, McpBindingLifetime)> {
        let mut readings = lock(&self.mcp_server_readings);
        readings.prune_pending_calls();
        let mut openings = readings
            .calls
            .iter()
            .filter_map(|(thread, calls)| Some((thread, calls.get(id)?)));
        let first = openings.next()?;
        let (thread, call) = if let Some(second) = openings.next() {
            let mut matched = None;
            for (thread, call) in [first, second].into_iter().chain(openings) {
                let tool = call.tool.as_ref()?;
                let agrees = match name {
                    ClaudeMcpCallName::Server(actual) => actual == tool.name.as_str(),
                    ClaudeMcpCallName::Delivered(actual) => actual? == tool.delivered.as_str(),
                };
                if agrees && matched.replace((thread, call)).is_some() {
                    return None;
                }
            }
            matched?
        } else {
            first
        };
        if matches!(thread, ClaudeToolCallThread::UnresolvedParent(_)) {
            return None;
        }
        Some((thread.clone(), call.lifetime()))
    }

    /// Look up only the original entry on this process, even after the same id opens again.
    pub(crate) fn mcp_tool_call_thread(
        &self,
        id: &str,
        opening: &McpBindingLifetime,
    ) -> Option<(ClaudeToolCallThread, ClaudeCallRegistration)> {
        let mut readings = lock(&self.mcp_server_readings);
        readings.prune_pending_calls();
        readings.calls.iter().find_map(|(thread, calls)| {
            let call = calls.get(id)?;
            (call.lifetime() == *opening).then(|| (thread.clone(), call.registration.clone()))
        })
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
        let mut readings = lock(&self.mcp_server_readings);
        readings.prune_pending_calls();
        let tool_name = call_id.and_then(|id| {
            let calls = match agent_id {
                Some(helper) => readings
                    .calls
                    .get(&ClaudeToolCallThread::Helper(helper.to_owned()))?,
                None => {
                    // A permission ask without a helper id requires an unambiguous lead call.
                    let mut candidates = readings
                        .calls
                        .iter()
                        .filter(|(_, calls)| calls.contains_key(id));
                    let (ClaudeToolCallThread::Session(_), calls) = candidates.next()? else {
                        return None;
                    };
                    if candidates.next().is_some() {
                        return None;
                    }
                    calls
                }
            };
            let tool = calls.get(id)?.tool.as_ref()?;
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
