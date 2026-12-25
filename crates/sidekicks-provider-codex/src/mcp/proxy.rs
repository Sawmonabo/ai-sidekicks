//! A conversation's route to external tool servers. A loaded declaration is disabled before
//! installing an address under a different key because Codex merges every transport member.
//! This keeps the route secret out of the original entry and the server credentials off the route.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, Weak};

use futures::future::BoxFuture;
use serde::Deserialize;
use serde_json::{Map, Value, json};
use sidekicks_contracts::mcp::server::{McpServerBindingRef, McpServerName, McpToolName};
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::provider::driver::runtime_binding::RuntimeBindingId;
use sidekicks_provider::driver::mcp_server::read::{McpConfiguredServer, McpPluginLaunch};
use sidekicks_provider::driver::mcp_server::resources::McpServerReach;
use sidekicks_provider::driver::mcp_server::status::{
    McpBindingLifetime, McpServerRoute, McpServerStatusEmission, McpServerStatusProducer,
    McpServerStatusSink, McpToolAnnotations, McpToolOverrides, McpToolSettings,
};
use sidekicks_provider::driver::mcp_server::write::ENTRY_SWITCH_MEMBER;
use sidekicks_provider::driver::session_control::SessionToolServer;
use sidekicks_provider::mcp::tool_name::TOOL_SERVER_TOOL_PREFIX;
use sidekicks_provider::port::tool_server_route::FrontedServer;
use sidekicks_provider::tool_server_name::DAEMON_TOOL_SERVER_NAMES;
use sidekicks_std::mutex_lock::lock;

use super::config::server_entry::{
    COMMAND_MEMBER, DEFAULT_TOOLS_APPROVAL_MODE_MEMBER, DISABLED_TOOLS_MEMBER,
    ENABLED_TOOLS_MEMBER, HTTP_HEADERS_MEMBER, OMIT_TOOLS_FROM_MEMBER, REQUIRED_MEMBER,
    STARTUP_TIMEOUT_MS_MEMBER, STARTUP_TIMEOUT_SEC_MEMBER, TOOL_INPUT_SCHEMA_MAX_BYTES_MEMBER,
    TOOL_TIMEOUT_SEC_MEMBER, TOOLS_MEMBER, URL_MEMBER,
};
use super::inspection::{ListedServer, Listing};
use super::resources::{PluginOwner, confirm_plugin, effective_reach};
use super::sandbox_wrap::CodexSandboxWrap;
use super::session_table::{CodexLoadedServers, is_kept_by_codex, switched_on_here};
use crate::permission_level::codex_repository_root;
use crate::service::supervisor::CodexService;
use crate::session::errors::CodexError;
use crate::thread::settings::CodexThreadSettings;
use crate::thread::settings::hook_rows::{CodexHookRow, ToolHookRoute};
use crate::thread::settings::tool_servers::{CodexDaemonToolServers, changed_route};

mod declarations;

pub(super) use declarations::current_route;

type ToolHintsByServer = HashMap<McpServerName, Vec<(McpToolName, McpToolAnnotations)>>;

// Resource and hook calls must use the same alias when the original name is occupied.
fn wire_name(names: &HashMap<String, McpServerName>, declared: &McpServerName) -> String {
    names
        .iter()
        .find_map(|(name, original)| (original == declared).then(|| name.clone()))
        .unwrap_or_else(|| declared.as_str().to_owned())
}

// The exact installation and working directory under which this route was granted.
#[derive(Clone)]
struct RouteSource {
    service: Weak<CodexService>,
    account: ProviderAccountId,
    folder: PathBuf,
}

impl RouteSource {
    // A loaded conversation keeps its old address. Only an identical effective
    // grant may answer there. Include the resolved credentials and inherited
    // variables that the declaration itself names only by reference.
    fn receipt(
        &self,
        settings: &CodexThreadSettings,
        revision: &blake3::Hash,
        mut entry: Map<String, Value>,
        reach: &McpServerReach,
        sandbox: Option<&CodexSandboxWrap>,
        wire: &str,
    ) -> Result<blake3::Hash, CodexError> {
        let service = self.service.upgrade().ok_or_else(changed_route)?;
        if let Some(wrap) = sandbox
            && matches!(reach, McpServerReach::Stdio { .. })
        {
            entry = wrap.grant_entry(entry).ok_or_else(changed_route)?;
        }
        let (place, resolved) = match reach {
            McpServerReach::Stdio {
                distribution,
                process_environment,
                ..
            } => (distribution, process_environment),
            McpServerReach::Address {
                distribution,
                headers,
                ..
            } => (distribution, headers),
        };
        let mut hash = blake3::Hasher::new();
        hash.update(revision.as_bytes());
        hash.update(super::config::entry_revision(Value::Object(entry)).as_bytes());
        serde_json::to_writer(
            &mut hash,
            &(
                &self.account,
                wire,
                place,
                service.home().codex_home.as_os_str().as_encoded_bytes(),
                self.folder.as_os_str().as_encoded_bytes(),
                codex_repository_root(&settings.profile_folders)
                    .as_os_str()
                    .as_encoded_bytes(),
                settings.agent.as_ref().map(|agent| agent.agent_id),
                settings
                    .agent_settings
                    .as_ref()
                    .and_then(|agent| agent.tool_allowlist.as_ref()),
                settings.level,
                resolved,
            ),
        )
        .expect("server grant fields serialize");
        Ok(hash.finalize())
    }
}

/// Names are local to one spawn, even when a fork and its source are live together.
#[derive(Default)]
pub(crate) struct CodexProxy {
    names: Mutex<HashMap<String, McpServerName>>,
    status: Mutex<Option<McpServerStatusProducer>>,
    source: OnceLock<RouteSource>,
    generation: Arc<()>,
    /// Tool annotations for approval requests on this conversation.
    pub(super) listed: Mutex<ToolHintsByServer>,
    /// Enabled declarations keyed by their original name.
    pub(crate) bindings: Mutex<HashMap<McpServerName, McpServerBindingRef>>,
    /// The current leg’s settings and the lifetime of each enabled binding.
    pub(super) tool_settings: Mutex<McpToolSettings>,
    /// Reconnects waiting for a new conversation.
    pub(super) reconnecting: Mutex<HashSet<McpServerName>>,
    /// Open items and the hook names observed for this configuration only.
    pub(super) identities: Mutex<super::identity::ToolIdentities>,
}

impl CodexProxy {
    /// Binds reports from the daemon's connection to this spawn's status leg.
    pub(crate) fn new(status: Option<McpServerStatusProducer>) -> Self {
        Self {
            status: Mutex::new(status),
            ..Self::default()
        }
    }

    /// Capture the executing service before exposing its routes. A helper reopening
    /// an existing route must not substitute another account, service or working folder.
    pub(crate) fn bind_source(
        &self,
        service: &Arc<CodexService>,
        account: &ProviderAccountId,
        folder: &Path,
    ) -> Result<(), CodexError> {
        let source = self.source.get_or_init(|| RouteSource {
            service: Arc::downgrade(service),
            account: account.clone(),
            folder: folder.to_owned(),
        });
        if source.service.as_ptr() != Arc::as_ptr(service)
            || &source.account != account
            || source.folder != folder
        {
            return Err(changed_route());
        }
        Ok(())
    }

    /// A new table replaces this grant even when a fork reuses the status producer.
    pub(crate) fn generation(&self) -> McpBindingLifetime {
        McpBindingLifetime::new(&self.generation)
    }

    /// The switch takes effect once the current turn settles, before a replacement starts.
    pub(crate) fn withdraw_disabled(&self, servers: &[SessionToolServer]) {
        let mut bindings = lock(&self.bindings);
        bindings.retain(|_, binding| {
            servers
                .iter()
                .any(|server| server.is_enabled && server.binding == *binding)
        });
    }

    /// Only an active declaration in this conversation can authorize another call.
    pub(crate) fn admits(&self, binding: &McpServerBindingRef) -> bool {
        let sink = lock(&self.status).clone();
        sink.is_some_and(|sink| sink.permits_binding(binding))
            && lock(&self.bindings).get(binding.server_name()) == Some(binding)
            && self.source.get().is_none_or(|source| {
                source
                    .service
                    .upgrade()
                    .is_some_and(|service| service.serves_account(&source.account))
            })
    }

    /// A fork can acquire a new binding only once Codex has answered its start.
    pub(crate) fn set_status(&self, status: Option<McpServerStatusProducer>) {
        *lock(&self.status) = status;
    }

    /// Bind a fork to its destination account, even if the source conversation was opened
    /// before that account was registered.
    pub(crate) async fn session_servers(
        &self,
        account: &ProviderAccountId,
        saved: &mut Vec<SessionToolServer>,
    ) -> Result<Vec<McpConfiguredServer>, CodexError> {
        let sink = lock(&self.status).clone();
        let Some(sink) = sink else {
            return Ok(Vec::new());
        };
        let grants = sink
            .configured_servers(account.clone(), Some(std::mem::take(saved)))
            .await
            .map_err(|detail| CodexError::Transport {
                detail,
                cause: None,
            })?;
        saved.extend(grants.iter().map(|server| SessionToolServer {
            binding: server.binding.clone(),
            is_enabled: server.is_enabled,
        }));
        Ok(grants)
    }

    /// Discard the entire previous account's grant, including expanded commands.
    pub(crate) fn leave_account(&self) {
        let mut bindings = lock(&self.bindings);
        bindings.clear();
        self.retain_tool_settings(&bindings);
        lock(&self.listed).clear();
        *lock(&self.identities) = Default::default();
        drop(bindings);
        self.report_bindings();
    }

    fn retain_tool_settings(&self, bindings: &HashMap<McpServerName, McpServerBindingRef>) {
        let mut settings = lock(&self.tool_settings);
        settings
            .overrides
            .retain(|name, _| bindings.contains_key(name));
        settings
            .lifetimes
            .retain(|name, _| bindings.contains_key(name));
    }

    /// Publish the bindings only once Codex has accepted this conversation.
    pub(crate) fn report_bindings(&self) {
        let sink = lock(&self.status).clone();
        if let Some(sink) = sink {
            sink.replace_reported_bindings(lock(&self.bindings).clone());
        }
    }

    /// The key a resource request uses on this conversation.
    pub(crate) fn wire_name(&self, declared: &McpServerName) -> String {
        wire_name(&lock(&self.names), declared)
    }

    /// Restores the configured name on one typed provider field without changing any tool data.
    pub(crate) fn restore_server(&self, members: &mut Map<String, Value>, key: &str) {
        if let Some(Value::String(name)) = members.get_mut(key)
            && let Some(original) = lock(&self.names).get(name)
        {
            *name = original.as_str().to_owned();
        }
    }

    /// Restores only the structured tool name of a hook. The hook's arguments stay untouched.
    pub(crate) fn restore_hook(&self, arguments: &mut Map<String, Value>) {
        if let Some(Value::String(tool)) = arguments.get_mut("tool_name") {
            let names = lock(&self.names);
            for (alias, original) in names.iter() {
                // The normal prefixed alias already reads as the declared namespace.
                if alias.strip_prefix(TOOL_SERVER_TOOL_PREFIX) == Some(original.as_str()) {
                    continue;
                }
                if let Some(suffix) = tool
                    .strip_prefix(alias)
                    .and_then(|tail| tail.strip_prefix("__"))
                {
                    *tool = crate::written_names::qualify_codex_tool_names(&[(
                        original.as_str(),
                        suffix,
                    )])
                    .pop()
                    .expect("one tool has one qualified name");
                    break;
                }
            }
        }
        self.restore_server(arguments, "mcp_server_name");
    }

    /// Drops the disabled original's row and puts the proxy's row under the original name.
    pub(crate) fn restore_status(&self, emission: &mut McpServerStatusEmission) -> bool {
        let names = lock(&self.names);
        if let Some(original) = names.get(emission.server_name.as_str()) {
            emission.server_name = original.clone();
            true
        } else {
            !names.values().any(|name| name == &emission.server_name)
        }
    }
}

impl McpServerStatusSink for CodexProxy {
    fn binding_id(&self) -> Option<RuntimeBindingId> {
        lock(&self.status).as_ref()?.binding_id()
    }

    fn project_root(&self) -> Option<sidekicks_contracts::place::PlacedPath> {
        lock(&self.status).as_ref()?.project_root()
    }

    fn permits_binding(&self, binding: &McpServerBindingRef) -> bool {
        self.admits(binding)
    }

    fn server_route(
        &self,
        binding: McpServerBindingRef,
    ) -> BoxFuture<'static, Result<Option<McpServerRoute>, String>> {
        let source = self.source.get().cloned();
        let sink = lock(&self.status).clone();
        Box::pin(async move {
            let Some((source, sink)) = source.zip(sink) else {
                return Ok(None);
            };
            let Some(service) = source.service.upgrade() else {
                return Ok(None);
            };
            if !service.serves_account(&source.account) || !sink.permits_binding(&binding) {
                return Ok(None);
            }
            let registration = sink.binding_id();
            let unavailable = |_| "Codex could not verify the current server settings.".to_owned();
            let connection = service.connection().map_err(unavailable)?;
            // The launch refused every new alias under a requirements allowlist.
            // Recheck that same boundary before another daemon operation.
            let can_front = Listing::permits_routes(&service, &source.folder)
                .await
                .map_err(unavailable)?;
            // This table has already excluded Windows commands in a guest.
            // Read its own switches, not the previous table's launch failures:
            // a corrected program can initialize before acceptance of a fork.
            let current = current_route(
                &service,
                &source.folder,
                sink.project_root(),
                &binding,
                async {
                    Ok(sink
                        .configured_servers(source.account.clone(), None)
                        .await?
                        .into_iter()
                        .find(|server| server.binding == binding))
                },
            )
            .await
            .map_err(unavailable)?;
            if !service.serves_account(&source.account)
                || !service
                    .connection()
                    .is_ok_and(|dial| Arc::ptr_eq(&dial, &connection))
                || sink.binding_id() != registration
                || !sink.permits_binding(&binding)
            {
                return Ok(None);
            }
            Ok(if can_front {
                current
            } else {
                current.map(|_| McpServerRoute::Native)
            })
        })
    }

    fn read_tool_overrides(
        &self,
        bindings: HashMap<McpServerName, McpServerBindingRef>,
    ) -> BoxFuture<'static, Result<McpToolSettings, String>> {
        match lock(&self.status).as_ref() {
            Some(sink) => sink.read_tool_overrides(bindings),
            None => Box::pin(std::future::ready(Err(
                "The tool server leg ended.".to_owned()
            ))),
        }
    }

    fn report_status(&self, emission: McpServerStatusEmission) {
        self.remember_tools(&emission);
        let status = lock(&self.status).clone();
        if let Some(status) = status {
            status.report_status(emission);
        }
    }
    fn end_leg(&self) {
        let status = lock(&self.status).take();
        if let Some(status) = status {
            status.end_leg();
        }
    }
}

/// Identity requirements leave the original transport with Codex for its own check.
#[derive(Default)]
pub(crate) struct RoutingPolicy {
    /// Whether a stdio plugin declaration can be installed on the route.
    pub(super) front_plugins: bool,
    front_config: bool,
    principal: Option<McpServerStatusProducer>,
    grants: HashMap<McpServerName, McpConfiguredServer>,
    // Private, single-attempt evidence for a program leaving Codex's native plugin route.
    listed: Vec<ListedServer>,
    refused: HashSet<String>,
    selected: HashMap<McpServerName, McpServerBindingRef>,
    tools: McpToolSettings,
}

impl RoutingPolicy {
    /// Ask the same provider, on this home and in this folder, whether it admits a new
    /// route name. Codex checks the service entries at their actual addresses without headers.
    pub(crate) async fn read(
        service: &CodexService,
        folder: &std::path::Path,
        enabled: bool,
        servers: &mut Map<String, Value>,
    ) -> Result<Self, CodexError> {
        let routes = servers
            .iter()
            .filter(|(name, _)| DAEMON_TOOL_SERVER_NAMES.contains(&name.as_str()))
            .filter_map(|(name, server)| {
                Some((name.clone(), json!({URL_MEMBER:server.get(URL_MEMBER)?})))
            })
            .collect();
        let list = Listing::read(service, Some(folder), routes).await?;
        let refused: HashSet<_> = list
            .servers
            .iter()
            .filter(|row| row.requirement().is_some())
            .map(|row| row.name.clone())
            .collect();
        servers.retain(|name, _| {
            !DAEMON_TOOL_SERVER_NAMES.contains(&name.as_str()) || !refused.contains(name)
        });
        let front_config = enabled && list.refusal.is_none();
        Ok(Self {
            front_plugins: front_config,
            front_config,
            listed: list.servers,
            refused,
            ..Self::default()
        })
    }

    /// Read only settings for the exact binding in the session. Two projects can select
    /// different servers with the same name and unrelated permissions.
    pub(crate) async fn read_settings(
        &mut self,
        opened: Option<&CodexDaemonToolServers>,
        settings: &CodexThreadSettings,
        grants: Vec<McpConfiguredServer>,
    ) -> Result<(), CodexError> {
        let bindings: HashMap<_, _> = switched_on_here(
            &settings.tool_servers,
            codex_repository_root(&settings.profile_folders),
        )
        .map(|binding| (binding.server_name().clone(), binding.clone()))
        .collect();
        self.principal =
            opened.and_then(|opened| lock(&opened.callback_tools.proxy.status).clone());
        let tools = if let Some(sink) = &self.principal
            && !bindings.is_empty()
        {
            sink.read_tool_overrides(bindings.clone())
                .await
                .map_err(|detail| CodexError::Transport {
                    detail,
                    cause: None,
                })?
        } else {
            McpToolSettings::default()
        };
        self.grants = grants
            .into_iter()
            .filter(|server| server.is_enabled)
            .map(|server| (server.binding.server_name().clone(), server))
            .collect();
        self.selected = bindings;
        self.tools = tools;
        Ok(())
    }

    /// The changes for precisely this attempt's bindings.
    pub(crate) fn overrides(&self) -> &McpToolOverrides {
        &self.tools.overrides
    }

    /// Recheck the principal and project whenever a table is built. A deferred fork
    /// can encounter a different account package or a less restrictive worktree.
    pub(super) async fn permits_selection(
        &self,
        service: &CodexService,
        account: &ProviderAccountId,
        folder: &Path,
        server: &super::config::plugins::CodexPluginServer,
        launch: &McpPluginLaunch,
    ) -> Result<bool, CodexError> {
        let Some(principal) = &self.principal else {
            return Ok(false);
        };
        let binding = &server.declaration.binding;
        let current = || service.serves_account(account);
        if !current() || self.selected.get(binding.server_name()) != Some(binding) {
            return Ok(false);
        }
        let project = principal.project_root();
        if project
            .as_ref()
            .is_some_and(|root| Path::new(root.path.as_str()) != folder)
        {
            let Some(active) =
                confirm_plugin(service, folder, project, binding, PluginOwner::Codex).await?
            else {
                return Ok(false);
            };
            if active.launch.revision != launch.revision || active.launch.receipt != launch.receipt
            {
                return Ok(false);
            }
        } else {
            let listed = ListedServer::get(service, folder, binding.server_name()).await?;
            if !PluginOwner::Codex.permits(&listed, server)
                || !listed.matches_filters(&launch.tool_defaults)
            {
                return Ok(false);
            }
        }
        Ok(current()
            && self
                .grants
                .get(binding.server_name())
                .is_some_and(|grant| grant.binding == *binding && grant.permits_plugin(launch)))
    }

    /// A sandbox wrap must never turn a refused plugin server into an allowed command.
    pub(super) fn allows_plugin(
        &self,
        server: &super::config::plugins::CodexPluginServer,
        entry: &Map<String, Value>,
    ) -> bool {
        let name = server.declaration.binding.server_name().as_str();
        let mut matches = self.listed.iter().filter(|row| row.name == name);
        matches.next().is_some_and(|row| row.permits(name, entry)) && matches.next().is_none()
    }

    /// Applies the sandboxed and approval-adjusted table to the daemon's client and sends
    /// Codex only the new address, admission headers and non-transport settings. Returns the
    /// saved handlers this attempt admits. Fails on unreadable tool settings or a saved
    /// hook that cannot be addressed to exactly one connected app. Reopening a retained
    /// route must also preserve every binding and its permissions.
    pub(crate) fn front(
        self,
        opened: Option<&CodexDaemonToolServers>,
        sandbox: Option<&CodexSandboxWrap>,
        settings: &CodexThreadSettings,
        loaded: &CodexLoadedServers,
        servers: &mut Map<String, Value>,
        retained: bool,
    ) -> Result<Vec<CodexHookRow>, CodexError> {
        let proxy = opened.map(|opened| &opened.callback_tools.proxy);
        let mut candidates = Vec::new();
        let mut routes = Vec::new();
        let mut names = HashMap::new();
        // Keep the same snapshot used for the overrides through any concurrent helper reopen.
        let mut selected = self.selected;
        selected.retain(|_, binding| loaded.is_active(binding, servers));
        // A saved hook on the shared apps server cannot pin a connector. Only bundled
        // plugin hooks carry a connector id through Codex's dispatch-time admission.
        if selected.iter().any(|(name, binding)| {
            matches!(binding, McpServerBindingRef::Connector { .. }) && settings.has_tool_hook(name)
        }) {
            return Err(CodexError::Transport {
                detail: "Codex cannot verify which connected app would receive this hook."
                    .to_owned(),
                cause: None,
            });
        }
        let mut ordered = selected.values().collect::<Vec<_>>();
        ordered.sort_by_key(|binding| binding.server_name().as_str());
        for binding in ordered {
            let name = binding.server_name().as_str();
            let plugin = matches!(binding, McpServerBindingRef::Plugin { .. });
            if matches!(binding, McpServerBindingRef::Connector { .. })
                || !self.front_config
                || (plugin && !self.front_plugins)
                || is_kept_by_codex(name)
                || self.refused.contains(name)
                || DAEMON_TOOL_SERVER_NAMES.contains(&name)
            {
                continue;
            }
            let Some(overlay) = servers.get(name).and_then(Value::as_object) else {
                continue;
            };
            if overlay.get(ENTRY_SWITCH_MEMBER) != Some(&Value::Bool(true))
                || (plugin && !overlay.contains_key(COMMAND_MEMBER))
            {
                continue;
            }
            let mut entry = loaded
                .entry(name)
                .filter(|_| loaded.can_reuse(binding))
                .map(|entry| entry.members().clone())
                .unwrap_or_default();
            entry.extend(overlay.clone());
            let proxy = proxy.ok_or_else(changed_route)?;
            let source = proxy.source.get().ok_or_else(changed_route)?;
            let service = source.service.upgrade().ok_or_else(changed_route)?;
            let reach = match effective_reach(
                &entry,
                binding,
                &settings.working_directory,
                &settings.command_environment,
                service.dependencies().guest.as_deref(),
            ) {
                Ok(reach) => reach,
                // Codex itself diagnoses credentials it cannot resolve or transports it rejects.
                Err(_unavailable) => continue,
            };
            let filters =
                ToolFilters::deserialize(&Value::Object(entry.clone())).map_err(|error| {
                    CodexError::Transport {
                        detail: "A tool server's tool list could not be read.".to_owned(),
                        cause: Some(Box::new(error)),
                    }
                })?;
            let status: McpServerStatusProducer = proxy.clone();
            let Some(revision) = loaded.launch_revisions.get(binding.server_name()) else {
                return Err(changed_route());
            };
            let wire = if loaded.is_loaded(name) {
                let alias = alias_for(name, loaded, servers, &names);
                names.insert(alias.clone(), binding.server_name().clone());
                alias
            } else {
                name.to_owned()
            };
            candidates.push(FrontedServer {
                provider_name: binding.server_name().clone(),
                binding: binding.clone(),
                launch_revision: Some(*revision),
                adoption_receipt: Some(source.receipt(
                    settings,
                    revision,
                    entry.clone(),
                    &reach,
                    sandbox,
                    &wire,
                )?),
                lifetime: self.tools.lifetimes.get(binding.server_name()).cloned(),
                live_overrides: (plugin || matches!(binding, McpServerBindingRef::Managed { .. }))
                    .then(|| {
                        self.tools
                            .overrides
                            .get(binding.server_name())
                            .cloned()
                            .unwrap_or_default()
                            .into()
                    }),
                reach,
                status: Some(status),
                enabled_tools: filters.enabled_tools,
                disabled_tools: filters.disabled_tools.unwrap_or_default(),
            });
            routes.push((wire, entry));
        }
        let entries = opened
            .map(|opened| opened.front(candidates, retained))
            .transpose()?
            .unwrap_or_default();
        for ((wire, mut entry), registration) in routes.into_iter().zip(entries.iter()) {
            let route = &registration.entry;
            if let Some(original) = names.get(&wire) {
                servers.insert(
                    original.as_str().to_owned(),
                    json!({ENTRY_SWITCH_MEMBER:false}),
                );
            }
            entry.retain(|name, value| {
                !value.is_null()
                    && matches!(
                        name.as_str(),
                        ENTRY_SWITCH_MEMBER
                            | DEFAULT_TOOLS_APPROVAL_MODE_MEMBER
                            | TOOLS_MEMBER
                            | STARTUP_TIMEOUT_SEC_MEMBER
                            | STARTUP_TIMEOUT_MS_MEMBER
                            | TOOL_TIMEOUT_SEC_MEMBER
                            | TOOL_INPUT_SCHEMA_MAX_BYTES_MEMBER
                            | REQUIRED_MEMBER
                            | OMIT_TOOLS_FROM_MEMBER
                            | ENABLED_TOOLS_MEMBER
                            | DISABLED_TOOLS_MEMBER
                            | "supports_parallel_tool_calls"
                            | "startup_readiness"
                    )
            });
            let headers: Map<String, Value> = route
                .http_headers
                .iter()
                .map(|(key, value)| (key.clone(), Value::String(value.clone())))
                .collect();
            entry.insert(URL_MEMBER.to_owned(), Value::String(route.url.clone()));
            entry.insert(HTTP_HEADERS_MEMBER.to_owned(), Value::Object(headers));
            servers.insert(wire, Value::Object(entry));
        }
        // Native transports need the same isolation, even on a conversation with no proxy.
        for binding in switched_on_here(
            &settings.tool_servers,
            codex_repository_root(&settings.profile_folders),
        ) {
            let name = binding.server_name().as_str();
            if loaded.can_reuse(binding)
                || !loaded.is_loaded(name)
                || !servers.get(name).is_some_and(|entry| {
                    entry.get(COMMAND_MEMBER).is_some() || entry.get(URL_MEMBER).is_some()
                })
            {
                continue;
            }
            let alias = alias_for(name, loaded, servers, &names);
            if let Some(native) =
                servers.insert(name.to_owned(), json!({ENTRY_SWITCH_MEMBER:false}))
            {
                servers.insert(alias.clone(), native);
                names.insert(alias, binding.server_name().clone());
            }
        }
        let rows = settings.agent_hook_rows(servers, |name, tool| {
            let binding = selected.get(name)?;
            let wire = wire_name(&names, name);
            if self.refused.contains(name.as_str()) || self.refused.contains(&wire) {
                return None;
            }
            let plugin = loaded.plugin_entry(binding);
            let entry = plugin.or_else(|| servers.get(&wire))?;
            let base = loaded
                .entry(name.as_str())
                .filter(|_| loaded.can_reuse(binding));
            if entry.get(ENTRY_SWITCH_MEMBER) != Some(&Value::Bool(true))
                || !hook_tool_enabled(entry, base.map(|entry| entry.members()), tool)
            {
                return None;
            }
            if entries
                .iter()
                .any(|registered| registered.entry.server_name == name.as_str())
            {
                Some(ToolHookRoute::Fronted)
            } else {
                Some(ToolHookRoute::Native(wire))
            }
        })?;
        if let Some(proxy) = proxy {
            let mut bindings = lock(&proxy.bindings);
            if retained {
                let tools = lock(&proxy.tool_settings);
                if *bindings != selected
                    || *lock(&proxy.names) != names
                    || selected.keys().any(|name| {
                        tools.overrides.get(name) != self.tools.overrides.get(name)
                            || tools.lifetimes.get(name) != self.tools.lifetimes.get(name)
                    })
                {
                    return Err(changed_route());
                }
                return Ok(rows);
            }
            *lock(&proxy.identities) = Default::default();
            lock(&proxy.listed).clear();
            *lock(&proxy.tool_settings) = self.tools;
            proxy.retain_tool_settings(&selected);
            *bindings = selected;
            *lock(&proxy.names) = names;
        }
        Ok(rows)
    }
}

// Partial entries inherit the exact declaration's lists. An unreadable list grants nothing.
fn hook_tool_enabled(entry: &Value, base: Option<&Map<String, Value>>, tool: &McpToolName) -> bool {
    entry
        .as_object()
        .and_then(|members| super::config::tools::tool_limits(members, base))
        .is_some_and(|defaults| defaults.is_tool_enabled(tool))
}

#[derive(Deserialize)]
struct ToolFilters {
    enabled_tools: Option<Vec<String>>,
    disabled_tools: Option<Vec<String>>,
}

// Codex leaves an existing mcp__ prefix in place when it qualifies a tool. Prefer that
// spelling to preserve the names in commands and hooks even for a loaded stdio server.
fn alias_for(
    name: &str,
    loaded: &CodexLoadedServers,
    servers: &Map<String, Value>,
    reserved: &HashMap<String, McpServerName>,
) -> String {
    let unused = |name: &str| {
        !loaded.owns_name(name) && !servers.contains_key(name) && !reserved.contains_key(name)
    };
    let preferred = name
        .strip_prefix(TOOL_SERVER_TOOL_PREFIX)
        .filter(|remaining| !remaining.is_empty())
        .map_or_else(|| format!("{TOOL_SERVER_TOOL_PREFIX}{name}"), str::to_owned);
    if !is_kept_by_codex(&preferred)
        && !DAEMON_TOOL_SERVER_NAMES.contains(&preferred.as_str())
        && unused(&preferred)
        && McpServerName::new(preferred.clone()).is_ok()
    {
        return preferred;
    }
    let hash = blake3::hash(name.as_bytes()).to_hex();
    for suffix in 0u64.. {
        let candidate = format!("{TOOL_SERVER_TOOL_PREFIX}server_{}_{suffix}", &hash[..16]);
        if unused(&candidate) {
            return candidate;
        }
    }
    unreachable!("a finite server set leaves an unused name")
}
