//! Per-plugin switches are selected by the installed plugin id and its server name.

use std::path::Path;

use serde_json::{Map, Value, json};
use sidekicks_contracts::mcp::server::McpServerBindingRef;
use sidekicks_provider::driver::mcp_server::write::ENTRY_SWITCH_MEMBER;

use super::{CodexLoadedServers, is_kept_by_codex};
use crate::mcp::config::attribution::PLUGINS_KEY;
use crate::mcp::config::server_entry::COMMAND_MEMBER;
use crate::mcp::sandbox_wrap::{CodexSandboxWrap, wrap_codex_stdio_server};
use crate::plugins::InstalledServers;
use crate::thread::settings::{CodexThreadSettings, MCP_SERVERS_KEY};

impl CodexLoadedServers {
    /// Starts with every plugin server off, so copies and restricted conversations can
    /// only run the entries explicitly granted to them.
    pub(crate) fn note_plugins(&mut self, plugins: Vec<InstalledServers>) {
        self.plugins = plugins;
        for plugin in &self.plugins {
            let switches: Map<_, _> = plugin
                .servers
                .iter()
                .map(|name| (name.clone(), json!({ENTRY_SWITCH_MEMBER:false})))
                .collect();
            self.plugin_switches
                .insert(plugin.id.clone(), json!({MCP_SERVERS_KEY:switches}));
        }
    }

    /// Local plugin commands can be sandboxed and routed at the top level. Codex keeps
    /// address entries so a plugin's own OAuth sign-in stays with the account that made it.
    pub(crate) async fn switch_plugins(
        &mut self,
        home: &Path,
        settings: &CodexThreadSettings,
        wrap: Option<&CodexSandboxWrap>,
        policy: &crate::mcp::proxy::RoutingPolicy,
        overrides: &sidekicks_provider::driver::mcp_server::status::McpToolOverrides,
        servers: &mut Map<String, Value>,
    ) -> Result<(), crate::session::errors::CodexError> {
        if !settings.tool_servers.iter().any(|selected| {
            selected.is_enabled && matches!(selected.binding, McpServerBindingRef::Plugin { .. })
        }) {
            return Ok(());
        }
        let inspect = wrap.is_some() || policy.front_plugins || !overrides.is_empty();
        let declarations = if inspect && !self.plugins.is_empty() {
            crate::mcp::config::plugins::server_entries(home, &self.plugins).await
        } else {
            Vec::new()
        };
        for selected in &settings.tool_servers {
            let McpServerBindingRef::Plugin {
                scope_ref,
                server_name,
                ..
            } = &selected.binding
            else {
                continue;
            };
            let name = server_name.as_str();
            if !selected.is_enabled
                || is_kept_by_codex(name)
                || settings
                    .agent_settings
                    .as_ref()
                    .is_some_and(|agent| !agent.allows_tool(name))
            {
                continue;
            }
            let Some(plugin) = self
                .plugins
                .iter()
                .find(|plugin| plugin.name == scope_ref.as_str() && plugin.servers.contains(name))
            else {
                continue;
            };
            let mut native = None;
            if inspect {
                let Some(server) = declarations.iter().find(|server| {
                    server.plugin_key == plugin.id && server.declaration.binding == selected.binding
                }) else {
                    continue;
                };
                let entry = server.compose_codex_entry();
                if entry.contains_key(COMMAND_MEMBER) && (wrap.is_some() || policy.front_plugins) {
                    if !policy.allows_plugin(server)
                        || (sidekicks_platforms::distribution_of(home).is_some()
                            && server.declaration.names_windows_program())
                    {
                        continue;
                    }
                    // An existing table under that name would merge its own transport.
                    // Route composition handles the collision before Codex sees the table.
                    let entry = if let Some(wrap) = wrap {
                        wrap_codex_stdio_server(wrap, &entry)
                    } else {
                        entry
                    };
                    servers.insert(name.to_owned(), Value::Object(entry));
                    continue;
                }
                native = Some(entry);
            }
            if let Some(entry) = self.plugin_switches.get_mut(&plugin.id) {
                let server = &mut entry[MCP_SERVERS_KEY][name];
                server[ENTRY_SWITCH_MEMBER] = Value::Bool(true);
                if let Some(changes) = overrides.get(server_name)
                    && let Some(entry) = server.as_object_mut()
                {
                    crate::mcp::config::tools::apply_session_overrides(
                        entry,
                        native.as_ref(),
                        changes,
                    )?;
                }
            }
        }
        Ok(())
    }

    /// Merges only the plugin server switches, preserving the session pack's exclusions.
    pub(crate) fn apply_plugin_switches(&self, config: &mut Map<String, Value>) {
        if self.plugin_switches.is_empty() {
            return;
        }
        let plugins = config
            .entry(PLUGINS_KEY.to_owned())
            .or_insert_with(|| json!({}));
        for (id, settings) in &self.plugin_switches {
            plugins[id.as_str()][MCP_SERVERS_KEY] = settings[MCP_SERVERS_KEY].clone();
        }
    }
}
