//! The tools one authenticated caller may delegate. The other provider
//! still resolves its own declarations and applies its own access checks.

use std::collections::HashSet;
use std::sync::Arc;

use sidekicks_contracts::agent::definition::{AgentResolvedConfiguration, ToolName};
use sidekicks_contracts::agent::methods::AgentSubscribeEntry;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::mcp::server::McpServerBindingRef;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_store::events::log_service::admission::AppendCancellation;

use crate::driver::ProviderDescriptor;
use crate::driver::agent_tools::AgentToolTarget;
use crate::driver::native_helpers::PeerToolCheck;
use crate::driver::registry::ProviderRegistry;
use crate::driver::session_control::CreateSessionParams;

/// One call's limits before approval. An absent scope leaves destination policy
/// intact. A present but empty selection permits no tools.
#[derive(Clone)]
pub struct BridgeScope {
    effects: HashSet<&'static str>,
    callbacks: HashSet<String>,
    servers: Vec<McpServerBindingRef>,
    current: Arc<dyn Fn(&McpServerBindingRef) -> bool + Send + Sync>,
}

impl BridgeScope {
    /// Capture only portable effects. A read implemented by a command tool
    /// can be delegated as a read, but read access never grants a shell.
    pub fn new(
        provider: &ProviderDescriptor,
        allows_builtin: impl Fn(&str) -> bool,
        callbacks: impl IntoIterator<Item = String>,
        mut servers: Vec<McpServerBindingRef>,
        current: impl Fn(&McpServerBindingRef) -> bool + Send + Sync + 'static,
    ) -> Self {
        let mut effects = HashSet::new();
        for &(name, effect) in provider.built_in_tools {
            if allows_builtin(name) {
                effects.insert(effect);
                for &(narrower, stand_in) in provider.tool_stand_ins {
                    if stand_in == effect {
                        effects.insert(narrower);
                    }
                }
            }
        }
        servers.retain(|binding| binding.provider().as_str() == provider.id);
        Self {
            effects,
            callbacks: callbacks.into_iter().collect(),
            servers,
            current: Arc::new(current),
        }
    }

    /// Intersect the role's tool list with this process's registered callbacks.
    pub fn restrict_callbacks(&mut self, admitted: &[String]) {
        self.callbacks.retain(|name| admitted.contains(name));
    }

    /// The effective callback selection after registration and caller limits.
    pub fn allows_callback(&self, name: &str) -> bool {
        self.callbacks.contains(name)
    }

    /// Only advertise destinations the caller could steer without expanding its access.
    pub fn allows_peer(
        &self,
        providers: &ProviderRegistry,
        session: SessionId,
        agent: &AgentSubscribeEntry,
    ) -> bool {
        self.select(providers, agent, None, Some(session), false)
            .is_ok()
    }

    /// Only a fresh conversation can change its tools. Its persisted opening
    /// and the provider must receive the same intersection, even when empty.
    pub fn narrow(
        &self,
        providers: &ProviderRegistry,
        agent: &mut AgentSubscribeEntry,
        opening: &CreateSessionParams,
    ) -> Result<(), DomainError> {
        let selected = self.select(providers, agent, Some(opening), None, true)?;
        let configuration =
            agent
                .resolved_configuration
                .get_or_insert_with(|| AgentResolvedConfiguration {
                    resolved_from_definition_id: None,
                    resolved_binding: agent.binding.clone(),
                    accent_hue: None,
                    tool_allowlist: None,
                    native_access: None,
                    native_role: None,
                    hooks: None,
                    memory_scope: None,
                    memory_name: None,
                    turn_cap: None,
                    instructions: String::new(),
                    goal: None,
                });
        configuration.tool_allowlist = Some(selected.tools);
        Ok(())
    }

    /// A steer needs the live peer's registrations, a new launch its prepared
    /// opening, and a follow-up both. Keep both ends current until enqueue.
    pub fn guard(
        &self,
        providers: &ProviderRegistry,
        agent: &AgentSubscribeEntry,
        peer: Option<SessionId>,
        opening: Option<&CreateSessionParams>,
        cancel: AppendCancellation,
    ) -> Result<AppendCancellation, DomainError> {
        let selected = self.select(providers, agent, opening, peer, false)?;
        if selected.targets.is_empty() {
            return Ok(cancel);
        }
        let current = Arc::clone(&self.current);
        Ok(cancel.requiring(move || {
            selected.targets.iter().all(|target| {
                if let AgentToolTarget::Server(binding) = target
                    && !current(binding)
                {
                    return false;
                }
                selected.peer.as_ref().is_none_or(|check| check(target))
            })
        }))
    }

    fn select(
        &self,
        providers: &ProviderRegistry,
        agent: &AgentSubscribeEntry,
        opening: Option<&CreateSessionParams>,
        peer: Option<SessionId>,
        narrowing: bool,
    ) -> Result<Selection, DomainError> {
        let provider = &agent.binding.provider_name;
        let descriptor = providers.descriptor(provider)?;
        // A stand-in runs the full operation on the receiving driver.
        // For example, its patch tool can create files as well as edit them.
        let permits = |effect: &str| {
            self.effects.contains(effect)
                && descriptor
                    .tool_stand_ins
                    .iter()
                    .all(|&(other, via)| via != effect || self.effects.contains(other))
        };
        let driver = providers.lookup(provider)?;
        let saved = agent.resolved_configuration.as_ref();
        let rules = saved.and_then(|configuration| configuration.tool_allowlist.as_deref());
        let native = saved
            .and_then(|configuration| configuration.native_access.as_ref())
            .filter(|access| &access.provider_name == provider)
            .zip(driver.native_callback_selector());
        let registered = opening
            .and_then(|params| params.callback_tools.as_deref())
            .unwrap_or_default();
        let mut selected = Selection::default();
        let live = std::cell::OnceCell::new();
        let permits_peer = |target: &AgentToolTarget| {
            peer.is_none_or(|session| {
                live.get_or_init(|| driver.peer_tool_check(session, agent.agent_id))
                    .as_ref()
                    .is_some_and(|check| check(target))
            })
        };
        // A selector names a tool within a registration. Only the destination
        // can establish which registration the selector will actually reach.
        let permits_server = |binding: &McpServerBindingRef| {
            if binding.provider() != provider || !(self.current)(binding) {
                return false;
            }
            if let Some(table) = opening.and_then(|params| params.tool_servers.as_ref()) {
                let mut matches = table.iter().filter(|server| {
                    server.is_enabled && server.binding.server_name() == binding.server_name()
                });
                if matches.next().map(|server| &server.binding) != Some(binding)
                    || matches.next().is_some()
                {
                    return false;
                }
            } else if peer.is_none() {
                return false;
            }
            permits_peer(&AgentToolTarget::Server(binding.clone()))
        };
        let expands = rules.is_none()
            || (native.is_some()
                && rules.is_some_and(|tools| tools.iter().any(|tool| tool.as_str() == "*")));
        if expands {
            if !narrowing {
                return Err(out_of_scope());
            }
            for &(name, effect) in descriptor.built_in_tools {
                if permits(effect) {
                    selected.add(name);
                }
            }
            for binding in self
                .servers
                .iter()
                .filter(|binding| permits_server(binding))
            {
                let name = binding.server_name().as_str();
                if native.is_some() {
                    if let Some(role) = saved.and_then(|saved| saved.native_role.as_ref())
                        && role.servers.iter().flatten().any(|server| server == name)
                        && let Some(rule) = driver.native_server_rule(name, None)
                    {
                        selected.add(&rule);
                    }
                } else if !registered.iter().any(|tool| tool.name == name)
                    && !descriptor
                        .built_in_tools
                        .iter()
                        .any(|&(tool, _)| tool == name)
                {
                    selected.add(name);
                }
            }
        }
        let callback = |name: &str| match native {
            Some((access, select)) => select(access, rules, name),
            None => rules
                .is_none_or(|tools| tools.iter().any(|tool| tool.as_str() == name))
                .then(|| name.to_owned()),
        };
        // Expand group selectors only against real registered tools. A broad
        // selector could otherwise admit tools added after this call.
        for tool in registered {
            if self.callbacks.contains(&tool.name)
                && let Some(name) = callback(&tool.name)
            {
                selected.add(&name);
            }
        }
        for tool in rules.into_iter().flatten() {
            let name = tool.as_str();
            if let Some(&(_, effect)) = descriptor
                .built_in_tools
                .iter()
                .find(|&&(own, _)| own == name)
            {
                if permits(effect) {
                    selected.add(name);
                    continue;
                }
            } else if let Some(key) = self
                .callbacks
                .iter()
                .find(|key| callback(key).as_deref() == Some(name))
            {
                // A different provider can offer an external server under
                // a callback name it does not itself register.
                if !narrowing
                    && opening.is_none_or(|_| registered.iter().any(|tool| &tool.name == key))
                {
                    let target = AgentToolTarget::Callback(key.clone());
                    if !permits_peer(&target) {
                        return Err(out_of_scope());
                    }
                    if peer.is_some() {
                        selected.targets.push(target);
                    }
                    selected.add(name);
                    continue;
                }
            } else if !registered.iter().any(|registered| registered.name == name)
                && let Some(binding) = self.servers.iter().find(|binding| {
                    let server = binding.server_name().as_str();
                    let matches = if native.is_some() {
                        driver.native_server_rule(server, Some(name)).is_some()
                    } else {
                        name == server
                    };
                    matches && permits_server(binding)
                })
            {
                selected
                    .targets
                    .push(AgentToolTarget::Server(binding.clone()));
                selected.add(name);
                continue;
            }
            if !narrowing {
                return Err(out_of_scope());
            }
        }
        selected.peer = live.into_inner().flatten();
        Ok(selected)
    }
}

#[derive(Default)]
struct Selection {
    tools: Vec<ToolName>,
    targets: Vec<AgentToolTarget>,
    peer: Option<PeerToolCheck>,
}

impl Selection {
    fn add(&mut self, name: &str) {
        if !self.tools.iter().any(|tool| tool.as_str() == name)
            && let Ok(name) = ToolName::new(name.to_owned())
        {
            self.tools.push(name);
        }
    }
}

fn out_of_scope() -> DomainError {
    DomainError::new(
        "This Sidekick can use tools the caller cannot delegate. Choose a narrower tool list.",
        RefusalCode::AuthInsufficientScope,
    )
}
