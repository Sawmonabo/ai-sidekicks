//! The catalog an agent's tool allowlist names from, for one provider binding: the provider's own
//! built-in tools from its descriptor, the daemon's callback tools a spawn of it is offered and the
//! configured tool servers. A name none of the three lists has left the catalog, and resolution
//! refuses it with the catalog's names beside it.

use std::collections::{BTreeMap, HashSet};

use sidekicks_contracts::agent::definition::ToolName;
use sidekicks_contracts::callback_tool::{
    AgentCallbackToolListResponse, AgentToolChoice, AgentToolContext, AgentToolStanding,
    CallbackToolEntry,
};
use sidekicks_contracts::mcp::server::McpServerBindingRef;
use sidekicks_contracts::provider::driver::tools::SessionCallbackTool;
use sidekicks_contracts::wire::list::BoundedVec;
use sidekicks_contracts::wire::record::Record;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_ipc::registry::HandlerError;
use sidekicks_provider::driver::ProviderDescriptor;
use sidekicks_provider::driver::agent_run::is_task_control;
use sidekicks_provider::driver::native_helpers::{NativeServerSelector, PortableTool};
use sidekicks_provider::driver::registry::ProviderRegistry;
use sidekicks_provider::tool_call_action::tool_word;

/// The allowlisted names no source of the catalog lists, and every name the catalog does list,
/// which the `allowlistUnrealizable` refusal carries.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UnlistedTools {
    /// The allowlisted names no source lists, in the allowlist's order; at least one.
    pub tool_names: BoundedVec<ToolName, 1, { usize::MAX }>,
    /// Every selectable name for the binding: the built-in tools in the descriptor's order,
    /// then the callback tools, then the configured tool servers.
    pub supported_tool_names: Vec<ToolName>,
}

/// Checks `allowlist` against the catalog of the provider `descriptor` describes (which the caller
/// reads through the provider registry): its built-in tools, those of `callback_tools` a spawn of
/// it is offered, and `tool_server_names`, the names the configured tool servers' catalog lists as
/// an allowlist spells them; `None` when every name is listed. Names are compared as stored, in the
/// provider's own spelling.
pub fn find_unlisted_tools(
    allowlist: &[ToolName],
    descriptor: &ProviderDescriptor,
    callback_tools: &[SessionCallbackTool],
    tool_server_names: &[ToolName],
) -> Option<UnlistedTools> {
    let built_in_names = descriptor.built_in_tools.iter().map(|&(name, _)| name);
    let callbacks = callback_tools
        .iter()
        .map(|tool| tool.name.as_str())
        .collect::<HashSet<_>>();
    let kind = |name: &str| descriptor.portable_tool(name, callbacks.contains(name));
    let is_listed = |name: &ToolName| {
        kind(name.as_str()) != PortableTool::Server || tool_server_names.contains(name)
    };
    let unlisted: Vec<ToolName> = allowlist
        .iter()
        .filter(|name| !is_listed(name))
        .cloned()
        .collect();
    let tool_names = BoundedVec::new(unlisted)?;
    let supported_tool_names = built_in_names
        .chain(
            callback_tools
                .iter()
                .map(|tool| tool.name.as_str())
                .filter(|name| !is_task_control(name) && kind(name) == PortableTool::Callback),
        )
        .map(|name| {
            FreeFormText::new(name.to_owned()).expect("a built-in or callback tool's name fits")
        })
        .chain(
            tool_server_names
                .iter()
                .filter(|name| kind(name.as_str()) == PortableTool::Server)
                .cloned(),
        )
        .collect();
    Some(UnlistedTools {
        tool_names,
        supported_tool_names,
    })
}

/// Project a single checkbox per stored spelling, using only the current bindings' catalogs.
/// The editor supplies server identities for display. A run still checks its own registrations.
pub fn definition_tool_choices(
    context: &AgentToolContext,
    providers: &ProviderRegistry,
    callbacks: impl Fn(&ProviderDescriptor) -> Result<Vec<CallbackToolEntry>, HandlerError>,
) -> Result<AgentCallbackToolListResponse, HandlerError> {
    let mut tools = BTreeMap::new();
    let mut groups = BTreeMap::<ToolName, Vec<(&str, AgentToolChoice)>>::new();
    let mut count = 0;
    for (provider, driver) in providers.drivers() {
        if !context.providers.is_empty() && !context.providers.contains(provider) {
            continue;
        }
        count += 1;
        let descriptor = providers.descriptor(provider)?;
        let native_format = driver.native_callback_selector();
        let native = context
            .native_provider
            .as_ref()
            .filter(|id| *id == provider)
            .and(native_format);
        let registered = callbacks(descriptor)?;
        let names = registered
            .iter()
            .map(|tool| tool.name.as_str())
            .collect::<HashSet<_>>();
        let kind = |name: &str| descriptor.portable_tool(name, names.contains(name));
        let mut add = |choice: AgentToolChoice| {
            groups
                .entry(choice.selector.clone())
                .or_default()
                .push((descriptor.name, choice));
        };

        for &(name, effect) in descriptor.built_in_tools {
            add(AgentToolChoice {
                standing: AgentToolStanding::Available,
                selector: ToolName::new(name.to_owned()).expect("a declared tool name fits"),
                alternate: None,
                label: driver.built_in_tool_label(name, effect).to_owned(),
                provider: Some(provider.clone()),
                callback: None,
            });
        }
        for tool in &registered {
            let name = tool.name.as_str();
            // Handle controls reserve their names but are never independent grants.
            if is_task_control(name) {
                continue;
            }
            let spelling = match native_format {
                Some(format) => ToolName::new((format.qualify)(name))
                    .map_err(|error| HandlerError::Internal(error.into()))?,
                None => tool.name.clone(),
            };
            let selector = if native.is_some() {
                spelling.clone()
            } else if kind(name) == PortableTool::Callback {
                tool.name.clone()
            } else {
                continue;
            };
            add(AgentToolChoice {
                standing: AgentToolStanding::Available,
                selector,
                alternate: None,
                label: tool
                    .label
                    .as_ref()
                    .map_or("Tool", ToolName::as_str)
                    .to_owned(),
                provider: None,
                callback: Some(tool.name.clone()),
            });
            let (_, selectors) = tools
                .entry(tool.name.clone())
                .or_insert_with(|| (tool.clone(), BTreeMap::new()));
            selectors.insert(provider.clone(), spelling);
        }

        let mut servers = BTreeMap::<ToolName, Option<AgentToolChoice>>::new();
        for binding in context
            .servers
            .iter()
            .filter(|binding| binding.provider() == provider)
        {
            let name = binding.server_name();
            let label = match binding {
                McpServerBindingRef::Plugin { scope_ref, .. } if native.is_some() => {
                    format!("{} · {}", name.as_str(), scope_ref.as_str())
                }
                McpServerBindingRef::User { .. }
                | McpServerBindingRef::Project { .. }
                | McpServerBindingRef::Local { .. }
                | McpServerBindingRef::Plugin { .. }
                | McpServerBindingRef::Connector { .. }
                | McpServerBindingRef::Managed { .. } => name.as_str().to_owned(),
            };
            let (selector, alternate) = if native.is_some() {
                let Some(pair) = driver
                    .native_server_selector(binding)
                    .and_then(server_selectors)
                else {
                    continue;
                };
                pair
            } else if kind(name.as_str()) == PortableTool::Server {
                (name.clone(), None)
            } else {
                continue;
            };
            // Many scopes can refer to one registration. Distinct names that collapse to a
            // single native selector cannot be offered as independent grants.
            servers
                .entry(selector.clone())
                .and_modify(|entry| {
                    if entry.as_ref().is_some_and(|choice| choice.label != label) {
                        *entry = None;
                    }
                })
                .or_insert_with(|| {
                    Some(AgentToolChoice {
                        standing: if native.is_some() && !context.servers_complete {
                            AgentToolStanding::Incomplete
                        } else {
                            AgentToolStanding::Available
                        },
                        selector,
                        alternate,
                        label,
                        provider: None,
                        callback: None,
                    })
                });
        }
        for server in servers.into_values().flatten() {
            add(server);
        }
    }
    // A native shorthand can itself be the exact name of a server on another binding.
    // Only combine spellings when they describe the same grants on every binding.
    let selectors = groups.keys().cloned().collect::<HashSet<_>>();
    let mut separate = Vec::new();
    for group in groups.values_mut() {
        for (provider, choice) in group {
            let Some(alternate) = choice.alternate.take() else {
                continue;
            };
            if selectors.contains(&alternate) {
                separate.push((
                    *provider,
                    AgentToolChoice {
                        selector: alternate,
                        ..choice.clone()
                    },
                ));
            } else {
                choice.alternate = Some(alternate);
            }
        }
    }
    for (provider, choice) in separate {
        groups
            .entry(choice.selector.clone())
            .or_default()
            .push((provider, choice));
    }
    let mut choices = groups
        .into_values()
        .map(|group| combined_choice(group, count, context.servers_complete))
        .collect::<Vec<_>>();
    let mut known = choices
        .iter()
        .flat_map(|choice| std::iter::once(choice.selector.clone()).chain(choice.alternate.clone()))
        .collect::<HashSet<_>>();
    for saved in &context.saved {
        if !known.insert(saved.clone()) {
            continue;
        }
        // A scoped rule does not check the box for the broader tool. Never derive a tool
        // name from a qualified protocol identifier or recase a rule's arguments.
        let name = saved.as_str();
        let label = (!name.contains('(') && !is_task_control(name))
            .then(|| tool_word(name))
            .flatten()
            .map_or_else(|| "Tool".to_owned(), |word| word.as_str().to_owned());
        choices.push(AgentToolChoice {
            selector: saved.clone(),
            alternate: None,
            label,
            provider: None,
            callback: None,
            standing: AgentToolStanding::Saved,
        });
    }
    Ok(AgentCallbackToolListResponse {
        tools: tools
            .into_values()
            .map(|(mut tool, selectors)| {
                tool.provider_selectors = Record::new(selectors);
                tool
            })
            .collect(),
        choices: Some(choices),
    })
}

// Preserve an existing short form even when adding the wildcard would exceed the name limit.
fn server_selectors(rule: NativeServerSelector) -> Option<(ToolName, Option<ToolName>)> {
    let alternate = rule.alternate.and_then(|name| ToolName::new(name).ok());
    match ToolName::new(rule.selector) {
        Ok(name) => Some((name, alternate)),
        Err(_) => alternate.map(|name| (name, None)),
    }
}

fn combined_choice(
    mut group: Vec<(&str, AgentToolChoice)>,
    providers: usize,
    complete: bool,
) -> AgentToolChoice {
    let (provider, mut choice) = group.remove(0);
    let shared = group.iter().all(|(_, other)| other == &choice);
    if !complete
        && (group.len() + 1 < providers
            || group
                .iter()
                .any(|(_, other)| other.standing == AgentToolStanding::Incomplete))
    {
        choice.standing = AgentToolStanding::Incomplete;
    }
    if shared {
        if choice.provider.is_none() {
            if choice.callback.is_none() {
                choice.label.push_str(" · Tool server");
            }
            if group.len() + 1 < providers {
                let labels = std::iter::once(provider)
                    .chain(group.iter().map(|(name, _)| *name))
                    .collect::<Vec<_>>();
                choice.label.push_str(" · ");
                choice.label.push_str(&labels.join(", "));
            }
        }
    } else {
        // One portable spelling can grant a built-in on one provider and a server on another.
        let caption = |name: &str, entry: &AgentToolChoice| {
            let kind = if entry.provider.is_some() {
                ""
            } else if entry.callback.is_some() {
                " · Callback"
            } else {
                " · Tool server"
            };
            format!("{}{kind} · {name}", entry.label)
        };
        choice.label = std::iter::once(caption(provider, &choice))
            .chain(group.iter().map(|(name, entry)| caption(name, entry)))
            .collect::<Vec<_>>()
            .join(" / ");
        choice.provider = None;
        choice.callback = None;
    }
    choice
}
