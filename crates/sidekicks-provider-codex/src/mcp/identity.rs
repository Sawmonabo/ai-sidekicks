//! Join Codex's server approval to its tool without guessing between concurrent calls.
//! Hook spellings are learned from calls, never parsed into server or tool names.

use std::collections::HashMap;

use serde_json::{Map, Value};
use sidekicks_contracts::mcp::server::{
    McpServerBindingRef, McpServerName, McpToolDescription, McpToolName,
};
use sidekicks_provider::driver::contract::known_names::DeliveredTool;
use sidekicks_provider::driver::mcp_server::status::{
    McpBindingLifetime, McpListedTool, McpServerStatusEmission, McpToolAnnotations,
};
use sidekicks_provider::port::permission_ask::McpToolAsk;
use sidekicks_provider::port::session_rules::RecordedTool;
use sidekicks_provider::tool_server_name::DAEMON_TOOL_SERVER_NAMES;
use sidekicks_std::mutex_lock::lock;

use super::proxy::CodexProxy;
use super::server_name::APPS_SERVER;
use super::status_list::{ServerScope, ServerStatuses};
use crate::app_server_protocol::{
    ITEM_COMPLETED_METHOD, ITEM_STARTED_METHOD, TURN_COMPLETED_METHOD,
};

/// Open calls and the spellings this conversation has joined to an exact binding.
#[derive(Default)]
pub(super) struct ToolIdentities {
    calls: HashMap<String, CallingTool>,
    spellings: HashMap<String, (String, String)>,
    // Keep ambiguous spellings ambiguous for the whole configuration.
    joined: HashMap<String, Option<JoinedTool>>,
}

struct JoinedTool {
    tool: RecordedTool,
    scope: ServerScope,
}

struct CallingTool {
    scope: ServerScope,
    server: McpServerName,
    name: McpToolName,
    turn: String,
    app: Option<McpServerName>,
}

/// The last status report for one server. A repeated registration supplies no hints.
#[derive(Default)]
pub(super) struct ListedTools {
    registrations: HashMap<ServerScope, Option<ToolList>>,
}

type ToolList = HashMap<McpToolName, ToolDetails>;

struct ToolDetails {
    annotations: McpToolAnnotations,
    description: Option<McpToolDescription>,
}

impl ToolIdentities {
    fn join(&mut self, id: &str, bindings: &HashMap<McpServerName, McpServerBindingRef>) {
        let Some(call) = self.calls.get(id) else {
            return;
        };
        let Some((turn, spelling)) = self.spellings.get(id) else {
            return;
        };
        if call.turn != *turn {
            return;
        }
        let identity =
            tool_binding(bindings, &call.server, call.app.as_ref()).map(|binding| RecordedTool {
                binding: binding.clone(),
                name: call.name.clone(),
            });
        if let Some(previous) = self.joined.get_mut(spelling) {
            if previous.as_ref().map(|joined| &joined.tool) != identity.as_ref() {
                *previous = None;
            } else if let Some(joined) = previous
                && joined.scope != call.scope
            {
                // The same spelling still identifies this tool, but no one registration.
                joined.scope = ServerScope::Unknown;
            }
        } else if self.joined.len() < 4096 {
            // At capacity later unknown spellings require the provider's own report again.
            self.joined.insert(
                spelling.clone(),
                identity.map(|tool| JoinedTool {
                    tool,
                    scope: call.scope.clone(),
                }),
            );
        }
    }
}

fn tool_binding<'a>(
    bindings: &'a HashMap<McpServerName, McpServerBindingRef>,
    server: &McpServerName,
    app: Option<&McpServerName>,
) -> Option<&'a McpServerBindingRef> {
    let shared = server.as_str() == APPS_SERVER;
    let name = app.unwrap_or(server);
    bindings.get(name).filter(|binding| {
        shared == app.is_some()
            && binding.server_name() == name
            && matches!(binding, McpServerBindingRef::Connector { .. }) == shared
    })
}

fn tool_list(tools: &[McpListedTool]) -> ToolList {
    let mut listed = ToolList::new();
    for tool in tools {
        let entry = listed
            .entry(tool.name.clone())
            .or_insert_with(|| ToolDetails {
                annotations: tool.annotations,
                description: tool.description.clone(),
            });
        if entry.description != tool.description {
            entry.description = None;
        }
        if entry.annotations != tool.annotations {
            entry.annotations = McpToolAnnotations::default();
        }
    }
    listed
}

impl ListedTools {
    // An unscoped approval can only use hints shared by every registration.
    fn annotations(&self, name: &McpToolName) -> Option<McpToolAnnotations> {
        let mut hints = self
            .registrations
            .values()
            .map(|tools| Some(tools.as_ref()?.get(name)?.annotations));
        let first = hints.next()??;
        hints.all(|hint| hint == Some(first)).then_some(first)
    }
}

impl CodexProxy {
    /// Fronted servers report directly on their thread route and supply no environment id.
    pub(crate) fn remember_tools(&self, emission: &McpServerStatusEmission) {
        if let Some(tools) = emission.tools.as_deref() {
            let tools = tool_list(tools);
            let mut listed = lock(&self.listed);
            let registrations = &mut listed
                .entry(emission.server_name.clone())
                .or_default()
                .registrations;
            if !matches!(registrations.get(&ServerScope::Thread), Some(None)) {
                registrations.insert(ServerScope::Thread, Some(tools));
            }
        }
    }

    /// Replace the snapshot only after alias restoration and the final page. Never let
    /// a later row decide between two listings of the same registration.
    pub(crate) fn remember_statuses(&self, statuses: &ServerStatuses) {
        let mut listed = HashMap::<McpServerName, ListedTools>::new();
        if statuses.complete {
            for (scope, emission) in &statuses.rows {
                listed
                    .entry(emission.server_name.clone())
                    .or_default()
                    .registrations
                    .entry(scope.clone())
                    .and_modify(|tools| *tools = None)
                    .or_insert_with(|| {
                        Some(tool_list(emission.tools.as_deref().unwrap_or_default()))
                    });
            }
        }
        *lock(&self.listed) = listed;
    }

    /// A listing alone says nothing about the spelling on a call. Only a matching hook and
    /// item can supply it, and an ambiguous or replaced binding gives no match.
    pub(crate) fn delivered_tools(&self) -> Vec<DeliveredTool> {
        let bindings = lock(&self.bindings);
        let identities = lock(&self.identities);
        let listed = lock(&self.listed);
        identities
            .joined
            .iter()
            .filter_map(|(spelling, joined)| {
                let joined = joined.as_ref()?;
                let tool = &joined.tool;
                let server = tool.binding.server_name();
                if bindings.get(server) != Some(&tool.binding) {
                    return None;
                }
                let description = listed
                    .get(server)
                    .and_then(|tools| {
                        tools
                            .registrations
                            .get(&joined.scope)?
                            .as_ref()?
                            .get(&tool.name)
                    })
                    .and_then(|row| row.description.clone());
                Some(DeliveredTool {
                    name: spelling.clone(),
                    description,
                })
            })
            .collect()
    }

    /// Track just the in-flight items Codex may ask about. Interrupted turns also release them.
    pub(crate) fn observe_item(&self, method: &str, params: &Map<String, Value>) {
        if method == TURN_COMPLETED_METHOD {
            if let Some(turn) = params
                .get("turn")
                .and_then(|turn| turn.get("id"))
                .and_then(Value::as_str)
            {
                let mut identities = lock(&self.identities);
                identities.calls.retain(|_, call| call.turn != turn);
                identities.spellings.retain(|_, (id, _)| id != turn);
            }
            return;
        }
        let Some(item) = params.get("item") else {
            return;
        };
        let Some(id) = item.get("id").and_then(Value::as_str) else {
            return;
        };
        if method == ITEM_COMPLETED_METHOD {
            let mut identities = lock(&self.identities);
            identities.calls.remove(id);
            identities.spellings.remove(id);
        } else if method == ITEM_STARTED_METHOD
            && item.get("type").and_then(Value::as_str)
                == Some(crate::app_server_protocol::MCP_TOOL_CALL_ITEM_TYPE)
            && let Some(turn) = params.get("turnId").and_then(Value::as_str)
            && let Some(server) = item
                .get("server")
                .and_then(Value::as_str)
                .and_then(|name| McpServerName::new(name.to_owned()).ok())
            && let Some(name) = item
                .get("tool")
                .and_then(Value::as_str)
                .and_then(|name| McpToolName::new(name.to_owned()).ok())
        {
            let app = (server.as_str() == APPS_SERVER)
                .then(|| {
                    item["appContext"]["connectorId"]
                        .as_str()
                        .and_then(|id| McpServerName::new(id.to_owned()).ok())
                })
                .flatten();
            let bindings = lock(&self.bindings);
            let mut identities = lock(&self.identities);
            identities.calls.insert(
                id.to_owned(),
                CallingTool {
                    scope: ServerScope::read(item),
                    server,
                    app,
                    name,
                    turn: turn.to_owned(),
                },
            );
            identities.join(id, &bindings);
        }
    }

    /// A server approval carries either its own tool name or a turn with an open call.
    pub(crate) fn elicited_tool(&self, params: &Map<String, Value>) -> Option<McpToolAsk> {
        let server = McpServerName::new(params.get("serverName")?.as_str()?.to_owned()).ok()?;
        let meta = params.get("_meta");
        let reported_tool = meta
            .and_then(|meta| meta.get("tool_name"))
            .filter(|value| !value.is_null());
        let named = reported_tool
            .and_then(Value::as_str)
            .and_then(|name| McpToolName::new(name.to_owned()).ok());
        let connector = meta
            .and_then(|meta| meta.get("connector_id"))
            .filter(|value| !value.is_null());
        let app = connector
            .and_then(Value::as_str)
            .and_then(|id| McpServerName::new(id.to_owned()).ok());
        let turn = params.get("turnId").and_then(Value::as_str);
        let identities = lock(&self.identities);
        let mut found = identities.calls.values().filter(|call| {
            call.server == server
                && turn == Some(call.turn.as_str())
                && (reported_tool.is_none() || named.as_ref() == Some(&call.name))
                && (connector.is_none() || app.is_some() && app == call.app)
        });
        let exact = found
            .next()
            .filter(|first| found.all(|other| other.name == first.name && other.app == first.app));
        let app = app.or_else(|| exact.and_then(|call| call.app.clone()));
        let name = named.or_else(|| exact.map(|call| call.name.clone()));
        drop(identities);
        Some(self.ask(server, app, name))
    }

    /// Returns a name delivered at the pre-tool hook for the same call. A different call
    /// in this turn can stand in only if it names the same tool with the same spelling.
    pub(crate) fn hook_spelling(&self, turn: &str, ask: &McpToolAsk) -> Option<String> {
        let name = ask.tool_name.as_ref()?;
        let binding = ask.binding.as_ref()?;
        let is_app = matches!(binding, McpServerBindingRef::Connector { .. });
        let identities = lock(&self.identities);
        let mut names = identities
            .calls
            .iter()
            .filter(|(_, call)| {
                call.turn == turn
                    && call.app.is_some() == is_app
                    && call.app.as_ref().unwrap_or(&call.server) == &ask.server_name
                    && call.name == *name
            })
            .map(|(id, _)| {
                identities
                    .spellings
                    .get(id)
                    .filter(|(at, _)| at == turn)
                    .map(|(_, name)| name)
            });
        let first = names.next()??;
        let joined = identities.joined.get(first)?.as_ref()?;
        (joined.tool.binding == *binding
            && joined.tool.name == *name
            && !first.trim().is_empty()
            && names.all(|other| other == Some(first)))
        .then(|| first.clone())
    }

    /// Apply this caller's tool list to the original registration.
    pub(crate) fn granted(
        &self,
        binding: &McpServerBindingRef,
        access: &crate::tools::CodexToolAccess,
    ) -> bool {
        let name = binding.server_name().as_str();
        !access.denies(name) && self.is_server_name(name) && self.current_registration(binding)
    }

    /// A removal can invalidate a declaration before the next table reaches this conversation.
    pub(crate) fn current_registration(&self, binding: &McpServerBindingRef) -> bool {
        self.admits(binding)
            && lock(&self.tool_settings)
                .lifetimes
                .get(binding.server_name())
                .is_some_and(McpBindingLifetime::is_current)
    }

    /// Only the open item in this turn can identify the destination for a helper grant.
    /// An earlier call can have the same hook spelling, even under the same configuration.
    fn open_tool(
        &self,
        bindings: &HashMap<McpServerName, McpServerBindingRef>,
        identities: &ToolIdentities,
        turn: &str,
        id: Option<&str>,
    ) -> Option<McpToolAsk> {
        let call = identities.calls.get(id?).filter(|call| call.turn == turn)?;
        let binding = tool_binding(bindings, &call.server, call.app.as_ref()).cloned();
        Some(self.tool_settings(
            call.app.as_ref().unwrap_or(&call.server).clone(),
            binding,
            Some(call.name.clone()),
        ))
    }

    /// Read the open item without using any historical spelling or approval.
    pub(crate) fn call_destination(&self, turn: &str, id: Option<&str>) -> Option<McpToolAsk> {
        let bindings = lock(&self.bindings);
        let identities = lock(&self.identities);
        self.open_tool(&bindings, &identities, turn, id)
    }

    /// The first hook can precede the item that identifies a shortened or colliding name.
    /// Only the authenticated route can enforce a narrower grant after that hook returns.
    pub(crate) fn permits_call(
        &self,
        tool: Option<&McpToolAsk>,
        access: &crate::tools::CodexToolAccess,
    ) -> bool {
        if let Some(tool) = tool {
            if let Some(binding) = &tool.binding {
                return tool.is_resolved() && tool.is_current() && self.granted(binding, access);
            }
            return DAEMON_TOOL_SERVER_NAMES.contains(&tool.server_name.as_str()) && self.is_live();
        }
        let external = lock(&self.external).upgrade();
        let bindings: Vec<_> = lock(&self.bindings).values().cloned().collect();
        self.is_live()
            && bindings.iter().all(|binding| {
                let name = binding.server_name().as_str();
                if self.granted(binding, access) {
                    return true;
                }
                external
                    .as_ref()
                    .and_then(|servers| servers.connection(name))
                    .and_then(|server| server.upgrade())
                    .is_some_and(|server| server.binding() == binding)
            })
    }

    /// Join an observed spelling for session rules and approval details. This can include a
    /// previous tool when Codex has yet to identify the current one.
    pub(crate) fn hooked_tool(
        &self,
        id: Option<&str>,
        turn: &str,
        name: &str,
    ) -> Option<McpToolAsk> {
        let bindings = lock(&self.bindings);
        let mut identities = lock(&self.identities);
        if let Some(id) = id {
            identities
                .spellings
                .insert(id.to_owned(), (turn.to_owned(), name.to_owned()));
            identities.join(id, &bindings);
        }
        if let Some(tool) = self.open_tool(&bindings, &identities, turn, id) {
            return Some(tool);
        }
        let joined = identities.joined.get(name)?.as_ref()?;
        self.current_tool(&bindings, &joined.tool)
    }

    /// A persisted rule can supply the observed pair on a restart only for the same binding.
    pub(crate) fn recorded_tool(&self, spelling: &str, tool: &RecordedTool) -> Option<McpToolAsk> {
        let bindings = lock(&self.bindings);
        if lock(&self.identities)
            .joined
            .get(spelling)
            .is_some_and(|current| current.as_ref().map(|joined| &joined.tool) != Some(tool))
        {
            return None;
        }
        self.current_tool(&bindings, tool)
    }

    fn current_tool(
        &self,
        bindings: &HashMap<McpServerName, McpServerBindingRef>,
        tool: &RecordedTool,
    ) -> Option<McpToolAsk> {
        let name = tool.binding.server_name();
        (bindings.get(name) == Some(&tool.binding)).then(|| {
            self.tool_settings(
                name.clone(),
                Some(tool.binding.clone()),
                Some(tool.name.clone()),
            )
        })
    }

    fn ask(
        &self,
        server: McpServerName,
        app: Option<McpServerName>,
        tool_name: Option<McpToolName>,
    ) -> McpToolAsk {
        let bindings = lock(&self.bindings);
        let binding = tool_binding(&bindings, &server, app.as_ref()).cloned();
        self.tool_settings(app.unwrap_or(server), binding, tool_name)
    }

    fn tool_settings(
        &self,
        server_name: McpServerName,
        binding: Option<McpServerBindingRef>,
        tool_name: Option<McpToolName>,
    ) -> McpToolAsk {
        let tools = lock(&self.tool_settings);
        let settings = binding
            .as_ref()
            .and_then(|_| tools.overrides.get(&server_name))
            .and_then(|changes| {
                changes
                    .iter()
                    .find(|change| Some(&change.tool_name) == tool_name.as_ref())
            });
        let annotations = tool_name
            .as_ref()
            .and_then(|tool| lock(&self.listed).get(&server_name)?.annotations(tool))
            .unwrap_or_default();
        McpToolAsk {
            lifetime: binding
                .as_ref()
                .and_then(|_| tools.lifetimes.get(&server_name))
                .cloned(),
            server_name,
            tool_name,
            binding,
            enabled: settings.and_then(|setting| setting.enabled),
            approval_mode: settings.and_then(|setting| setting.approval_mode),
            annotations,
        }
    }
}
