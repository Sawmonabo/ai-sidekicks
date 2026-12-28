//! The declarations a running process actually loaded, or a fresh reading on explicit refresh.
//! Only names, scopes, switches, limits and entry revisions survive a read.

use std::collections::{BTreeMap, HashMap};
use std::num::NonZeroUsize;
use std::path::Path;
use std::sync::{Arc, Mutex};

use lru::LruCache;
use serde_json::{Map, Value};
use sidekicks_contracts::canonical_json::digest_canonical_json;
use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::mcp::server::config::McpServerConfigView;
use sidekicks_contracts::mcp::server::{McpServerBindingRef, McpServerName};
use sidekicks_contracts::place::{PlacedPath, WslPlace};
use sidekicks_contracts::plugin::PluginToken;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::release_manifest::Sha256Hex;
use sidekicks_ipc::redaction::sanitize_failure_chain;
use sidekicks_platforms::PathRules;
use sidekicks_provider::account::read_folder::ReadFolder;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::mcp_server::read::{
    McpFailedAccount, McpProbeReading, McpProbeScope,
};
use sidekicks_provider::driver::mcp_server::status::FAILURE_TEXT_MAX_CODE_POINTS;
use sidekicks_provider::mcp::tool_name::TOOL_SERVER_TOOL_PREFIX;
use sidekicks_provider::spawn_environment::SessionEnvironment;
use sidekicks_provider::tool_server_name::DAEMON_TOOL_SERVER_NAME;
use sidekicks_provider::wsl::GuestHome;
use sidekicks_std::mutex_lock::lock;

use crate::DESCRIPTOR;
use crate::lifecycle::ClaudeDriver;
use crate::mcp::config::{
    ClaudeMcpConfigReading, ClaudeMcpServer, ClaudePersonConfigFiles, ClaudeRootRead,
    DISABLED_MCPJSON_SERVERS_KEY,
};
use crate::mcp::connectors::is_connector_row;
use crate::mcp::machine_probe::{
    ClaudeMcpProbeHome, ClaudeMcpProbeProcessRequest, loaded_statuses,
};
use crate::mcp::organization::{
    ManagedSource, ManagedStatus, is_organization_row, settings_revisions,
};
use crate::mcp::precedence::ClaudeMcpAccountServers;
use crate::mcp::timeouts::ClaudeMcpTimeouts;
use crate::session::rules::compose_claude_tool_server_name;
use crate::session::transport::channel::ClaudeProcessChannel;
use crate::session::transport::control::{
    ClaudeControlRequest, ClaudeSettingsReply, FLAG_SETTINGS_SOURCE, LOCAL_SETTINGS_SOURCE,
    POLICY_SETTINGS_SOURCE, PROJECT_SETTINGS_SOURCE, USER_SETTINGS_SOURCE,
};
use crate::session::transport::mcp_status::{
    ClaudeMcpServerStatus, ClaudeMcpServerStatusRow, ClaudeMcpStatusReply,
};
use crate::spawn::arguments::CLAUDE_MCP_CONFIG_FLAG;
use crate::spawn::environment::compose_claude_person_config_environment;
use crate::spawn::launch::control_only::{
    ClaudeShortProcessArrival, compose_claude_control_only_arguments,
};

/// The account read owns connectors. A folder probe never requests them.
pub(super) const CONNECTORS_SWITCH_VARIABLE: &str = "ENABLE_CLAUDEAI_MCP_SERVERS";

/// The policy facts that can be read from effective settings, without matching a server ourselves.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct ClaudeMcpRestrictions {
    /// Numeric MCP overrides from this process's effective settings.
    pub(crate) timeouts: ClaudeMcpTimeouts,
    /// Whether Claude Code reports a list. It does not identify the list that excluded a server.
    pub(crate) has_list: bool,
    /// Whether the provider attributed any of these settings to organization policy.
    pub(crate) has_organization_policy: bool,
    sources: Option<Sha256Hex>,
    grants: Option<Arc<ToolGrants>>,
    managed: Arc<BTreeMap<McpServerName, blake3::Hash>>,
    /// The names skipped by config validation in this process.
    pub(crate) invalid: Vec<String>,
    /// Project-file declarations Claude Code rejected.
    pub(crate) rejected: Vec<McpServerName>,
}

// Keep just the MCP names, so a shared setting cannot silently supply a missing grant.
#[derive(Debug, Default, PartialEq, Eq)]
struct ToolGrants {
    project: Vec<String>,
    personal: Vec<String>,
}

impl ToolGrants {
    fn record(&mut self, source: &str, settings: &Map<String, Value>) {
        let names = match source {
            PROJECT_SETTINGS_SOURCE => &mut self.project,
            USER_SETTINGS_SOURCE
            | LOCAL_SETTINGS_SOURCE
            | POLICY_SETTINGS_SOURCE
            | FLAG_SETTINGS_SOURCE => &mut self.personal,
            _ => return,
        };
        names.extend(
            settings
                .get("permissions")
                .and_then(|permissions| permissions.get("allow"))
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .filter(|name| name.starts_with(TOOL_SERVER_TOOL_PREFIX))
                .map(str::to_owned),
        );
    }
}

impl ClaudeMcpRestrictions {
    /// Whether the shared settings alone could pre-approve this call. Claude Code supplies
    /// the delivered spelling, including any changes it made to the tool's own name.
    pub(crate) fn needs_tool_approval(&self, server: &str, delivered: Option<&str>) -> bool {
        let Some(grants) = &self.grants else {
            return true;
        };
        if grants.project.is_empty() {
            return false;
        }
        let Some(delivered) = delivered else {
            return true;
        };
        let server = compose_claude_tool_server_name(server);
        let applies = |grant: &String| {
            grant == delivered
                || grant
                    .strip_prefix(TOOL_SERVER_TOOL_PREFIX)
                    .is_some_and(|name| {
                        name == "*" || name.strip_suffix("__*").unwrap_or(name) == server
                    })
        };
        grants.project.iter().any(applies) && !grants.personal.iter().any(applies)
    }

    /// Reads the provider's answer for this process, with no merging of settings files.
    pub(crate) fn read(reply: &ClaudeSettingsReply) -> Self {
        const LISTS: [&str; 2] = ["allowedMcpServers", "deniedMcpServers"];
        let Some(settings) = reply.effective.as_ref() else {
            return Self::default();
        };
        let mut has_organization_policy = false;
        let mut grants = ToolGrants::default();
        let sources = reply
            .sources
            .as_ref()
            .and_then(Value::as_array)
            .and_then(|sources| {
                let mut selected = Map::new();
                for source in sources {
                    let name = source.get("source")?.as_str()?;
                    let values = source.get("settings")?.as_object()?;
                    grants.record(name, values);
                    let keys = LISTS.into_iter().chain([
                        "allowManagedMcpServersOnly",
                        "strictPluginOnlyCustomization",
                    ]);
                    let restrictions: Map<_, _> = keys
                        .filter_map(|key| Some((key.to_owned(), values.get(key)?.clone())))
                        .collect();
                    if !restrictions.is_empty() {
                        has_organization_policy |= name == POLICY_SETTINGS_SOURCE;
                        selected.insert(name.to_owned(), Value::Object(restrictions));
                    }
                }
                digest_canonical_json(&Value::Object(selected)).inspect_err(|error| {
                tracing::warn!(%error, "Claude Code's policy settings could not be compared");
            }).ok()
            });
        Self {
            timeouts: ClaudeMcpTimeouts::from_settings(settings),
            grants: sources.as_ref().map(|_| Arc::new(grants)),
            managed: Arc::new(settings_revisions(settings)),
            sources,
            invalid: Vec::new(),
            has_organization_policy,
            has_list: LISTS
                .iter()
                .any(|key| settings.get(*key).is_some_and(Value::is_array)),
            rejected: settings
                .get(DISABLED_MCPJSON_SERVERS_KEY)
                .and_then(serde_json::Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|name| McpServerName::new(name.as_str()?.to_owned()).ok())
                .collect(),
        }
    }
}

/// One load at the person's home or a session's account and root.
#[derive(Clone, Debug, Default)]
pub(crate) struct ClaudeMcpLoad {
    /// No account for a probe of the person's own home.
    pub(crate) account: Option<ProviderAccountId>,
    /// The folder where the process observed this load, absent for a home-only reading.
    pub(crate) root: Option<PlacedPath>,
    /// The settings of the very process that reported these names.
    pub(crate) restrictions: ClaudeMcpRestrictions,
    /// The winner of each name, including disabled servers.
    pub(crate) bindings: HashMap<McpServerName, McpServerBindingRef>,
    managed: BTreeMap<McpServerName, ManagedStatus>,
    /// Declarations visible only through the provider, including an ancestor project file.
    pub(crate) inherited: Vec<ClaudeMcpServer>,
    /// The names the process reports switched off.
    pub(crate) disabled: Vec<McpServerName>,
}

impl ClaudeMcpLoad {
    /// Project and local declarations belong to the attached project even when the
    /// process runs in a separate checkout. Local entries on the command line are
    /// reported as dynamic, so the caller supplies the names it sent from that file.
    pub(crate) fn read(
        rows: &[ClaudeMcpServerStatusRow],
        project: Option<&PlacedPath>,
        folder: Option<PlacedPath>,
        account: Option<ProviderAccountId>,
        local_names: &[String],
        restrictions: ClaudeMcpRestrictions,
    ) -> Self {
        let mut load = Self {
            root: folder,
            account,
            restrictions,
            ..Self::default()
        };
        for row in rows {
            let Some(name) = row
                .name
                .as_ref()
                .and_then(|name| McpServerName::new(name.clone()).ok())
            else {
                continue;
            };
            if name.as_str() == DAEMON_TOOL_SERVER_NAME || row.is_sdk() {
                continue;
            }
            if let Some(binding) = load.binding(row, name.clone(), project, local_names) {
                if let Some(source) = ManagedSource::of(row) {
                    source.record(&mut load.managed, name.clone(), row);
                }
                if row.status == Some(ClaudeMcpServerStatus::Disabled) {
                    load.disabled.push(name.clone());
                }
                if matches!(
                    binding,
                    McpServerBindingRef::Project { .. }
                        | McpServerBindingRef::Local { .. }
                        | McpServerBindingRef::User { .. }
                        | McpServerBindingRef::Plugin { .. }
                ) {
                    load.inherited.push(ClaudeMcpServer {
                        binding: binding.clone(),
                        config: row
                            .config
                            .as_ref()
                            .and_then(|config| {
                                if let Some(command) = &config.command
                                    && matches!(
                                        config.transport.as_deref(),
                                        None | Some(crate::mcp::config::STDIO_TYPE)
                                    )
                                {
                                    return Some(McpServerConfigView::Stdio {
                                        command: command.clone(),
                                        // A process may report arguments after expanding secrets.
                                        args: None,
                                        env_var_names: None,
                                        enabled: None,
                                        required: None,
                                        startup_timeout_sec: None,
                                        tool_timeout_sec: None,
                                    });
                                }
                                let address = config.address.as_ref()?;
                                crate::mcp::organization::remote_server_view(
                                    crate::mcp::config::normalize_transport_type(
                                        config.transport.as_deref(),
                                    )?,
                                    address.stripped_url.clone(),
                                    Some(address.query_param_names.clone()),
                                    None,
                                )
                            })
                            .unwrap_or(McpServerConfigView::Unknown { enabled: None }),
                        organization_managed: None,
                        description: None,
                        sign_in_settings: None,
                        plugin_id: None,
                    });
                }
                load.bindings.insert(name, binding);
            }
        }
        load
    }

    /// The account's process must have loaded the same entry at the executing root.
    /// A file comes from that machine. Settings include the provider's inherited policy.
    pub(super) fn managed_revision(
        &self,
        binding: &McpServerBindingRef,
        file: Option<&Map<String, Value>>,
    ) -> Option<blake3::Hash> {
        let name = binding.server_name();
        if self.bindings.get(name) != Some(binding) || self.disabled.contains(name) {
            return None;
        }
        match self.managed.get(name)?.source {
            ManagedSource::File => ManagedSource::file_entry(name, file).revision(),
            ManagedSource::Settings => self.restrictions.managed.get(name).copied(),
        }
    }

    fn binding(
        &self,
        row: &ClaudeMcpServerStatusRow,
        server_name: McpServerName,
        root: Option<&PlacedPath>,
        local_names: &[String],
    ) -> Option<McpServerBindingRef> {
        let provider = DESCRIPTOR.provider_id();
        let source = row.origin()?;
        Some(match source {
            _ if is_organization_row(row) => McpServerBindingRef::Managed {
                provider,
                server_name,
            },
            _ if is_connector_row(row) => McpServerBindingRef::Connector {
                provider,
                server_name,
                scope_ref: self.account.clone()?,
            },
            "plugin" => {
                let (plugin, own) = server_name
                    .as_str()
                    .strip_prefix("plugin:")?
                    .split_once(':')?;
                McpServerBindingRef::Plugin {
                    provider,
                    scope_ref: PluginToken::new(plugin.to_owned()).ok()?,
                    server_name: McpServerName::new(own.to_owned()).ok()?,
                }
            }
            "project" => McpServerBindingRef::Project {
                provider,
                server_name,
                scope_ref: root?.path.clone(),
                place: root?.place.clone(),
            },
            "local" | "dynamic"
                if source == "local"
                    || local_names
                        .iter()
                        .any(|local| local == server_name.as_str()) =>
            {
                McpServerBindingRef::Local {
                    provider,
                    server_name,
                    scope_ref: root?.path.clone(),
                    place: root?.place.clone(),
                }
            }
            "user" | "dynamic" => McpServerBindingRef::User {
                provider,
                server_name,
            },
            _ => return None,
        })
    }
}

type Location = (
    Option<PlacedPath>,
    Option<ProviderAccountId>,
    Option<WslPlace>,
);

/// The last load per account and folder, bounded even when projects are detached.
#[derive(Debug)]
pub(crate) struct ClaudeMcpLoads {
    reports: Mutex<LruCache<Location, Arc<ClaudeMcpLoad>>>,
}

impl Default for ClaudeMcpLoads {
    fn default() -> Self {
        Self {
            reports: Mutex::new(LruCache::new(
                NonZeroUsize::new(128).expect("a nonzero cache capacity"),
            )),
        }
    }
}

impl ClaudeMcpLoads {
    /// The latest effective load on this account in this native or guest folder.
    pub(super) fn at_root(
        &self,
        place: Option<&WslPlace>,
        root: &Path,
        account: &ProviderAccountId,
    ) -> Option<Arc<ClaudeMcpLoad>> {
        let root = report_folder(root, place)?;
        lock(&self.reports)
            .peek(&(Some(root), Some(account.clone()), place.cloned()))
            .cloned()
    }

    /// Replaces the report of this location alone.
    pub(crate) fn record(&self, load: ClaudeMcpLoad, place: Option<WslPlace>) {
        let key = (load.root.clone(), load.account.clone(), place);
        lock(&self.reports).put(key, Arc::new(load));
    }

    /// Reports of this home for the requested roots and accounts.
    pub(crate) fn reports(
        &self,
        place: Option<&WslPlace>,
        roots: &[PlacedPath],
        accounts: &[ProviderAccountId],
    ) -> Vec<Arc<ClaudeMcpLoad>> {
        lock(&self.reports)
            .iter()
            .filter(|((root, account, location), _)| {
                location.as_ref() == place
                    && root.as_ref().is_none_or(|root| roots.contains(root))
                    && account
                        .as_ref()
                        .is_none_or(|account| accounts.contains(account))
            })
            .map(|(_, load)| Arc::clone(load))
            .collect()
    }
}

/// The exact directory given to the process. An incomplete path cannot identify a load.
pub(crate) fn report_folder(folder: &Path, place: Option<&WslPlace>) -> Option<PlacedPath> {
    let path = folder.to_str()?;
    let rules = place.map_or(PathRules::NATIVE, |_| PathRules::Posix);
    if !rules.names_complete_location(path) {
        return None;
    }
    Some(PlacedPath {
        path: FilesystemPath::new(path.to_owned()).ok()?,
        place: place.cloned(),
    })
}

/// Reads the person's home and attached folders in sequence, using the existing hook-free probe.
/// A folder that failed leaves the other folders' reports intact.
pub(super) async fn refresh_loads(
    driver: &ClaudeDriver,
    reading: &mut ClaudeMcpConfigReading,
    scope: &McpProbeScope,
    guest: Option<&Arc<GuestHome>>,
    accounts: &[ClaudeMcpAccountServers],
    personal_file: Option<&Path>,
    failures: &mut Vec<McpFailedAccount>,
) -> Vec<McpProbeReading> {
    let mut statuses = Vec::new();
    let mut personal = None;
    let loads = &driver.sources.mcp_loads;
    for root in std::iter::once(None).chain(reading.roots.iter_mut().map(Some)) {
        // An unreadable switch list cannot authorize a probe of this project.
        if root.as_ref().is_some_and(|root| root.switches.is_none()) {
            continue;
        }
        let location = root.as_ref().map(|root| root.root.clone());
        match read_folder(driver, location.clone(), scope, guest).await {
            Ok((load, rows)) => {
                if location.is_none() {
                    personal = Some(load.restrictions.clone());
                }
                for row in rows {
                    if !statuses
                        .iter()
                        .any(|known: &McpProbeReading| known.binding == row.binding)
                    {
                        statuses.push(row);
                    }
                }
                loads.record(load, guest.map(|guest| guest.place.clone()));
            }
            Err(error) => {
                tracing::warn!(
                    error = %sanitize_failure_chain(&error, FAILURE_TEXT_MAX_CODE_POINTS),
                    "Claude Code could not report the servers in a folder"
                );
                if let Some(root) = root
                    && root.read == ClaudeRootRead::Whole
                {
                    root.read = ClaudeRootRead::Partial { cause: None };
                }
                lock(&loads.reports).pop(&(location, None, guest.map(|guest| guest.place.clone())));
            }
        }
    }
    for account in accounts {
        let account_id = &account.provider_account_id;
        lock(&loads.reports).pop(&(None, Some(account_id.clone()), None));
        let (Some(personal), Some(file)) = (&personal, personal_file) else {
            continue;
        };
        if reading.user_servers.is_empty()
            || personal.sources.is_some() && personal.sources == account.restrictions.sources
        {
            continue;
        }
        match read_account_load(driver, file, account_id).await {
            Ok(load) => loads.record(load, None),
            Err(error) => {
                tracing::warn!(
                    error = %sanitize_failure_chain(&error, FAILURE_TEXT_MAX_CODE_POINTS),
                    "Claude Code could not report an account's load of the person's servers"
                );
                failures.push(McpFailedAccount {
                    provider_account_id: account_id.clone(),
                });
            }
        }
    }
    statuses
}

// The same personal file as a session start. No additional process runs in any project.
async fn read_account_load(
    driver: &ClaudeDriver,
    file: &Path,
    account: &ProviderAccountId,
) -> Result<ClaudeMcpLoad, DriverError> {
    let folders = driver.sources.account_folders(account).await?;
    let environment = driver
        .sources
        .account_process_environment(&folders, &[], &[])?;
    let mut arguments = compose_claude_control_only_arguments(None);
    arguments.extend([
        CLAUDE_MCP_CONFIG_FLAG.to_owned(),
        sidekicks_platforms::wsl::process_path(file),
    ]);
    let request = ClaudeMcpProbeProcessRequest {
        guest: None,
        working_folder: crate::session::account_servers::account_read_folder(&environment)?,
        environment,
        arguments,
        home: ClaudeMcpProbeHome::Account(account.clone(), Box::new(folders.clone())),
    };
    let (load, _) = run_probe(driver, request, None, &McpProbeScope::EveryBinding).await?;
    folders.verify().await.map_err(crate::lifecycle::internal)?;
    Ok(load)
}

async fn read_folder(
    driver: &ClaudeDriver,
    root: Option<PlacedPath>,
    scope: &McpProbeScope,
    guest: Option<&Arc<GuestHome>>,
) -> Result<(ClaudeMcpLoad, Vec<McpProbeReading>), DriverError> {
    let sources = &driver.sources;
    let guest_home = guest.map(Arc::as_ref);
    let empty = ReadFolder::create(
        &sources.data_folder,
        guest_home.map(|home| (home, &sources.spawner)),
        &[DESCRIPTOR.id, "mcp-reads"],
    )
    .await?;
    let environment = match guest {
        Some(guest) => compose_claude_person_config_environment(
            SessionEnvironment {
                base: &guest.environment,
                every_project_rows: &[],
                project_rows: &[],
                reserved_names: &sources.reserved_names,
                rules: sidekicks_platforms::PathRules::Posix,
            },
            empty.path(),
        )
        .map_err(|error| DriverError::Internal(Box::new(error)))?,
        None => sources.person_config_environment(empty.path())?,
    };
    ClaudePersonConfigFiles::for_process(sources, guest_home, Some(&environment))
        .await
        .map_err(crate::lifecycle::internal)?;
    let request = ClaudeMcpProbeProcessRequest {
        guest: guest.cloned(),
        environment,
        arguments: compose_claude_control_only_arguments(None),
        working_folder: root
            .as_ref()
            .map_or_else(|| empty.path().to_owned(), |root| root.path.as_str().into()),
        home: ClaudeMcpProbeHome::Personal(empty.selection()),
    };
    empty.verify().await?;
    let read = run_probe(driver, request, root, scope).await;
    let verified = empty.verify().await;
    empty.remove().await;
    verified?;
    read
}

async fn run_probe(
    driver: &ClaudeDriver,
    mut request: ClaudeMcpProbeProcessRequest,
    root: Option<PlacedPath>,
    scope: &McpProbeScope,
) -> Result<(ClaudeMcpLoad, Vec<McpProbeReading>), DriverError> {
    request
        .environment
        .retain(|(name, _)| !name.eq_ignore_ascii_case(CONNECTORS_SWITCH_VARIABLE));
    request
        .environment
        .push((CONNECTORS_SWITCH_VARIABLE.to_owned(), "false".to_owned()));
    let account = request.home.account();
    let mut probe = driver.starts.start_mcp_probe(request).await?;
    let mut report = read_load(&*probe.channel, root, scope, account).await;
    probe.channel.close().await;
    while let Ok((arrival, _)) = probe.arrivals.try_recv() {
        match arrival {
            ClaudeShortProcessArrival::Frame(frame) => {
                if let Ok((load, _)) = &mut report {
                    load.restrictions
                        .invalid
                        .extend(frame.observation.invalid_mcp_servers);
                }
            }
            ClaudeShortProcessArrival::Overflow(error) => return Err(error.into()),
            ClaudeShortProcessArrival::Request(_) | ClaudeShortProcessArrival::Exit => {}
        }
    }
    report
}

async fn read_load(
    probe: &dyn ClaudeProcessChannel,
    root: Option<PlacedPath>,
    scope: &McpProbeScope,
    account: Option<ProviderAccountId>,
) -> Result<(ClaudeMcpLoad, Vec<McpProbeReading>), DriverError> {
    let (mut load, reply) = read_probe_load(probe, root, account).await?;
    let settings = probe
        .send_control_request(ClaudeControlRequest::GetSettings {})
        .await?;
    load.restrictions =
        ClaudeMcpRestrictions::read(&ClaudeSettingsReply::read(settings.response.as_deref()));
    let targets: Vec<_> = load
        .bindings
        .values()
        .filter(|binding| {
            scope.contains(binding)
                && match binding {
                    McpServerBindingRef::User { .. } | McpServerBindingRef::Plugin { .. } => {
                        load.root.is_none()
                    }
                    McpServerBindingRef::Local { .. } | McpServerBindingRef::Project { .. } => true,
                    McpServerBindingRef::Connector { .. } | McpServerBindingRef::Managed { .. } => {
                        false
                    }
                }
        })
        .collect();
    let statuses = loaded_statuses(probe, &reply, &targets).await?;
    Ok((load, statuses))
}

/// Claude Code's first load report, before reading policy or waiting for servers to connect.
/// A missing server listing fails the read.
pub(super) async fn read_probe_load(
    probe: &dyn ClaudeProcessChannel,
    root: Option<PlacedPath>,
    account: Option<ProviderAccountId>,
) -> Result<(ClaudeMcpLoad, ClaudeMcpStatusReply), DriverError> {
    let answer = probe
        .send_control_request(ClaudeControlRequest::McpStatus {})
        .await?;
    let reply = ClaudeMcpStatusReply::read(answer.response.as_deref());
    let rows = reply.servers.as_ref().ok_or_else(|| {
        DriverError::Internal("Claude Code returned no MCP server listing.".into())
    })?;
    let load = ClaudeMcpLoad::read(
        &rows.0,
        root.as_ref(),
        root.clone(),
        account,
        &[],
        ClaudeMcpRestrictions::default(),
    );
    Ok((load, reply))
}
