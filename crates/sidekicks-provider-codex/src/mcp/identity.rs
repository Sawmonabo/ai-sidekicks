//! Join Codex's server approval to its tool without guessing between concurrent calls.
//! Only the current conversation's listed names, annotations and open items are kept.

use std::collections::{BTreeMap, HashSet};

use serde_json::{Map, Value};
use sidekicks_contracts::mcp::server::{McpServerBindingRef, McpServerName, McpToolName};
use sidekicks_provider::driver::mcp_server::status::McpServerStatusEmission;
use sidekicks_provider::port::permission_ask::McpToolAsk;
use sidekicks_std::mutex_lock::lock;

use crate::app_server_protocol::{
    ITEM_COMPLETED_METHOD, ITEM_STARTED_METHOD, TURN_COMPLETED_METHOD,
};
use crate::written_names::qualify_codex_tool_names;

use super::proxy::CodexProxy;

/// The identity retained until an item or its turn finishes.
pub(super) struct CallingTool {
    server: McpServerName,
    name: McpToolName,
    turn: String,
    app: Option<McpServerName>,
}

impl CodexProxy {
    /// Keep the latest name and hint pairs. Descriptions and schemas stay in the inventory.
    pub(crate) fn remember_tools(&self, emission: &McpServerStatusEmission) {
        if let Some(tools) = &emission.tools {
            lock(&self.listed).insert(
                emission.server_name.clone(),
                tools
                    .iter()
                    .map(|tool| (tool.name.clone(), tool.annotations))
                    .collect(),
            );
        }
    }

    /// Track just the in-flight items Codex may ask about. Interrupted turns also release them.
    pub(crate) fn observe_item(&self, method: &str, params: &Map<String, Value>) {
        if method == TURN_COMPLETED_METHOD {
            if let Some(turn) = params
                .get("turn")
                .and_then(|turn| turn.get("id"))
                .and_then(Value::as_str)
            {
                lock(&self.calls).retain(|_, call| call.turn != turn);
                lock(&self.spellings).retain(|_, (id, _)| id != turn);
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
            lock(&self.calls).remove(id);
            lock(&self.spellings).remove(id);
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
            let app = (server.as_str() == super::server_name::APPS_SERVER)
                .then(|| {
                    item["appContext"]["connectorId"]
                        .as_str()
                        .and_then(|id| McpServerName::new(id.to_owned()).ok())
                })
                .flatten();
            lock(&self.calls).insert(
                id.to_owned(),
                CallingTool {
                    server,
                    app,
                    name,
                    turn: turn.to_owned(),
                },
            );
        }
    }

    /// A server approval carries either its own tool name or a turn with an open call.
    pub(crate) fn elicited_tool(&self, params: &Map<String, Value>) -> Option<McpToolAsk> {
        let server = McpServerName::new(params.get("serverName")?.as_str()?.to_owned()).ok()?;
        let meta = params.get("_meta");
        let named = meta
            .and_then(|meta| meta.get("tool_name"))
            .and_then(Value::as_str)
            .and_then(|name| McpToolName::new(name.to_owned()).ok());
        let turn = params.get("turnId").and_then(Value::as_str);
        let calls = lock(&self.calls);
        let mut found = calls.values().filter(|call| {
            call.server == server
                && turn == Some(call.turn.as_str())
                && named.as_ref().is_none_or(|tool| tool == &call.name)
        });
        let exact = found
            .next()
            .filter(|first| found.all(|other| other.name == first.name && other.app == first.app));
        let app = if server.as_str() == super::server_name::APPS_SERVER {
            meta.and_then(|meta| meta.get("connector_id"))
                .and_then(Value::as_str)
                .and_then(|id| McpServerName::new(id.to_owned()).ok())
                .or_else(|| exact.and_then(|call| call.app.clone()))
        } else {
            None
        };
        let name = named.or_else(|| exact.map(|call| call.name.clone()));
        drop(calls);
        Some(self.ask(app.unwrap_or(server), name))
    }

    /// Returns a name delivered at the pre-tool hook for the same call. A different call
    /// in this turn can stand in only if it names the same tool with the same spelling.
    pub(crate) fn hook_spelling(&self, turn: &str, ask: &McpToolAsk) -> Option<String> {
        let name = ask.tool_name.as_ref()?;
        let calls = lock(&self.calls);
        let spellings = lock(&self.spellings);
        let mut names = calls
            .iter()
            .filter(|(_, call)| {
                call.turn == turn
                    && call.app.as_ref().unwrap_or(&call.server) == &ask.server_name
                    && call.name == *name
            })
            .filter_map(|(id, _)| spellings.get(id).map(|(_, name)| name));
        let first = names.next()?;
        names.all(|other| other == first).then(|| first.clone())
    }

    /// Restore a revoked tool's subject only against the active binding for this session.
    pub(crate) fn revoked_tool(
        &self,
        binding: &McpServerBindingRef,
        subject: String,
    ) -> Option<McpToolAsk> {
        let ask = self.ask(
            binding.server_name().clone(),
            Some(McpToolName::new(subject).ok()?),
        );
        (ask.binding.as_ref() == Some(binding)).then_some(ask)
    }

    /// The call id is exact even when Codex abbreviated a long or colliding tool name.
    pub(crate) fn hooked_tool(
        &self,
        id: Option<&str>,
        turn: Option<&str>,
        name: &str,
    ) -> Option<McpToolAsk> {
        if let Some((id, turn)) = id.zip(turn) {
            lock(&self.spellings).insert(id.to_owned(), (turn.to_owned(), name.to_owned()));
        }
        if let Some(id) = id
            && let Some(call) = lock(&self.calls).get(id)
        {
            return Some(self.ask(
                call.app.as_ref().unwrap_or(&call.server).clone(),
                Some(call.name.clone()),
            ));
        }
        // An app's hook names the shared server. A repeated tool name across apps
        // cannot identify the caller until Codex supplies its connector or call id.
        let apps: HashSet<_> = lock(&self.bindings)
            .values()
            .filter_map(|binding| match binding {
                McpServerBindingRef::Connector { server_name, .. } => Some(server_name.clone()),
                _ => None,
            })
            .collect();
        let listed = lock(&self.listed);
        let mut tools = BTreeMap::new();
        for (server, entries) in listed.iter() {
            let namespace = if apps.contains(server) {
                super::server_name::APPS_SERVER
            } else {
                server.as_str()
            };
            for (tool, _) in entries {
                tools
                    .entry((namespace, tool.as_str()))
                    .and_modify(|entry| *entry = None)
                    .or_insert(Some((server, tool)));
            }
        }
        let raw: Vec<_> = tools.keys().copied().collect();
        let names = qualify_codex_tool_names(&raw);
        let index = names.iter().position(|candidate| candidate == name)?;
        let (server, tool) = tools[&raw[index]]?;
        let selected = (server.clone(), tool.clone());
        drop(listed);
        Some(self.ask(selected.0, Some(selected.1)))
    }

    fn ask(&self, server_name: McpServerName, tool_name: Option<McpToolName>) -> McpToolAsk {
        let binding = lock(&self.bindings).get(&server_name).cloned();
        let overrides = lock(&self.overrides);
        let settings = overrides.get(&server_name).and_then(|changes| {
            changes
                .iter()
                .find(|change| Some(&change.tool_name) == tool_name.as_ref())
        });
        let annotations = lock(&self.listed)
            .get(&server_name)
            .and_then(|tools| {
                tools
                    .iter()
                    .find(|(name, _)| Some(name) == tool_name.as_ref())
            })
            .map(|(_, hints)| *hints)
            .unwrap_or_default();
        McpToolAsk {
            server_name,
            tool_name,
            binding,
            enabled: settings.and_then(|setting| setting.enabled),
            approval_mode: settings.and_then(|setting| setting.approval_mode),
            annotations,
        }
    }
}
