//! The tools one authenticated caller may delegate. The other provider
//! still resolves its own declarations and applies its own access checks.

use std::collections::HashSet;
use std::sync::Arc;

use sidekicks_contracts::agent::definition::{AgentResolvedConfiguration, ToolName};
use sidekicks_contracts::agent::methods::AgentSubscribeEntry;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::mcp::server::McpServerBindingRef;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_store::events::log_service::admission::AppendCancellation;

use crate::driver::ProviderDescriptor;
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
        servers: Vec<McpServerBindingRef>,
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
    pub fn allows_peer(&self, providers: &ProviderRegistry, agent: &AgentSubscribeEntry) -> bool {
        self.select(providers, agent, None).is_ok()
    }

    /// Only a fresh conversation can change its tools. Its persisted opening
    /// and the provider must receive the same intersection, even when empty.
    pub fn narrow(
        &self,
        providers: &ProviderRegistry,
        agent: &mut AgentSubscribeEntry,
        opening: &CreateSessionParams,
    ) -> Result<(), DomainError> {
        let selected = self.select(providers, agent, Some(opening))?;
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

    /// A live peer cannot trade one set of tools for another on a steer or
    /// follow-up. Hold only the original registrations actually needed by
    /// the selected tools, until the queue accepts the operation.
    pub fn guard(
        &self,
        providers: &ProviderRegistry,
        agent: &AgentSubscribeEntry,
        cancel: AppendCancellation,
    ) -> Result<AppendCancellation, DomainError> {
        let selected = self.select(providers, agent, None)?;
        if selected.servers.is_empty() {
            return Ok(cancel);
        }
        let current = Arc::clone(&self.current);
        Ok(cancel.requiring(move || selected.servers.iter().all(|binding| current(binding))))
    }

    fn select(
        &self,
        providers: &ProviderRegistry,
        agent: &AgentSubscribeEntry,
        opening: Option<&CreateSessionParams>,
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
        let expands = rules.is_none()
            || (native.is_some()
                && rules.is_some_and(|tools| tools.iter().any(|tool| tool.as_str() == "*")));
        if expands {
            let opening = opening.ok_or_else(out_of_scope)?;
            for &(name, effect) in descriptor.built_in_tools {
                if permits(effect) {
                    selected.add(name);
                }
            }
            if let Some(role) = saved
                .and_then(|configuration| configuration.native_role.as_ref())
                .filter(|_| native.is_some())
            {
                for name in role.servers.iter().flatten() {
                    if self.servers.iter().any(|binding| {
                        binding.server_name().as_str() == name.as_str() && (self.current)(binding)
                    }) && let Some(rule) = driver.native_server_rule(name, None)
                    {
                        selected.add(&rule);
                    }
                }
            } else if native.is_none() {
                for server in opening
                    .tool_servers
                    .iter()
                    .flatten()
                    .filter(|server| server.is_enabled)
                {
                    let name = server.binding.server_name().as_str();
                    if !registered.iter().any(|tool| tool.name == name)
                        && !descriptor
                            .built_in_tools
                            .iter()
                            .any(|&(tool, _)| tool == name)
                        && self.servers.iter().any(|binding| {
                            binding.server_name().as_str() == name && (self.current)(binding)
                        })
                    {
                        selected.add(name);
                    }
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
            } else if self
                .callbacks
                .iter()
                .any(|key| callback(key).as_deref() == Some(name))
            {
                if opening.is_none() {
                    selected.add(name);
                    continue;
                }
            } else if !registered.iter().any(|registered| registered.name == name)
                && let Some(binding) = self.servers.iter().find(|binding| {
                    let server = binding.server_name().as_str();
                    if native.is_some() {
                        driver.native_server_rule(server, Some(name)).is_some()
                    } else {
                        name == server
                    }
                })
                && (self.current)(binding)
            {
                selected.servers.push(binding.clone());
                selected.add(name);
                continue;
            }
            if opening.is_none() {
                return Err(out_of_scope());
            }
        }
        Ok(selected)
    }
}

#[derive(Default)]
struct Selection {
    tools: Vec<ToolName>,
    servers: Vec<McpServerBindingRef>,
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
