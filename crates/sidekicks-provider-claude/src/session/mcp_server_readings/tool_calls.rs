//! Matches calls to the server and tool Claude Code reports separately from its delivered name.

use std::collections::HashMap;
use std::sync::{Arc, OnceLock, Weak};

use serde_json::{Value, json};
use sidekicks_contracts::mcp::server::{McpApprovalMode, McpServerBindingRef, McpServerName};
use sidekicks_contracts::provider::tool_call::ToolCallId;
use sidekicks_policy::tool_call_approval::ASKING_TOOL_REFUSAL;
use sidekicks_provider::driver::agent_tools::{AgentToolCaller, AgentToolTarget};
use sidekicks_provider::driver::callback_tool::{BridgeGrant, BridgeScope, CallbackToolStanding};
use sidekicks_provider::driver::mcp_server::status::{
    McpBindingLifetime, McpServerReading, McpToolAnnotations, McpToolOverrides,
};
use sidekicks_provider::driver::native_helpers::{
    AGENT_LIST, AGENT_MESSAGE, AGENT_RUN, BRIDGE_TOOLS, PeerToolCheck,
};
use sidekicks_provider::port::permission_ask::{
    DISABLED_TOOL_REFUSAL, McpToolAsk, McpToolDecision,
};
use sidekicks_provider::port::tool_server_route::FrontedConnection;
use sidekicks_provider::thread_frame_router::SubagentLifecycleEventType;
use sidekicks_provider::tool_server_name::DAEMON_TOOL_SERVER_NAME;
use sidekicks_std::mutex_lock::lock;
use tokio::sync::watch;
use tokio::time::{Instant, timeout_at};

use super::ClaudeMcpServerReadings;
use crate::delivery::requests::answers::compose_pre_tool_use_allow;
use crate::frame_routing::ClaudeCallRegistration;
use crate::hooks::pause::ClaudeHookAnswer;
use crate::mcp::loads::ClaudeMcpRestrictions;
use crate::run::start::ClaudeRunStart;
use crate::session::arrivals::ClaudeRoutedFrame;
use crate::session::permission_level::claude_level_of_mode;
use crate::session::state::{
    CLAUDE_THREAD_FRAME_ROUTER_CONFIG, ClaudeToolCallThread, LiveClaudeSession,
};
use crate::session::transport::channel::ClaudeControlGuard;
use crate::session::transport::control::ClaudePermissionMode;
use crate::session::transport::declarations::ClaudeMcpTool;
use crate::tools::server_name;

/// Repeating a frame does not create a new opening. Only this entry owns its lifetime.
#[derive(Debug)]
pub(super) struct ClaudeMcpOpening {
    owner: Arc<()>,
    // A repeated frame may clarify the name but never renew the grant.
    callback: Option<ClaudeCallbackAtRead>,
    answered: watch::Sender<()>,
    tool: Option<ClaudeMcpTool>,
    conflicted: bool,
    registration: ClaudeCallRegistration,
}

/// A held answer belongs to this opening and the connection that served the tool.
/// The provider may report its native copy and an SDK copy under the same name.
#[derive(Clone, Debug)]
pub(crate) struct ClaudeMcpGrant {
    /// The approval decision's original inputs.
    pub(crate) tool: McpToolAsk,
    opening: Option<McpBindingLifetime>,
    declarations: Weak<Option<ClaudeMcpRestrictions>>,
    front: Option<Weak<dyn FrontedConnection>>,
}

/// The original frame and the router's held copy share a single helper registration.
#[derive(Clone, Debug)]
pub(crate) struct ClaudeCallbackAtRead {
    payer: watch::Receiver<()>,
    mode: (ClaudePermissionMode, watch::Receiver<()>),
    lead: Option<watch::Receiver<()>>,
    helper: Arc<OnceLock<Arc<OnceLock<()>>>>,
}

impl ClaudeCallbackAtRead {
    /// Bind the original uninterrupted payer and permission windows.
    pub(crate) fn new(
        payer: watch::Receiver<()>,
        mode: (ClaudePermissionMode, watch::Receiver<()>),
        lead: Option<watch::Receiver<()>>,
    ) -> Self {
        Self {
            payer,
            mode,
            lead,
            helper: Arc::default(),
        }
    }

    /// A call may precede its native start. A repeated registration must not
    /// transfer it to a later invocation of the same task.
    pub(crate) fn register_helper(
        &self,
        band: &crate::session::state::ClaudeSessionRoutingBand,
        observation: &crate::session::transport::declarations::ClaudeInboundFrameObservation,
    ) {
        let Some(id) = observation.subagent_id.as_deref() else {
            return;
        };
        let helper = if observation.unresolved_parent {
            band.helper_started_by(id)
        } else {
            Some(id)
        };
        if let Some(start) = helper.and_then(|id| band.active_helper(id)) {
            self.helper.get_or_init(|| start.backgrounded.clone());
        }
    }
}

impl ClaudeMcpOpening {
    fn observe(&mut self, reported: Option<&ClaudeMcpTool>) {
        let Some(reported) = reported else {
            return;
        };
        if self.conflicted {
            return;
        }
        if self.tool.is_none() {
            self.tool = Some(reported.clone());
        } else if self.tool.as_ref() != Some(reported) {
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
            self.observe(other.tool.as_ref());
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

    fn resolve_parent(
        &mut self,
        parent: &str,
        thread: ClaudeToolCallThread,
        invocation: &Arc<OnceLock<()>>,
    ) {
        self.prune_pending_calls();
        let pending = ClaudeToolCallThread::UnresolvedParent(parent.to_owned());
        if let Some(held) = self.calls.remove(&pending) {
            let calls = self.calls.entry(thread).or_default();
            for (id, call) in held {
                if let Some(callback) = &call.callback {
                    callback.helper.get_or_init(|| invocation.clone());
                }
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
        self: &Arc<Self>,
        frame: &ClaudeRoutedFrame,
        start: &ClaudeRunStart,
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
                    if let Some(parent) = &frame.routed.original_parent
                        && let Some(invocation) = observation
                            .subagent_lifecycle
                            .as_ref()
                            .and_then(|start| start.backgrounded.as_ref())
                    {
                        readings.resolve_parent(parent, thread, invocation);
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
                    .or_else(|| start.routes.lead_run_on(self.session_id));
                ClaudeToolCallThread::Session(lead.map(|run| run.run_id))
            }
        };
        let registration = &frame.routed.call_registration;
        let mut readings = lock(&self.mcp_server_readings);
        let room = readings.prune_pending_calls();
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
                call.observe(name.as_ref());
            } else if room > 0 {
                room -= 1;
                calls.insert(
                    id.clone(),
                    ClaudeMcpOpening {
                        owner: Arc::new(()),
                        callback: frame.frame.callback.clone(),
                        answered: watch::Sender::new(()),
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

    /// Use only the original opening. A continued helper can keep both ids,
    /// and a lead can retake a turn while its earlier call awaits an answer.
    pub(crate) async fn mcp_tool_caller(
        self: &Arc<Self>,
        start: &ClaudeRunStart,
        id: &str,
        opening: McpBindingLifetime,
        target: &AgentToolTarget,
    ) -> Option<AgentToolCaller> {
        let (thread, registration, callback, answered, delivered) = {
            let mut readings = lock(&self.mcp_server_readings);
            readings.prune_pending_calls();
            readings.calls.iter().find_map(|(thread, calls)| {
                let call = calls.get(id)?;
                if call.lifetime() != opening {
                    return None;
                }
                Some((
                    thread.clone(),
                    call.registration.clone(),
                    call.callback.clone()?,
                    call.answered.subscribe(),
                    call.tool.as_ref().map(|tool| tool.delivered.clone()),
                ))
            })?
        };
        let (mode, permission) = callback.mode;
        let mut evidence = vec![answered, callback.payer, permission];
        let mut role = None;
        let (run_id, current) = match &thread {
            ClaudeToolCallThread::Session(Some(run)) => {
                evidence.push(callback.lead.clone()?);
                (*run, start.lead_control(self, Some(*run))?)
            }
            ClaudeToolCallThread::Helper(agent) => {
                let (run, route) = timeout_at(registration.deadline, async {
                    if let Some(mut held) = registration.held {
                        held.wait_for(|registered| *registered).await.ok()?;
                    }
                    let original = callback.helper.get()?;
                    let (run, route) = start
                        .routes
                        .bound_child_run_for(self.session_id, agent)
                        .await;
                    Arc::ptr_eq(original, &route.backgrounded).then_some((run, route))
                })
                .await
                .ok()??;
                let current = start.helper_control(self, run, &route)?;
                role = route.role;
                (run, current)
            }
            ClaudeToolCallThread::Session(None) | ClaudeToolCallThread::UnresolvedParent(_) => {
                return None;
            }
        };
        let helper = callback
            .lead
            .is_none()
            .then(|| (start.routes.clone(), current.clone()));
        let mut standing = CallbackToolStanding::new(claude_level_of_mode(mode).0, move || {
            opening.is_current() && current()
        });
        if let AgentToolTarget::Callback(name) = target
            && BRIDGE_TOOLS.contains(&name.as_str())
        {
            let legs = &self.spawn_bound_legs;
            let helper_role = role.as_deref().and_then(|name| {
                legs.subagent_policy
                    .as_ref()?
                    .definitions()
                    .iter()
                    .find(|definition| definition.name == name)
            });
            let limits = crate::tools::BridgeTools::for_call(legs, helper_role);
            if !limits.allows_callback(name) {
                return None;
            }
            if limits.restricted()
                && matches!(name.as_str(), AGENT_RUN | AGENT_MESSAGE | AGENT_LIST)
            {
                let (servers, current) = {
                    let readings = lock(&self.mcp_server_readings);
                    let servers = readings
                        .bindings
                        .iter()
                        .filter(|(name, binding)| {
                            readings.declarations.is_some()
                                && limits.allows_server(binding, None)
                                && server_name(
                                    &readings.bindings,
                                    binding,
                                    limits.needs_unique_name(),
                                )
                                .is_some()
                                && readings.switched_on(name) == Some(true)
                        })
                        .map(|(_, binding)| binding.clone())
                        .collect();
                    (
                        servers,
                        self.bridge_server_check(&readings, limits.needs_unique_name()),
                    )
                };
                standing.bridge_scope = Some(Arc::new(BridgeScope::new(
                    &crate::DESCRIPTOR,
                    |name| limits.allows_builtin(name),
                    legs.admitted_callbacks()
                        .iter()
                        .filter(|tool| limits.allows_callback(&tool.name))
                        .map(|tool| tool.name.clone()),
                    servers,
                    current,
                )));
            }
        }
        if let Some((routes, current)) = helper {
            standing = standing.until(async move { routes.until_helper_released(current).await });
        }
        for mut event in evidence {
            let original = event.clone();
            standing = standing
                .requiring(move || matches!(original.has_changed(), Ok(false)))
                .until(async move {
                    let _changed_or_closed = event.changed().await;
                });
        }
        // Progress may precede Claude's server hook. Use the name it actually delivered,
        // even when the metadata has no original server-side name.
        let opening_tool_name = if matches!(target, AgentToolTarget::Server(_)) {
            delivered.or_else(|| {
                start
                    .streams
                    .get(self.session_id)?
                    .with_mcp_call(thread, id, None, |call| {
                        (call.run().run_id == run_id).then(|| call.tool_name().clone())
                    })?
            })
        } else {
            None
        };
        standing.is_current().then_some(AgentToolCaller {
            run_id,
            standing,
            tool_call_id: ToolCallId::new(id.to_owned()).ok(),
            opening_tool_name,
        })
    }

    /// Scope approval belongs to the live process taking the message.
    pub(crate) fn bridge_recipient(
        self: &Arc<Self>,
    ) -> impl Fn(&BridgeGrant) -> bool + Send + Sync + use<> {
        BridgeGrant::recipient(
            self.agent_id,
            &crate::DESCRIPTOR,
            self.spawn_bound_legs.agent_settings.as_ref(),
            self.peer_tools(),
        )
    }

    /// Bind external declarations to their lifetimes and callbacks to this spawn.
    pub(crate) fn peer_tools(self: &Arc<Self>) -> Option<PeerToolCheck> {
        let payer = self.account.watch_admission()?;
        let callback = self
            .tool_servers
            .as_ref()
            .and_then(|servers| servers.callback_check());
        let tools = crate::tools::BridgeTools::for_call(&self.spawn_bound_legs, None);
        let current =
            self.bridge_server_check(&lock(&self.mcp_server_readings), tools.needs_unique_name());
        let live = Arc::downgrade(self);
        Some(Arc::new(move |target| {
            matches!(payer.has_changed(), Ok(false))
                && match target {
                    AgentToolTarget::Server(binding) => current(binding),
                    AgentToolTarget::Callback(name) => live.upgrade().is_some_and(|live| {
                        callback
                            .as_ref()
                            .is_some_and(|check| check(&crate::DESCRIPTOR, name))
                            && crate::tools::BridgeTools::for_call(&live.spawn_bound_legs, None)
                                .allows_callback(name)
                    }),
                    AgentToolTarget::Page => false,
                }
        }))
    }

    /// A native selector must identify the same declaration on both sides of a message.
    /// Distinct names that fold to one selector cannot establish that identity.
    fn bridge_server_check(
        self: &Arc<Self>,
        readings: &ClaudeMcpServerReadings,
        portable: bool,
    ) -> impl Fn(&McpServerBindingRef) -> bool + Send + Sync + use<> {
        let declarations = readings.declarations.clone();
        let lifetimes = readings.lifetimes.clone();
        let live = Arc::downgrade(self);
        move |binding| {
            live.upgrade().is_some_and(|live| {
                let readings = lock(&live.mcp_server_readings);
                let Some(name) = server_name(&readings.bindings, binding, portable) else {
                    return false;
                };
                declarations.is_some()
                    && crate::tools::ClaudeAgentTools::of(&live.spawn_bound_legs)
                        .is_none_or(|tools| tools.allows_binding(&readings.bindings, binding))
                    && readings.is_current(&declarations)
                    && readings.same_binding(&name, Some(binding), lifetimes.get(&name))
                    && lifetimes
                        .get(&name)
                        .is_some_and(McpBindingLifetime::is_current)
                    && readings.switched_on(&name) == Some(true)
            })
        }
    }

    /// Reads the tool on its original binding. A missing own name leaves all matching
    /// overrides unresolved, so the person decides even when a standing allow exists.
    fn capture_mcp_tool(
        &self,
        server: Option<&str>,
        source: Option<&str>,
        call_id: Option<&str>,
        agent_id: Option<&str>,
        delivered: Option<&str>,
    ) -> Option<(ClaudeMcpGrant, bool)> {
        let name =
            server.filter(|name| *name != DAEMON_TOOL_SERVER_NAME || source != Some("sdk"))?;
        let server_name = McpServerName::new(name.to_owned()).ok()?;
        let mut readings = lock(&self.mcp_server_readings);
        readings.prune_pending_calls();
        let opening = call_id.and_then(|id| {
            let calls = if let Some(helper) = agent_id {
                readings
                    .calls
                    .get(&ClaudeToolCallThread::Helper(helper.to_owned()))?
            } else {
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
            };
            calls.get(id)
        });
        let tool_name = opening.and_then(|call| {
            let tool = call.tool.as_ref()?;
            (tool.delivered.as_str() == delivered?).then(|| tool.name.clone())
        });
        let binding = readings.bindings.get(&server_name).cloned();
        let front = self.fronted_connection(&readings, &server_name);
        let wrong_source = (source == Some("sdk")) != front.is_some();
        let mut grant = ClaudeMcpGrant {
            opening: opening.map(ClaudeMcpOpening::lifetime),
            declarations: Arc::downgrade(&readings.declarations),
            front: front.as_ref().map(Arc::downgrade),
            tool: McpToolAsk {
                lifetime: readings.lifetimes.get(&server_name).cloned(),
                binding,
                server_name,
                tool_name,
                enabled: None,
                approval_mode: None,
                annotations: McpToolAnnotations::default(),
            },
        };
        grant.read_annotations(&readings, front.as_deref());
        if wrong_source || !grant.on_leg(&readings) {
            grant.tool.enabled = Some(false);
        } else if let Some(settings) = &readings.overrides {
            grant.apply(settings);
        } else {
            grant.tool.approval_mode = Some(McpApprovalMode::Prompt);
        }
        Some((grant, readings.overrides.is_none()))
    }

    /// Missing status cannot turn an off switch into a one-time approval. A read for
    /// this call never publishes settings for other tools or authorizes a stale leg.
    pub(crate) async fn mcp_tool_ask(
        &self,
        server: Option<&str>,
        source: Option<&str>,
        call_id: Option<&str>,
        agent_id: Option<&str>,
        delivered: Option<&str>,
    ) -> Option<ClaudeMcpGrant> {
        let (mut grant, unresolved) =
            self.capture_mcp_tool(server, source, call_id, agent_id, delivered)?;
        // A missed status is not permission. A current store read may still
        // prove an explicit grant for this exact tool and registration.
        if unresolved && grant.tool.binding.is_some() && grant.tool.enabled != Some(false) {
            match grant.checked(self).await {
                Some(tool) if tool.decision() == McpToolDecision::Allow => grant.tool = tool,
                Some(tool) if tool.enabled != Some(false) => {}
                _ => grant.tool.enabled = Some(false),
            }
        }
        Some(grant)
    }

    /// Answers an override before the never-ask mode can refuse it. Other modes route the
    /// override through the approval gate even when a native allow would skip it.
    pub(crate) async fn mcp_tool_check(
        self: &Arc<Self>,
        server: Option<&str>,
        source: Option<&str>,
        call_id: Option<&str>,
        agent_id: Option<&str>,
        delivered: Option<&str>,
        mode: ClaudePermissionMode,
    ) -> (Value, Option<ClaudeControlGuard>) {
        let Some(grant) = self
            .mcp_tool_ask(server, source, call_id, agent_id, delivered)
            .await
        else {
            return (json!({}), None);
        };
        let tool = &grant.tool;
        let mut decision = tool.decision();
        if decision == McpToolDecision::Provider
            && mode != ClaudePermissionMode::BypassPermissions
            && lock(&self.mcp_server_readings)
                .declarations
                .as_ref()
                .as_ref()
                .is_none_or(|settings| {
                    settings.needs_tool_approval(tool.server_name.as_str(), delivered)
                })
        {
            decision = McpToolDecision::Ask;
        }
        let refusal = match decision {
            McpToolDecision::Provider => return (json!({}), None),
            McpToolDecision::Disabled => DISABLED_TOOL_REFUSAL,
            McpToolDecision::Allow if mode == ClaudePermissionMode::DontAsk => {
                let current = Arc::new(grant).answer_guard(self, false).await;
                return (compose_pre_tool_use_allow(None), Some(current));
            }
            McpToolDecision::Ask if mode == ClaudePermissionMode::DontAsk => ASKING_TOOL_REFUSAL,
            McpToolDecision::Allow | McpToolDecision::Ask => {
                return (
                    json!({"hookSpecificOutput": {
                        "hookEventName": "PreToolUse", "permissionDecision": "ask"
                    }}),
                    None,
                );
            }
        };
        let answer = serde_json::to_value(ClaudeHookAnswer::Deny {
            reason: refusal.to_owned(),
        })
        .expect("a hook refusal of strings always serializes");
        (answer, None)
    }
}

impl ClaudeMcpGrant {
    /// Deny the original request when an unsent approval lost its authority.
    pub(crate) const WITHHELD: &'static str = "Could not confirm this tool's current permissions.";

    fn on_leg(&self, readings: &ClaudeMcpServerReadings) -> bool {
        let name = &self.tool.server_name;
        readings.available(name)
            && self.tool.is_current()
            // A changed declaration needs a confirmed reading of the same
            // binding before it can accept an outstanding answer.
            && (readings.overrides.is_some()
                || self.declarations.ptr_eq(&Arc::downgrade(&readings.declarations)))
            && self
                .opening
                .as_ref()
                .is_none_or(McpBindingLifetime::is_current)
            && readings.same_binding(name, self.tool.binding.as_ref(), self.tool.lifetime.as_ref())
            && readings.last_readings.get(name) != Some(&McpServerReading::SwitchedOff)
    }

    fn read_annotations(
        &mut self,
        readings: &ClaudeMcpServerReadings,
        front: Option<&dyn FrontedConnection>,
    ) {
        let fronted = front.map(FrontedConnection::status);
        let tools = match &fronted {
            Some(status) => status.tools.as_ref(),
            None => readings.tools.get(&self.tool.server_name),
        };
        self.tool.annotations = tools
            .and_then(|tools| {
                tools
                    .iter()
                    .find(|tool| Some(&tool.name) == self.tool.tool_name.as_ref())
            })
            .map_or_default(|tool| tool.annotations);
    }

    fn apply(&mut self, settings: &McpToolOverrides) {
        let overrides = settings.get(&self.tool.server_name);
        let setting = overrides.and_then(|rows| {
            rows.iter()
                .find(|row| Some(&row.tool_name) == self.tool.tool_name.as_ref())
        });
        self.tool.enabled = setting.and_then(|row| row.enabled);
        self.tool.approval_mode = if self.tool.tool_name.is_none() && overrides.is_some() {
            Some(McpApprovalMode::Prompt)
        } else {
            setting.and_then(|row| row.approval_mode)
        };
    }

    // A tool edit does not take the rule writer. Read the original binding again at
    // approval, even when a cached status still reports the earlier override.
    async fn checked(&self, live: &LiveClaudeSession) -> Option<McpToolAsk> {
        let name = &self.tool.server_name;
        let mut current = self.clone();
        let declarations = Arc::clone(&lock(&live.mcp_server_readings).declarations);
        if let Some(binding) = &self.tool.binding {
            let sink = live.spawn_bound_legs.on_mcp_server_status.as_ref()?;
            let settings = sink
                .read_tool_overrides(HashMap::from([(name.clone(), binding.clone())]))
                .await
                .ok()?;
            if settings.lifetimes.get(name) != self.tool.lifetime.as_ref() {
                return None;
            }
            current.apply(&settings.overrides);
        }
        let readings = lock(&live.mcp_server_readings);
        if !readings.is_current(&declarations) {
            // Only an equivalent, confirmed reading can supersede the one we began with.
            let mut refreshed = self.clone();
            refreshed.apply(readings.overrides.as_ref()?);
            if refreshed.tool != current.tool {
                return None;
            }
        }
        current.confirm(live, &readings)
    }

    fn confirm(
        mut self,
        live: &LiveClaudeSession,
        readings: &ClaudeMcpServerReadings,
    ) -> Option<McpToolAsk> {
        if !self.on_leg(readings) {
            return None;
        }
        let front = live.fronted_connection(readings, &self.tool.server_name);
        match (&self.front, &front) {
            (Some(expected), Some(front)) if expected.ptr_eq(&Arc::downgrade(front)) => {}
            (None, None) => {}
            _ => return None,
        }
        self.read_annotations(readings, front.as_deref());
        Some(self.tool)
    }

    fn permits(&self, current: &McpToolAsk, saving: bool) -> bool {
        let decision = current.decision();
        decision != McpToolDecision::Disabled
            && (!saving || current.can_remember())
            && (decision == self.tool.decision()
                || decision == McpToolDecision::Allow
                || self.tool.decision() == McpToolDecision::Ask)
    }

    /// Check the stored decision once after the card wait. The stdin writer also
    /// checks any live change before the first byte, without a store or provider read.
    pub(crate) async fn answer_guard(
        self: &Arc<Self>,
        live: &Arc<LiveClaudeSession>,
        saving: bool,
    ) -> ClaudeControlGuard {
        let Some(checked) = self
            .checked(live)
            .await
            .filter(|tool| self.permits(tool, saving))
        else {
            return Arc::new(|| false);
        };
        let grant = Arc::clone(self);
        let live = Arc::downgrade(live);
        Arc::new(move || {
            let Some(live) = live.upgrade() else {
                return false;
            };
            let readings = lock(&live.mcp_server_readings);
            let mut current = (*grant).clone();
            if let Some(settings) = &readings.overrides {
                current.apply(settings);
            } else {
                // confirm rejects another invalidation or a retired lifetime.
                current.tool = checked.clone();
            }
            current
                .confirm(&live, &readings)
                .is_some_and(|tool| grant.permits(&tool, saving))
        })
    }
}
