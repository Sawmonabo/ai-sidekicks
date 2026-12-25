//! Codex merges package settings by full plugin id. A disabled or missing registration can
//! still shadow a plugin with the same server name. Keep the choice explicit on each request.

use serde_json::{Map, Value, json};
use sidekicks_contracts::mcp::server::McpServerBindingRef;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_provider::driver::mcp_server::write::ENTRY_SWITCH_MEMBER;
use sidekicks_provider::driver::session_pack::SkillPack;

use super::{CodexLoadedServers, is_kept_by_codex};
use crate::mcp::config::attribution::PLUGINS_KEY;
use crate::mcp::config::plugins::{
    CodexPluginServer, PLUGIN_DEFAULT, PluginServers, RETIRED_AUTH, allows_plugin,
    prepare_plugin_data, server_entries,
};
use crate::mcp::config::server_entry::{
    CODEX_TOOL_APPROVAL_MODE, COMMAND_MEMBER, DEFAULT_TOOLS_APPROVAL_MODE_MEMBER,
    DISABLED_TOOLS_MEMBER, ENABLED_TOOLS_MEMBER, TOOL_APPROVAL_MODE_MEMBER, TOOLS_MEMBER,
    is_switched_off,
};
use crate::mcp::config::tools::{tool_limits, write_limits};
use crate::mcp::proxy::RoutingPolicy;
use crate::mcp::sandbox_wrap::{CodexSandboxWrap, wrap_codex_stdio_server};
use crate::plugins::InstalledServers;
use crate::service::supervisor::CodexService;
use crate::session::errors::CodexError;
use crate::thread::settings::{CodexThreadSettings, MCP_SERVERS_KEY};

impl CodexLoadedServers {
    /// Capture explicit switches, including ids absent from the catalog. A plugin may
    /// have a policy entry without any server settings.
    pub(super) fn plugin_policy(config: &Value) -> Map<String, Value> {
        let mut policies = Map::new();
        for (id, plugin) in config[PLUGINS_KEY].as_object().into_iter().flatten() {
            let mut policy = json!({});
            if let Some(enabled) = plugin[ENTRY_SWITCH_MEMBER].as_bool() {
                policy[ENTRY_SWITCH_MEMBER] = Value::Bool(enabled);
            }
            for (name, server) in plugin[MCP_SERVERS_KEY].as_object().into_iter().flatten() {
                for key in [
                    ENTRY_SWITCH_MEMBER,
                    ENABLED_TOOLS_MEMBER,
                    DISABLED_TOOLS_MEMBER,
                ] {
                    if let Some(value) = server.get(key).filter(|value| !value.is_null()) {
                        policy[MCP_SERVERS_KEY][name][key] = value.clone();
                    }
                }
                if server.get(RETIRED_AUTH).is_some() {
                    // Even a false value represents an unsupported authentication policy.
                    policy[MCP_SERVERS_KEY][name][RETIRED_AUTH] = Value::Bool(true);
                }
            }
            policies.insert(id.clone(), policy);
        }
        policies
    }

    /// Protect a call that newly trusts a project. A disabled layer's transport switches
    /// and filters are absent from the effective read, so the affected package must wait
    /// until the next read can establish its effective restrictions.
    pub(super) fn hold_project_plugins(&mut self, config: &Value) {
        for (id, plugin) in config[PLUGINS_KEY].as_object().into_iter().flatten() {
            if plugin.get(ENTRY_SWITCH_MEMBER).is_some() || plugin.get(MCP_SERVERS_KEY).is_some() {
                let policy = self
                    .plugin_policy
                    .entry(id.clone())
                    .or_insert_with(|| json!({}));
                policy[ENTRY_SWITCH_MEMBER] = Value::Bool(false);
            }
        }
    }

    /// A project may become trusted on this call. Account and machine approval settings
    /// still govern its plugins just as they do the top-level table.
    pub(super) fn note_plugin_approvals(&mut self, config: &Value, is_home: bool) {
        if is_home {
            self.personal_plugin_policy = Self::plugin_policy(config);
        }
        for (id, plugin) in config[PLUGINS_KEY].as_object().into_iter().flatten() {
            if id == PLUGIN_DEFAULT {
                continue;
            }
            let policy = self.plugin_policy.entry(id.clone()).or_insert_with(|| {
                // An id absent from the effective read cannot become active on this request.
                json!({ENTRY_SWITCH_MEMBER:false})
            });
            // A project supplies keys to neutralize, never approval values. Delay
            // filling them until we know the package's own default and tool settings.
            let mode = |value: &Value| if is_home { value.clone() } else { Value::Null };
            for (name, server) in plugin[MCP_SERVERS_KEY].as_object().into_iter().flatten() {
                let default = &server[DEFAULT_TOOLS_APPROVAL_MODE_MEMBER];
                if !default.is_null() {
                    policy[MCP_SERVERS_KEY][name][DEFAULT_TOOLS_APPROVAL_MODE_MEMBER] =
                        mode(default);
                }
                for (tool, settings) in server[TOOLS_MEMBER].as_object().into_iter().flatten() {
                    let approval = &settings[TOOL_APPROVAL_MODE_MEMBER];
                    if !approval.is_null() {
                        policy[MCP_SERVERS_KEY][name][TOOLS_MEMBER][tool]
                            [TOOL_APPROVAL_MODE_MEMBER] = mode(approval);
                    }
                }
            }
        }
    }

    /// Record the provider's eligible installations for this attempt.
    pub(crate) fn note_plugins(&mut self, plugins: Vec<InstalledServers>) {
        self.plugins = plugins;
    }

    /// The provider gives explicit switches priority over the default. Cover both undisclosed
    /// remote installs and explicit ids absent from an incomplete marketplace listing.
    fn begin_plugin_selection(&mut self) {
        self.plugin_switches = self
            .plugin_policy
            .keys()
            .map(|id| (id.clone(), json!({ENTRY_SWITCH_MEMBER:false})))
            .collect();
        self.plugin_switches.insert(
            PLUGIN_DEFAULT.to_owned(),
            json!({ENTRY_SWITCH_MEMBER:false}),
        );
    }

    fn admit_package(&mut self, id: &str, installed: &PluginServers) {
        if allows_plugin(&self.plugin_policy, id)
            && let Some(names) = installed.installed.get(id)
        {
            let switches: Map<_, _> = names
                .iter()
                .map(|name| (name.clone(), json!({ENTRY_SWITCH_MEMBER:false})))
                .collect();
            self.plugin_switches.insert(
                id.to_owned(),
                json!({ENTRY_SWITCH_MEMBER:true, MCP_SERVERS_KEY:switches}),
            );
        }
    }

    /// Establish native registration order using only packages enabled in this folder.
    pub(crate) fn select_plugins(
        &mut self,
        installed: &PluginServers,
        included: impl Fn(&str) -> bool,
        pack: Option<&SkillPack>,
    ) {
        self.begin_plugin_selection();
        if let Some(pack) = pack {
            self.admit_pack(pack);
        }
        for id in installed.installed.keys().filter(|id| included(id)) {
            self.admit_package(id, installed);
        }
    }

    fn admit_pack(&mut self, pack: &SkillPack) {
        for name in pack.plugins.keys() {
            let id = format!("{name}@{}", pack.name);
            if allows_plugin(&self.plugin_policy, &id) {
                self.plugin_switches
                    .insert(id, json!({ENTRY_SWITCH_MEMBER:true}));
            }
        }
    }

    /// A native plugin has no selectable alias. Earlier registrations retain the name
    /// even when disabled, so no second installation can safely use it.
    fn owns_native_name(&self, server: &CodexPluginServer) -> bool {
        let name = server.declaration.binding.server_name().as_str();
        !self.is_loaded(name)
            && !self.plugin_switches.iter().any(|(id, plugin)| {
                id < &server.plugin_key && plugin[MCP_SERVERS_KEY].get(name).is_some()
            })
    }

    /// The exact installation, filters and trusted defaults applied to this server.
    pub(crate) fn selected_plugin_entry(
        &self,
        server: &CodexPluginServer,
    ) -> Option<Map<String, Value>> {
        let id = &server.plugin_key;
        let name = server.declaration.binding.server_name().as_str();
        self.plugin_switches
            .get(id)?
            .get(MCP_SERVERS_KEY)?
            .get(name)?;
        if !self.owns_native_name(server) || !server.is_enabled(&self.plugin_policy) {
            return None;
        }
        let mut entry = server.compose_codex_entry();
        if let Some(plugin) = self.plugin_policy.get(id) {
            let policy = &plugin[MCP_SERVERS_KEY][name];
            let personal = self.personal_plugin_policy.get(id);
            if personal.is_some_and(|plugin| {
                is_switched_off(plugin) || is_switched_off(&plugin[MCP_SERVERS_KEY][name])
            }) {
                return None;
            }
            // A person's own setting can replace a package default. A project
            // can only narrow the result, including for a project-only plugin.
            let empty = Map::new();
            let trusted = personal
                .and_then(|plugin| plugin[MCP_SERVERS_KEY][name].as_object())
                .unwrap_or(&empty);
            let mut filters = tool_limits(trusted, Some(&entry))?;
            filters.limit_to(&tool_limits(
                policy.as_object().unwrap_or(&empty),
                Some(&entry),
            )?);
            write_limits(&mut entry, &filters);
            let default = policy
                .get(DEFAULT_TOOLS_APPROVAL_MODE_MEMBER)
                .filter(|mode| !mode.is_null())
                .or_else(|| entry.get(DEFAULT_TOOLS_APPROVAL_MODE_MEMBER))
                .filter(|mode| !mode.is_null())
                .cloned()
                .unwrap_or_else(|| json!(CODEX_TOOL_APPROVAL_MODE));
            if policy.get(DEFAULT_TOOLS_APPROVAL_MODE_MEMBER).is_some() {
                entry.insert(
                    DEFAULT_TOOLS_APPROVAL_MODE_MEMBER.to_owned(),
                    default.clone(),
                );
            }
            for (tool, settings) in policy[TOOLS_MEMBER].as_object().into_iter().flatten() {
                if let Some(mode) = settings.get(TOOL_APPROVAL_MODE_MEMBER) {
                    let tools = entry.entry(TOOLS_MEMBER).or_insert_with(|| json!({}));
                    let settings = tools
                        .as_object_mut()?
                        .entry(tool.clone())
                        .or_insert_with(|| json!({}))
                        .as_object_mut()?;
                    if mode.is_null() {
                        if settings
                            .get(TOOL_APPROVAL_MODE_MEMBER)
                            .is_none_or(Value::is_null)
                        {
                            settings.insert(TOOL_APPROVAL_MODE_MEMBER.to_owned(), default.clone());
                        }
                    } else {
                        settings.insert(TOOL_APPROVAL_MODE_MEMBER.to_owned(), mode.clone());
                    }
                }
            }
        }
        entry.insert(ENTRY_SWITCH_MEMBER.to_owned(), Value::Bool(true));
        Some(entry)
    }

    /// A native sign-in starts only the selected installation and its exact address.
    pub(crate) fn admit_sign_in(
        &mut self,
        server: &CodexPluginServer,
        installed: &PluginServers,
    ) -> bool {
        self.select_plugins(installed, |id| id == server.plugin_key.as_str(), None);
        if self.selected_plugin_entry(server).is_none() {
            return false;
        }
        let name = server.declaration.binding.server_name().as_str();
        let Some(plugin) = self.plugin_switches.get_mut(&server.plugin_key) else {
            return false;
        };
        plugin[MCP_SERVERS_KEY][name][ENTRY_SWITCH_MEMBER] = Value::Bool(true);
        true
    }

    /// Applies the session and tool switches to confirmed installations. Only a selected
    /// local program can be promoted to the sandboxed or authenticated top-level route.
    /// Fails if Codex cannot represent the selected tool permissions.
    pub(crate) async fn switch_plugins(
        &mut self,
        service: &CodexService,
        account: &ProviderAccountId,
        settings: &CodexThreadSettings,
        wrap: Option<&CodexSandboxWrap>,
        policy: &RoutingPolicy,
        servers: &mut Map<String, Value>,
    ) -> Result<(), CodexError> {
        let home = &service.home().codex_home;
        let installed = server_entries(home, &self.plugins).await;
        self.select_plugins(&installed, |_| true, Some(&settings.skill_pack));
        for selected in &settings.tool_servers {
            let McpServerBindingRef::Plugin { server_name, .. } = &selected.binding else {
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
            let Some(server) = installed
                .declarations
                .iter()
                .find(|server| server.declaration.binding == selected.binding)
            else {
                continue;
            };
            if service.dependencies().guest.is_some() && server.declaration.names_windows_program()
            {
                continue;
            }
            let Some(mut entry) = self.selected_plugin_entry(server) else {
                continue;
            };
            let Some(launch) = server.launch_policy(entry.clone()) else {
                continue;
            };
            match policy
                .permits_selection(
                    service,
                    account,
                    &settings.working_directory,
                    server,
                    &launch,
                )
                .await
            {
                Ok(true) => {}
                Ok(false) => continue,
                Err(_) => {
                    tracing::warn!("Codex could not verify a plugin's current permissions");
                    continue;
                }
            }
            if entry.contains_key(COMMAND_MEMBER) && (wrap.is_some() || policy.front_plugins) {
                if !policy.allows_plugin(server, &entry)
                    || crate::mcp::resources::needs_provider(&entry)
                {
                    continue;
                }
                self.launch_revisions
                    .insert(server_name.clone(), launch.revision);
                prepare_plugin_data(server.data_folder.as_deref()).await?;
                if let Some(wrap) = wrap {
                    entry = wrap_codex_stdio_server(wrap, &entry);
                }
                servers.insert(name.to_owned(), Value::Object(entry));
                continue;
            }
            if let Some(changes) = policy.overrides().get(server_name) {
                crate::mcp::config::tools::apply_session_overrides(&mut entry, None, changes)?;
            }
            let Some(plugin) = self.plugin_switches.get_mut(&server.plugin_key) else {
                continue;
            };
            let native = &mut plugin[MCP_SERVERS_KEY][name];
            native[ENTRY_SWITCH_MEMBER] = Value::Bool(true);
            for key in [
                ENABLED_TOOLS_MEMBER,
                DISABLED_TOOLS_MEMBER,
                DEFAULT_TOOLS_APPROVAL_MODE_MEMBER,
                TOOLS_MEMBER,
            ] {
                if let Some(value) = entry.remove(key) {
                    native[key] = value;
                }
            }
        }
        Ok(())
    }

    /// Preserve the pack's exclusions when merging the per-installation switches.
    pub(crate) fn apply_plugin_switches(&self, config: &mut Map<String, Value>) {
        if self.plugin_switches.is_empty() {
            // Copies and subscriptions need neither plugin tools nor a catalog read.
            config.insert("features.plugins".to_owned(), Value::Bool(false));
            return;
        }
        let plugins = config.entry(PLUGINS_KEY).or_insert_with(|| json!({}));
        for (id, settings) in &self.plugin_switches {
            if !is_switched_off(&plugins[id]) {
                plugins[id] = settings.clone();
            }
        }
    }
}
