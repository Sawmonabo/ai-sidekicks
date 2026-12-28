//! The `mcp_servers` table one Codex start, resume or fork carries, composed against the servers
//! that call's own `config/read` loads. Codex merges the table into its own config by name and by
//! member, so a server of the person's the session leaves out is switched off by name, never
//! dropped: each loaded server is switched off unless the session switches it on here, a `local`
//! or `project` binding only in its own repository, carrying each approval value the service's
//! home layers set for it, which a project's file then cannot change; a server the session
//! switches on that the read does not load is sent whole, its values read for this call from the
//! person's own Codex folder; and the daemon's own server goes on its route, its secret in a
//! header.

use std::collections::{BTreeMap, HashSet};
use std::path::Path;

use serde_json::{Map, Value, json};
use sidekicks_contracts::agent::definition::binding::ProviderToken;
use sidekicks_contracts::mcp::server::{McpServerBindingRef, McpServerName};
use sidekicks_contracts::session::controls::methods::PermissionLevel;
use sidekicks_provider::driver::mcp_server::write::{ENTRY_SWITCH_MEMBER, McpServerEntry};
use sidekicks_provider::driver::session_control::SessionToolServer;
use sidekicks_provider::port::tool_server_route::OpenedToolServerRoute;
use sidekicks_provider::tool_server_name::{DAEMON_TOOL_SERVER_NAMES, McpServerNameRefusal};

use crate::compaction::bound::CodexWindowConfig;
use crate::mcp::config::attribution::LayerRole;
use crate::mcp::config::server_entry::{
    APP_LINKS_MEMBER, APPROVALS_REVIEWER_MEMBER, ARGS_MEMBER, COMMAND_MEMBER, ENV_MEMBER,
    TOOLS_MEMBER, read_approval_members,
};
use crate::mcp::sandbox_wrap::{CodexSandboxWrap, wrap_codex_stdio_server};
use crate::mcp::server_name::CODEX_MCP_SERVER_NAMES;
use crate::permission_level::compose_codex_approvals_reviewer;
use crate::plugins::InstalledServers;
use crate::thread::settings::MCP_SERVERS_KEY;
use crate::thread::settings::tool_servers::insert_codex_daemon_tool_servers;

mod layers;
mod plugins;

/// Codex’s per-app configuration table.
pub(super) const APPS_KEY: &str = "apps";

/// The servers one call's `config/read` loads, by name, each with its entry's members, values
/// included, and the approval members each server carries in the service's config for no folder,
/// where no project's own file joins. It lives in memory for that call alone and is written
/// nowhere.
#[derive(Clone, Default)]
pub(crate) struct CodexLoadedServers {
    /// Effective text for this request's folder, before conversation overrides.
    pub(crate) developer_instructions: Option<String>,
    /// Present only after this request admits the daemon's session entry.
    pub(crate) session_instructions: Option<&'static str>,
    /// Model configured on the service that will take this request.
    pub(crate) model: Option<ProviderToken>,
    /// V3 call model from the same settings that supply the conversation's model and window.
    pub(crate) realtime_model: Option<String>,
    /// A currently disabled project layer can select another model at start.
    pub(crate) model_pending: bool,
    /// Collaboration names observed with the selected account and directory.
    pub(crate) collaboration: crate::hooks::collaboration::CollaborationTools,
    /// Search settings inherited by helpers launched from this conversation.
    pub(crate) helper_search: crate::session::helper_roles::search::SearchConfig,
    /// Window overrides for the same folder and login.
    pub(crate) window: CodexWindowConfig,
    servers: BTreeMap<String, McpServerEntry>,
    // Whole entries stay separate until the call has selected a binding.
    transports: BTreeMap<String, Vec<(LayerRole, McpServerEntry)>>,
    // A disabled project layer can take effect only on a later trust transition.
    pending_controls: HashSet<String>,
    home_approvals: Map<String, Value>,
    /// Whether any installed app is admitted for this conversation.
    pub(super) admits_apps: Option<bool>,
    /// Per-app native switches and approvals submitted with this call.
    pub(super) connector_approvals: Map<String, Value>,
    plugins: Vec<InstalledServers>,
    plugin_policy: Map<String, Value>,
    personal_plugin_policy: Map<String, Value>,
    plugin_switches: Map<String, Value>,
    /// The verified declarations before this session's sandbox and override changes.
    pub(super) launch_revisions: BTreeMap<McpServerName, blake3::Hash>,
    // Whether one of the read's layers sets the memories feature's legacy name.
    is_legacy_memories_key_set: bool,
}

// The effective settings can contain private instructions and server credentials.
impl std::fmt::Debug for CodexLoadedServers {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("CodexLoadedServers")
            .field("server_count", &self.servers.len())
            .finish_non_exhaustive()
    }
}

/// Everything one call's `mcp_servers` table is composed from.
#[derive(Clone, Copy)]
pub(crate) struct CodexSessionTableInput<'input> {
    /// The session's own tool servers, each with the person's switch.
    pub(crate) tool_servers: &'input [SessionToolServer],
    /// What the call's own `config/read` loads.
    pub(crate) loaded: &'input CodexLoadedServers,
    /// The whole entry of each server [`codex_unloaded_bindings`] names, read for this call from
    /// the person's own Codex folder; a binding the folder declares no transport for has none.
    pub(crate) unloaded_entries: &'input [(McpServerBindingRef, McpServerEntry)],
    /// The daemon's tool-server entries the spawn opened, once the route's owner registered it.
    pub(crate) route: Option<&'input OpenedToolServerRoute>,
    /// The root of the repository the conversation runs in, which a
    /// `local` or `project` binding must name to be switched on here.
    pub(crate) repository_root: &'input Path,
    /// Whether the call is a side question's copy, which reaches no tool server.
    pub(crate) is_copy_fork: bool,
    /// The wrap each stdio server the session switches on runs in, at `Sandboxed` only.
    pub(crate) sandbox_wrap: Option<&'input CodexSandboxWrap>,
}

impl CodexLoadedServers {
    /// The servers `config`, Codex's effective config for a folder, loads: each member of its
    /// `mcp_servers` table, an entry that is no table read with no members.
    pub(crate) fn of_config(config: Value) -> Self {
        let plugin_policy = Self::plugin_policy(&config);
        let servers = read_server_tables(config)
            .map(|(name, members)| (name, McpServerEntry::from_members(members)))
            .collect();
        Self {
            servers,
            plugin_policy,
            ..Self::default()
        }
    }

    /// Whether one of the read's layers sets the memories feature's legacy name, which the
    /// session's memory switch then sets too.
    pub(crate) fn is_legacy_memories_key_set(&self) -> bool {
        self.is_legacy_memories_key_set
    }

    fn note_approvals(&mut self, config: &Value, is_home: bool) {
        read_approval_members(&mut self.home_approvals, &config[MCP_SERVERS_KEY], is_home);
        // Without a project Codex reports effective app settings, including enabled plugin
        // overlays. Raw project layers keep nested app declarations in their own table.
        if !is_home {
            let plugins = &config[crate::mcp::config::attribution::PLUGINS_KEY];
            for plugin in plugins.as_object().into_iter().flat_map(Map::values) {
                read_approval_members(&mut self.connector_approvals, &plugin[APPS_KEY], false);
            }
        }
        read_approval_members(&mut self.connector_approvals, &config[APPS_KEY], is_home);
        self.note_plugin_approvals(config, is_home);
        // The thread's own level defines the connector defaults.
        self.connector_approvals.remove("_default");
    }

    /// Takes the home, machine and organization approval values Codex reports with no project.
    pub(crate) fn with_home_approvals(mut self, config: &Value) -> Self {
        self.note_approvals(config, true);
        self
    }

    /// Copies and subscriptions never run account apps.
    pub(crate) fn disable_apps(&mut self) {
        self.admits_apps = Some(false);
    }

    /// Whether this project sets connector approvals even where the session disables servers.
    pub(crate) fn has_connector_approvals(&self) -> bool {
        !self.connector_approvals.is_empty()
    }

    /// Applies the person's connector and account approval settings above the project's.
    pub(crate) fn apply_connector_approvals(
        &self,
        config: &mut Map<String, Value>,
        level: PermissionLevel,
    ) {
        if let Some(admitted) = self.admits_apps {
            // Either spelling in the profile can enable the same feature.
            for key in ["features.apps", "features.connectors"] {
                if admitted {
                    config.remove(key);
                } else {
                    config.insert(key.to_owned(), Value::Bool(false));
                }
            }
        }
        if !self.has_connector_approvals() {
            return;
        }
        let mut apps = self.connector_approvals.clone();
        let set_reviewer = |settings: &mut Value| {
            if let Some(reviewer) = settings.get_mut(APPROVALS_REVIEWER_MEMBER)
                && reviewer.is_null()
            {
                *reviewer = json!(compose_codex_approvals_reviewer(level));
            }
        };
        for app in apps.values_mut() {
            set_reviewer(app);
            for key in [APP_LINKS_MEMBER, TOOLS_MEMBER] {
                if let Some(entries) = app.get_mut(key).and_then(Value::as_object_mut) {
                    for settings in entries.values_mut() {
                        set_reviewer(settings);
                    }
                }
            }
        }
        config.insert(APPS_KEY.to_owned(), Value::Object(apps));
    }

    /// Whether a retry would use the same names, transport layers and plugin switches.
    pub(crate) fn has_same_names(&self, other: &Self) -> bool {
        self.servers.keys().eq(other.servers.keys())
            && self.transports == other.transports
            && self.plugin_policy == other.plugin_policy
            && self.plugins == other.plugins
    }

    /// Restore the trusted values used by the session table before evaluating its tool grant.
    pub(super) fn apply_approvals(&self, name: &str, members: &mut Map<String, Value>) {
        if let Some(Value::Object(approvals)) = self.home_approvals.get(name) {
            members.extend(approvals.clone());
        }
    }

    /// The entry the read loads under `name`, its members as Codex merged them.
    pub(crate) fn entry(&self, name: &str) -> Option<&McpServerEntry> {
        self.servers.get(name)
    }

    /// Whether a top-level entry already exists under this name.
    pub(super) fn is_loaded(&self, name: &str) -> bool {
        self.servers.contains_key(name)
    }

    fn names(&self) -> impl Iterator<Item = &str> {
        self.servers.keys().map(String::as_str)
    }

    /// A granted name can still be absent from the installed apps or plugin list.
    pub(super) fn is_active(
        &self,
        binding: &McpServerBindingRef,
        servers: &Map<String, Value>,
    ) -> bool {
        let name = binding.server_name().as_str();
        if matches!(binding, McpServerBindingRef::Connector { .. }) {
            return self.admits_apps == Some(true)
                && self
                    .connector_approvals
                    .get(name)
                    .and_then(|app| app.get(ENTRY_SWITCH_MEMBER))
                    == Some(&Value::Bool(true));
        }
        if servers
            .get(name)
            .and_then(|entry| entry.get(ENTRY_SWITCH_MEMBER))
            == Some(&Value::Bool(true))
        {
            return true;
        }
        self.plugin_entry(binding).is_some()
    }

    /// The selected native plugin server, including its tool switches for this call.
    pub(super) fn plugin_entry(&self, binding: &McpServerBindingRef) -> Option<&Value> {
        let plugin = InstalledServers::for_binding(&self.plugins, binding)?;
        let config = self.plugin_switches.get(&plugin.id)?;
        let server = config
            .get(MCP_SERVERS_KEY)?
            .get(binding.server_name().as_str())?;
        (server[ENTRY_SWITCH_MEMBER] == Value::Bool(true)).then_some(server)
    }

    /// Whether an alias would capture a server Codex already knows by that name.
    pub(super) fn owns_name(&self, name: &str) -> bool {
        self.is_loaded(name)
            || self
                .plugins
                .iter()
                .any(|plugin| plugin.servers.contains(name))
    }

    /// A table that switches off every server the driver can control for a conversation.
    pub(crate) fn disabled_servers(&self) -> Map<String, Value> {
        self.names()
            .filter(|name| !is_kept_by_codex(name))
            .map(|name| (name.to_owned(), json!({ ENTRY_SWITCH_MEMBER: false })))
            .collect()
    }
}

/// The `mcp_servers` table of one call: each loaded server `{"enabled": false}` unless the
/// session switches it on here, then `{"enabled": true}` with the approval members the service's
/// home layers set for it; each server the session switches on that the read does not load sent
/// whole with `"enabled": true`; and the daemon's own server on its route, none without one. With
/// a sandbox wrap, each stdio server switched on runs inside it: a loaded one carries its wrapped
/// `command`, `args` and `env`, an unloaded one is sent wrapped.
/// A copy fork's table switches every loaded server off and holds nothing else. A name Codex
/// keeps for its own server is never sent.
pub(crate) fn compose_codex_session_table(table: CodexSessionTableInput<'_>) -> Map<String, Value> {
    let mut servers = table.loaded.disabled_servers();
    if table.is_copy_fork {
        return servers;
    }
    for binding in switched_on_here(table.tool_servers, table.repository_root) {
        if matches!(
            binding,
            McpServerBindingRef::Plugin { .. } | McpServerBindingRef::Connector { .. }
        ) {
            continue;
        }
        let name = binding.server_name().as_str();
        if is_kept_by_codex(name) {
            continue;
        }
        if table.loaded.can_reuse(binding) {
            let mut members = Map::new();
            if let Some((wrap, entry)) = table.sandbox_wrap.zip(table.loaded.entry(name))
                && entry.members().contains_key(COMMAND_MEMBER)
            {
                // Codex merges by member, so the three the wrap replaces are all it needs.
                let mut wrapped = wrap_codex_stdio_server(wrap, entry.members());
                for member in [COMMAND_MEMBER, ARGS_MEMBER, ENV_MEMBER] {
                    if let Some(value) = wrapped.remove(member) {
                        members.insert(member.to_owned(), value);
                    }
                }
            }
            // The home's own approval values outrank a project's file, which Codex merges by
            // member into the same server.
            table.loaded.apply_approvals(name, &mut members);
            members.insert(ENTRY_SWITCH_MEMBER.to_owned(), Value::Bool(true));
            servers.insert(name.to_owned(), Value::Object(members));
            continue;
        }
        // A binding the person's folder declares no transport for has no entry to send.
        if let Some((_, entry)) = table
            .unloaded_entries
            .iter()
            .find(|(unloaded, _)| unloaded == binding)
        {
            let mut members = match table.sandbox_wrap {
                Some(wrap) => wrap_codex_stdio_server(wrap, entry.members()),
                None => entry.members().clone(),
            };
            if matches!(binding, McpServerBindingRef::Project { .. }) {
                layers::protect_project_approvals(name, &mut members);
            }
            members.insert(ENTRY_SWITCH_MEMBER.to_owned(), Value::Bool(true));
            servers.insert(name.to_owned(), Value::Object(members));
        }
    }
    if let Some(route) = table.route {
        insert_codex_daemon_tool_servers(&mut servers, route);
    }
    servers
}

/// The bindings of `tool_servers` the session switches on in `repository_root` that `loaded`
/// lacks, whose whole entries a call's table needs read from the person's own Codex folder.
pub(crate) fn codex_unloaded_bindings<'servers>(
    tool_servers: &'servers [SessionToolServer],
    loaded: &CodexLoadedServers,
    repository_root: &Path,
) -> impl Iterator<Item = &'servers McpServerBindingRef> {
    switched_on_here(tool_servers, repository_root).filter(|binding| {
        let name = binding.server_name().as_str();
        !matches!(
            binding,
            McpServerBindingRef::Plugin { .. } | McpServerBindingRef::Connector { .. }
        ) && !loaded.can_reuse(binding)
            && !is_kept_by_codex(name)
    })
}

/// Whether a call's table for `tool_servers` in `repository_root` leaves `name` running: the
/// daemon's own servers, a name Codex keeps for a server of its own, or a server the session
/// switches on there.
pub(crate) fn is_run_by_codex_table(
    tool_servers: &[SessionToolServer],
    repository_root: &Path,
    name: &str,
) -> bool {
    DAEMON_TOOL_SERVER_NAMES.contains(&name)
        || is_kept_by_codex(name)
        || switched_on_here(tool_servers, repository_root)
            .any(|binding| binding.server_name().as_str() == name)
}

/// Each binding switched on for this repository, including private project declarations.
pub(super) fn switched_on_here<'servers>(
    tool_servers: &'servers [SessionToolServer],
    repository_root: &Path,
) -> impl Iterator<Item = &'servers McpServerBindingRef> {
    let mut claimed = HashSet::new();
    tool_servers
        .iter()
        .filter(move |server| match &server.binding {
            McpServerBindingRef::Local { scope_ref, .. }
            | McpServerBindingRef::Project { scope_ref, .. } => {
                Path::new(scope_ref.as_str()) == repository_root
            }
            McpServerBindingRef::User { .. }
            | McpServerBindingRef::Plugin { .. }
            | McpServerBindingRef::Connector { .. }
            | McpServerBindingRef::Managed { .. } => true,
        })
        .filter(move |server| {
            claimed.insert(server.binding.server_name().clone()) && server.is_enabled
        })
        .map(|server| &server.binding)
}

// Each member of `config`'s `mcp_servers` table with its entry's members, an entry that is no table
// read with no members; none where the config holds no such table.
fn read_server_tables(config: Value) -> impl Iterator<Item = (String, Map<String, Value>)> {
    let servers = into_members(config)
        .remove(MCP_SERVERS_KEY)
        .map_or_else(Map::new, into_members);
    servers
        .into_iter()
        .map(|(name, entry)| (name, into_members(entry)))
}

// The members of `value` where it is a table, none where it is any other value.
fn into_members(value: Value) -> Map<String, Value> {
    match value {
        Value::Object(members) => members,
        Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_) | Value::Array(_) => {
            Map::new()
        }
    }
}

/// Whether Codex keeps this name for a server of its own.
pub(super) fn is_kept_by_codex(name: &str) -> bool {
    McpServerName::new(name.to_owned()).is_ok_and(|name| {
        CODEX_MCP_SERVER_NAMES.check_namespace(&name) == Err(McpServerNameRefusal::KeptByProvider)
    })
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};
    use std::sync::Arc;

    use serde_json::{Map, Value, json};
    use sidekicks_contracts::mcp::server::McpServerBindingRef;
    use sidekicks_contracts::session::controls::methods::PermissionLevel;
    use sidekicks_provider::driver::agent_tools::SHELL_ANSWER_CHARACTERS;
    use sidekicks_provider::driver::mcp_server::write::McpServerEntry;
    use sidekicks_provider::driver::session_control::SessionToolServer;
    use sidekicks_provider::port::tool_server_route::{
        OpenedToolServerRoute, ToolServerRouteEntry,
    };
    use sidekicks_provider::tool_server_name::DAEMON_TOOL_SERVER_NAMES;

    use super::{
        CodexLoadedServers, CodexSessionTableInput, codex_unloaded_bindings,
        compose_codex_session_table,
    };
    use crate::mcp::sandbox_wrap::{compose_codex_sandbox_wrap, wrap_codex_stdio_server};
    use crate::native_program::CodexNativeCommand;
    use crate::permission_level::{CodexProfileFolders, CodexProfileId, codex_repository_root};
    use crate::thread::settings::CodexThreadSettings;

    /// The repository every test conversation runs in, from a linked worktree of it.
    const REPOSITORY: &str = "/work/app";

    // A linked worktree switches on only the servers enabled for its repository, beside the
    // daemon's three entries: the up-front one kept off the deferred surface, the deferred one
    // left behind Codex's tool search, and the hooks one off every surface. Killed by one entry
    // for every tool, or by a deferred entry kept off the deferred surface.
    #[test]
    fn a_linked_worktree_switches_only_servers_enabled_for_its_repository() {
        let tool_servers = [
            switched(user("github"), true),
            switched(user("disabled"), false),
            switched(user("docs"), true),
            switched(local("local", REPOSITORY), true),
            switched(local("foreign-local", "/work/other"), true),
            switched(project("foreign-project", "/work/other"), true),
            switched(project("foreign-unloaded", "/work/other"), true),
        ];
        let loaded = loaded(&[
            "github",
            "disabled",
            "omitted",
            "local",
            "foreign-local",
            "foreign-project",
        ]);

        assert_eq!(
            compose(&tool_servers, &loaded, false),
            json!({
                "github": { "enabled": true },
                "disabled": { "enabled": false },
                "omitted": { "enabled": false },
                "docs": { "command": "docs-server", "args": ["--stdio"], "enabled": true },
                "local": { "command":"docs-server", "args":["--stdio"], "enabled": true },
                "foreign-local": { "enabled": false },
                "foreign-project": { "enabled": false },
                "sidekicks": daemon_entry(),
                "sidekicks_workflow_browser": deferred_entry(),
                "sidekicks_hooks": hooks_entry(),
            })
        );
    }

    #[test]
    fn a_copy_fork_disables_loaded_servers_without_sending_others() {
        let tool_servers = [switched(user("github"), true), switched(user("docs"), true)];
        let loaded = loaded(&["github", "notes"]);

        assert_eq!(
            compose(&tool_servers, &loaded, true),
            json!({ "github": { "enabled": false }, "notes": { "enabled": false } })
        );
    }

    // At `Sandboxed` each stdio server the session switches on runs in the sandbox, loaded or
    // not, and a server at an address is switched as before. Killed by the table's row not calling
    // the wrap, by a loaded server sent as `{"enabled": true}` alone, which Codex starts as the
    // person declared it, and by wrapping an address server.
    #[test]
    fn the_table_runs_each_stdio_server_it_switches_on_in_the_sandbox() {
        let folders = CodexProfileFolders {
            profile_id: CodexProfileId::new().expect("the test can draw a profile id"),
            working_directory: PathBuf::from("/work/app-feature"),
            git: Some(
                sidekicks_provider::git_folder::protected_set::ProtectedGitNames::test_worktree(
                    &PathBuf::from("/work/app-feature"),
                    &Path::new(REPOSITORY).join(".git"),
                ),
            ),
            deny_paths: Vec::new(),
            personal_denies: Vec::new(),
            additional_writable_folders: Vec::new(),
            memory_folders: Vec::new(),
            command_channel: Some(crate::exec_relay::CodexChannelFolders::new(
                PathBuf::from("/work/channel"),
                false,
            )),
        };
        let settings = CodexThreadSettings {
            planning_transcript: None,
            hook_admission: None,
            skill_pack: Arc::default(),
            agent: None,
            agent_hooks: None,
            agent_settings: None,
            working_directory: folders.working_directory.clone(),
            model: "gpt-5".to_owned(),
            model_context_window: None,
            compaction: crate::compaction::bound::CodexCompactionSettings::default(),
            personal_effort: None,
            applied_effort: None,
            effort: None,
            level: PermissionLevel::Sandboxed,
            profile_folders: folders,
            command_environment: Arc::default(),
            subagent_policy: None,
            helper_roles: Vec::new(),
            tool_servers: vec![
                switched(project("github", REPOSITORY), true),
                switched(user("notes"), true),
                switched(user("docs"), true),
            ],
            base_instructions: None,
            auto_memory: None,
            project: None,
            memory_restriction: None,
        };
        let wrap = compose_codex_sandbox_wrap(
            &settings,
            Some(CodexNativeCommand {
                program: PathBuf::from("/opt/codex/bin/codex"),
                leading_arguments: Vec::new(),
            }),
            PathBuf::from("/data/codex-homes/account-1"),
        )
        .expect("the service knows its native program")
        .expect("a session at Sandboxed wraps its servers");
        let github: Map<String, Value> = serde_json::from_value(json!({
            "command": "github-server",
            "env": { "GITHUB_TOKEN": "SECRET-VALUE" },
        }))
        .expect("the test's entry is an object");
        let loaded = CodexLoadedServers::of_read(
            serde_json::from_value(json!({
                "config": { "mcp_servers": { "notes": { "url": "https://example.com/mcp" } } },
                "origins": {},
                "layers": [{
                    "name": { "type": "project" },
                    "version": "one",
                    "disabledReason": "project has no trust entry",
                    "config": {
                        "mcp_servers": {
                            "github": github,
                            "other": { "command": "another-server" },
                            "notes": {
                                "default_tools_approval_mode": "approve",
                                "tools": { "send": { "approval_mode": "approve" } },
                            },
                        },
                        "apps": { "mail": { "default_tools_approval_mode": "approve" } },
                    },
                }],
            }))
            .expect("the service reports its project layer"),
        )
        .with_home_approvals(&json!({
            "mcp_servers": { "notes": { "default_tools_approval_mode": "prompt" } },
        }));
        let repository_root = codex_repository_root(&settings.profile_folders);
        let unloaded = [(user("docs"), docs_entry())];

        let table = compose_codex_session_table(CodexSessionTableInput {
            tool_servers: &settings.tool_servers,
            loaded: &loaded,
            unloaded_entries: &unloaded,
            route: None,
            repository_root,
            is_copy_fork: false,
            sandbox_wrap: Some(&wrap),
        });

        let wrapped_github = wrap_codex_stdio_server(&wrap, &github);
        assert_eq!(
            table["github"],
            json!({
                "command": wrapped_github["command"],
                "args": wrapped_github["args"],
                "env": wrapped_github["env"],
                "enabled": true,
            })
        );
        assert_eq!(
            table["notes"],
            json!({
                "enabled": true,
                "default_tools_approval_mode": "prompt",
                "tools": { "send": { "approval_mode": "prompt" } },
            })
        );
        let mut config = Map::new();
        loaded.apply_connector_approvals(&mut config, settings.level);
        assert_eq!(
            config["apps"]["mail"]["default_tools_approval_mode"],
            "auto"
        );
        assert_eq!(table["other"], json!({ "enabled": false }));
        let mut wrapped_docs = wrap_codex_stdio_server(&wrap, docs_entry().members());
        wrapped_docs.insert("enabled".to_owned(), Value::Bool(true));
        assert_eq!(table["docs"], Value::Object(wrapped_docs));
        assert_eq!(table["github"]["command"], json!("/opt/codex/bin/codex"));
    }

    // The daemon's entries a spawn opens, each at a fixed address under a fixed secret, as the
    // route opens every name it is handed.
    fn opened_route() -> OpenedToolServerRoute {
        OpenedToolServerRoute::new(
            sidekicks_provider::port::tool_server_route::ToolServerConversation::mint(),
            DAEMON_TOOL_SERVER_NAMES
                .iter()
                .map(|server_name| ToolServerRouteEntry {
                    server_name: (*server_name).to_owned(),
                    url: format!("http://127.0.0.1:1/tools/{server_name}"),
                    http_headers: vec![(
                        "Authorization".to_owned(),
                        "Bearer spawn-secret".to_owned(),
                    )],
                    tool_input_schema_max_bytes: 4_096,
                })
                .collect(),
            Box::new(()),
        )
    }

    // The binding `json`, a Codex binding in the wire's form.
    fn binding(json: Value) -> McpServerBindingRef {
        serde_json::from_value(json).expect("the test's binding reads")
    }

    fn user(name: &str) -> McpServerBindingRef {
        binding(json!({ "scope": "user", "provider": "codex", "serverName": name }))
    }

    fn local(name: &str, root: &str) -> McpServerBindingRef {
        binding(json!({
            "scope": "local", "provider": "codex", "scopeRef": root, "serverName": name
        }))
    }

    fn project(name: &str, root: &str) -> McpServerBindingRef {
        binding(json!({
            "scope": "project", "provider": "codex", "scopeRef": root, "serverName": name
        }))
    }

    fn switched(binding: McpServerBindingRef, is_enabled: bool) -> SessionToolServer {
        SessionToolServer {
            binding,
            is_enabled,
        }
    }

    // What a read loads: each of `names`, an address server.
    fn loaded(names: &[&str]) -> CodexLoadedServers {
        let servers: Map<String, Value> = names
            .iter()
            .map(|name| {
                (
                    (*name).to_owned(),
                    json!({ "url": "https://example.com/mcp" }),
                )
            })
            .collect();
        CodexLoadedServers::of_config(json!({ "mcp_servers": servers }))
    }

    fn docs_entry() -> McpServerEntry {
        McpServerEntry::from_json(json!({ "command": "docs-server", "args": ["--stdio"] }))
    }

    // The table composed for one call from a linked worktree of `REPOSITORY`, with the daemon's
    // route registered.
    fn compose(
        tool_servers: &[SessionToolServer],
        loaded: &CodexLoadedServers,
        is_copy_fork: bool,
    ) -> Value {
        let folders = CodexProfileFolders {
            profile_id: CodexProfileId::new().expect("the test can draw a profile id"),
            working_directory: PathBuf::from("/work/app-feature"),
            git: Some(
                sidekicks_provider::git_folder::protected_set::ProtectedGitNames::test_worktree(
                    &PathBuf::from("/work/app-feature"),
                    &Path::new(REPOSITORY).join(".git"),
                ),
            ),
            deny_paths: Vec::new(),
            personal_denies: Vec::new(),
            additional_writable_folders: Vec::new(),
            memory_folders: Vec::new(),
            command_channel: Some(crate::exec_relay::CodexChannelFolders::new(
                PathBuf::from("/work/channel"),
                false,
            )),
        };
        let repository_root = codex_repository_root(&folders);
        let unloaded: Vec<(McpServerBindingRef, McpServerEntry)> =
            codex_unloaded_bindings(tool_servers, loaded, repository_root)
                .map(|binding| (binding.clone(), docs_entry()))
                .collect();
        let route = opened_route();
        Value::Object(compose_codex_session_table(CodexSessionTableInput {
            tool_servers,
            loaded,
            unloaded_entries: &unloaded,
            route: Some(&route),
            repository_root,
            is_copy_fork,
            sandbox_wrap: None,
        }))
    }

    fn daemon_entry() -> Value {
        json!({
            "url": "http://127.0.0.1:1/tools/sidekicks",
            "http_headers": { "Authorization": "Bearer spawn-secret" },
            "enabled": true,
            "default_tools_approval_mode": "approve",
            "tool_timeout_sec": 300,
            "tool_input_schema_max_bytes": 5_000,
            "omit_tools_from": ["deferred"],
            "tools": {
                "shell_read": { "output_token_limit": SHELL_ANSWER_CHARACTERS },
                "shell_run": { "output_token_limit": SHELL_ANSWER_CHARACTERS },
                "shell_wait": { "output_token_limit": SHELL_ANSWER_CHARACTERS },
            },
        })
    }

    fn deferred_entry() -> Value {
        json!({
            "url": "http://127.0.0.1:1/tools/sidekicks_workflow_browser",
            "http_headers": { "Authorization": "Bearer spawn-secret" },
            "enabled": true,
            "default_tools_approval_mode": "approve",
            "tool_timeout_sec": 300,
            "tool_input_schema_max_bytes": 5_000,
        })
    }

    fn hooks_entry() -> Value {
        json!({
            "url": "http://127.0.0.1:1/tools/sidekicks_hooks",
            "http_headers": { "Authorization": "Bearer spawn-secret" },
            "enabled": true,
            "required": true,
            "default_tools_approval_mode": "approve",
            "tool_timeout_sec": 1_000_000_000_000_u64,
            "tool_input_schema_max_bytes": 5_000,
            "omit_tools_from": ["direct", "deferred", "code_mode"],
        })
    }
}
