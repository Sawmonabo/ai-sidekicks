//! Claude Code reads switches from the project entry of its own home. Keep the account copy in
//! sync without writing the person's config, and let the provider load its own project winners.

use std::collections::{BTreeSet, HashMap};
use std::error::Error;
use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sidekicks_contracts::mcp::server::{McpServerBindingRef, McpServerName};
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_ipc::redaction::sanitize_failure_chain;
use sidekicks_provider::driver::diagnostics::{
    DriverDiagnosticKind, DriverDiagnosticRecord, emit_driver_diagnostic,
};
use sidekicks_provider::driver::mcp_server::status::{
    FAILURE_TEXT_MAX_CODE_POINTS, McpServerStatusProducer, SessionSwitchOffs,
};
use sidekicks_provider::wsl::GuestHome;
use sidekicks_std::file::real_location::resolve_real_location;

use super::launch_probe::{ClaudeLaunchProbe, inherited_names};
use super::publication::ConfigAccess;
use super::trust::{ProjectChange, TRUST_MEMBER};
use super::{
    ClaudePersonConfigFiles, DISABLED_MCPJSON_SERVERS_KEY, MCP_SERVERS_MEMBER, PROJECTS_MEMBER,
};
use crate::DESCRIPTOR;
use crate::mcp::precedence::{claude_reported_server_name, is_declared_at};
use crate::session::establishment::spawn_sources::ClaudeSpawnSources;
use crate::spawn::own_setup::ManagedProjectConfig;

/// The config a session process's start reads beside what Claude Code reads itself: the person's
/// own files and the account home's the process runs on.
pub(crate) struct ClaudeSessionConfigHomes<'a> {
    sources: &'a ClaudeSpawnSources,
    guest: Option<&'a GuestHome>,
    managed: Option<ManagedProjectConfig<'a>>,
    /// Checked files to use when a loaded entry omits its timeout from status.
    pub(crate) person: ClaudePersonConfigFiles,
    shared: Option<ClaudePersonConfigFiles>,
}

/// Just the declarations for this launch, never the person's sign-in or other projects.
#[derive(Serialize, Deserialize)]
pub(super) struct LaunchDeclarations {
    /// The person's server declarations, which can include credentials.
    pub(super) user: Option<Map<String, Value>>,
    /// Server declarations specific to this project.
    pub(super) local: Option<Map<String, Value>>,
    /// Trust for the shared profile probe.
    pub(super) trusted: Option<bool>,
    /// Names that Claude Code must keep out of the launch.
    pub(super) disabled_mcpjson: Vec<String>,
    /// Names visible in parent project files when checking for a shared-name collision.
    pub(super) inherited: BTreeSet<String>,
}

impl LaunchDeclarations {
    /// Extract the current project's entries from the same checked read as its switches.
    pub(super) async fn read(
        mut config: Option<Value>,
        key: &str,
        working: Option<&Path>,
    ) -> io::Result<Self> {
        let inherited = match working {
            Some(folder) => inherited_names(folder).await?,
            None => BTreeSet::new(),
        };
        let disabled_mcpjson = read_names(config.as_ref(), key, DISABLED_MCPJSON_SERVERS_KEY)?;
        let servers = |entry: &mut Value| {
            entry
                .get_mut(MCP_SERVERS_MEMBER)
                .and_then(Value::as_object_mut)
                .map(std::mem::take)
        };
        let project = config
            .as_mut()
            .and_then(|value| value.get_mut(PROJECTS_MEMBER))
            .and_then(|projects| projects.get_mut(key));
        let trusted = project
            .as_ref()
            .and_then(|entry| entry.get(TRUST_MEMBER))
            .and_then(Value::as_bool);
        Ok(Self {
            local: project.and_then(servers),
            user: config.as_mut().and_then(servers),
            trusted,
            disabled_mcpjson,
            inherited,
        })
    }
}

/// The files and settings for this start. Server declarations can contain credentials.
#[derive(Default)]
pub(crate) struct ClaudeSessionToolServers {
    /// Provider-resolved winners used for the launch's exclusions and helper tool names.
    pub(crate) bindings: HashMap<McpServerName, McpServerBindingRef>,
    /// The person's whole config where none of its user entries shadows a project winner.
    pub(crate) person_config: Option<PathBuf>,
    /// The local entries and any user entries that require a filtered file.
    pub(crate) project_servers: Option<ClaudeProjectToolServers>,
    /// Names passed as local entries, which Claude Code reports as dynamic.
    pub(crate) local_server_names: Vec<String>,
    /// The project-file servers the person rejected at this root.
    pub(crate) disabled_mcpjson_server_names: Vec<String>,
    /// App switches that removed the declaration or excluded it at launch.
    pub(crate) withheld_bindings: Vec<McpServerBindingRef>,
    /// Names withheld by the chat or its project, including when written to the account.
    pub(crate) exclusions: Vec<String>,
    /// The process settings must carry the switches when its config cannot hold them.
    pub(crate) use_launch_exclusions: bool,
}

/// The private file of declarations for this project, passed to Claude Code as written.
pub(crate) struct ClaudeProjectToolServers {
    document: Map<String, Value>,
}

impl ClaudeProjectToolServers {
    /// The document Claude Code reads with `--mcp-config`.
    pub(crate) fn to_document(&self) -> Vec<u8> {
        serde_json::to_vec(&self.document).expect("a JSON object always serializes")
    }
}

/// The person's config files, as the daemon's own environment names them, and the files of the
/// account home a process started in `own_environment` reads.
pub(crate) async fn list_claude_session_config_homes<'a>(
    sources: &'a ClaudeSpawnSources,
    own_environment: &[(String, String)],
    guest: Option<&'a GuestHome>,
) -> io::Result<ClaudeSessionConfigHomes<'a>> {
    let managed = sources.own_setup.project_config(own_environment, guest);
    if let Some(account) = &managed {
        account.apply(None, ProjectChange::Inspect).await?;
    }
    let person = ClaudePersonConfigFiles::for_process(sources, guest, None).await?;
    // A checked personal file cannot be in a managed home. An unmanaged launch
    // selects its own profile on the same disk before we compare their names.
    let shared = if managed.is_some() {
        None
    } else {
        let own =
            ClaudePersonConfigFiles::for_process(sources, guest, Some(own_environment)).await?;
        // A guest validates both declared names against the same login. Native
        // profiles can also name the same file through distinct personal links.
        let same = if guest.is_some() {
            person.person_config.as_os_str() == own.person_config.as_os_str()
        } else {
            let (personal, own) = tokio::try_join!(
                resolve_real_location(&person.person_config),
                resolve_real_location(&own.person_config)
            )?;
            personal == own
        };
        same.then_some(own)
    };
    Ok(ClaudeSessionConfigHomes {
        sources,
        guest,
        person,
        shared,
        managed,
    })
}

/// Reads every switch before touching the account copy. A failed read leaves it intact and
/// tells the launcher that it cannot safely load external servers.
pub(crate) async fn read_claude_session_tool_servers(
    homes: &ClaudeSessionConfigHomes<'_>,
    status_sink: Option<&McpServerStatusProducer>,
    managed: bool,
    probe: ClaudeLaunchProbe<'_>,
) -> io::Result<ClaudeSessionToolServers> {
    let sink = status_sink.ok_or_else(|| io::Error::other("missing session server switches"))?;
    let mut off = sink
        .read_servers_off_for_runs()
        .await
        .map_err(io::Error::other)?;
    let session = sink.read_switch_offs().await;
    let personal = &homes.person.person_config;
    let access = ConfigAccess {
        sources: homes.sources,
        guest: homes.guest,
        person: &homes.person,
    };
    let root = sink.project_root();
    let check_project_files = homes.shared.is_some()
        && off
            .iter()
            .any(|binding| matches!(binding, McpServerBindingRef::User { .. }))
        && root.is_some();
    let mut switches = access
        .launch_switches(probe.working_directory, managed, check_project_files)
        .await?;
    let mut read = ClaudeSessionToolServers::default();
    let mut server_names = match session {
        SessionSwitchOffs::Project => switches.disabled.clone(),
        SessionSwitchOffs::Chat(names) => names
            .into_iter()
            .map(|name| name.as_str().to_owned())
            .collect(),
        SessionSwitchOffs::Unread => return Err(io::Error::other("unread chat switches")),
    };
    // Reports for this root can belong to another profile or worktree. A shared config
    // cannot withhold just the user declaration, so ask this launch's provider first.
    let shared = homes.shared.as_ref().filter(|_| !managed);
    let probed = if let Some(shared) = shared {
        probe
            .shared_bindings(
                &access,
                shared,
                &switches,
                root.as_ref(),
                &off,
                &server_names,
            )
            .await?
    } else {
        None
    };
    let shared_without_collision = shared.is_some() && probed.is_none();
    let bindings = probed.unwrap_or_else(|| {
        let mut bindings = if shared.is_some() {
            HashMap::new()
        } else {
            sink.resolved_server_bindings()
        };
        // The project map predates account selection. A report from this account in
        // the actual checkout wins for each name it resolved, including plugin prefixes.
        let place = homes.guest.map(|guest| &guest.place);
        if let Some(project) = root
            .as_ref()
            .filter(|project| project.place.as_ref() == place)
            && let Some(account) = &probe.account
            && let Some(load) =
                homes
                    .sources
                    .mcp_loads
                    .at_root(place, probe.working_directory, account)
        {
            for (name, binding) in &load.bindings {
                if is_declared_at(binding, project)
                    && (!managed || matches!(binding, McpServerBindingRef::Managed { .. }))
                {
                    bindings.insert(name.clone(), binding.clone());
                }
            }
        }
        bindings
    });
    // A managed file excludes personal declarations. A user's app switch must never
    // disable an administrator's server or an admitted project server with that name.
    off.retain(|binding| {
        let McpServerBindingRef::User { server_name, .. } = binding else {
            return true;
        };
        !managed
            && (shared_without_collision
                || bindings
                    .get(server_name)
                    .is_none_or(|current| current == binding))
    });
    if let Some(mut config) = switches.declarations.take() {
        // A shared home loads its own declarations. Helpers still need the project's rejections.
        read.disabled_mcpjson_server_names = std::mem::take(&mut config.disabled_mcpjson);
        if homes.shared.is_none() {
            read.take_declarations(*config, personal, &bindings, &mut off);
        }
    }
    for binding in &off {
        let name = claude_reported_server_name(binding);
        if !server_names.contains(&name) {
            server_names.push(name);
        }
    }
    if let Some(account) = &homes.managed {
        let source = switches.into_source(probe.working_directory);
        let change = ProjectChange::Switches {
            source: source.clone(),
            names: server_names.clone(),
        };
        if let Err(error) = account.apply(probe.account.as_ref(), change).await {
            source.verify_fallback(&access).await?;
            emit_driver_diagnostic(&DriverDiagnosticRecord {
                provider: DESCRIPTOR.provider_id(),
                provider_account_id: probe.account,
                kind: DriverDiagnosticKind::ToolServerSwitchOffsUnwritten,
                raw_wire_type: None,
                disposition_reason: "the process keeps these servers out in its launch settings"
                    .to_owned(),
                details: Map::from_iter([(
                    "outcome".to_owned(),
                    Value::from(sanitize_failure_chain(&error, FAILURE_TEXT_MAX_CODE_POINTS)),
                )]),
            });
            read.use_launch_exclusions = true;
        }
    } else {
        read.use_launch_exclusions = true;
    }
    if read.use_launch_exclusions {
        read.withheld_bindings.extend(off);
    }
    read.bindings = bindings;
    read.exclusions = server_names;
    Ok(read)
}

impl ClaudeSessionToolServers {
    fn take_declarations(
        &mut self,
        config: LaunchDeclarations,
        personal: &Path,
        bindings: &HashMap<McpServerName, McpServerBindingRef>,
        off: &mut Vec<McpServerBindingRef>,
    ) {
        let mut servers = config.local.unwrap_or_default();
        self.local_server_names = servers.keys().cloned().collect();
        if let Some(mut user) = config.user {
            // Command-line entries outrank .mcp.json. Never promote a user entry that
            // Claude Code reported as shadowed when it loaded this folder itself.
            let mut filtered = false;
            for binding in bindings.values() {
                if let McpServerBindingRef::Project { server_name, .. }
                | McpServerBindingRef::Local { server_name, .. }
                | McpServerBindingRef::Managed { server_name, .. } = binding
                {
                    filtered |= user.remove(server_name.as_str()).is_some();
                }
            }
            // Before a folder has a report, remove only the disabled user declaration.
            // A name-wide switch could also disable a project or managed server.
            off.retain(|binding| {
                if let McpServerBindingRef::User { server_name, .. } = binding
                    && !bindings.contains_key(server_name)
                    && user.remove(server_name.as_str()).is_some()
                {
                    self.withheld_bindings.push(binding.clone());
                    filtered = true;
                    return false;
                }
                true
            });
            if filtered {
                user.extend(servers);
                servers = user;
            } else {
                self.person_config = Some(sidekicks_platforms::wsl::process_path(personal).into());
            }
        }
        if !servers.is_empty() {
            self.project_servers = Some(ClaudeProjectToolServers {
                document: Map::from_iter([(MCP_SERVERS_MEMBER.to_owned(), Value::Object(servers))]),
            });
        }
    }
}

/// A missing list means no switches. A malformed list must not erase a previous exclusion.
pub(super) fn read_names(
    config: Option<&Value>,
    project_key: &str,
    member: &str,
) -> io::Result<Vec<String>> {
    let Some(mut entry) = config else {
        return Ok(Vec::new());
    };
    for key in [PROJECTS_MEMBER, project_key, member] {
        let object = entry
            .as_object()
            .ok_or_else(|| io::Error::other("invalid Claude Code project settings"))?;
        let Some(value) = object.get(key) else {
            return Ok(Vec::new());
        };
        entry = value;
    }
    Vec::<String>::deserialize(entry).map_err(io::Error::from)
}

/// Records a launch with external servers withheld after a failed switch read.
pub(crate) fn record_unread_switches(
    provider_account_id: Option<ProviderAccountId>,
    error: &(dyn Error + 'static),
) {
    emit_driver_diagnostic(&DriverDiagnosticRecord {
        provider: DESCRIPTOR.provider_id(),
        provider_account_id,
        kind: DriverDiagnosticKind::ToolServerConfigUnread,
        raw_wire_type: None,
        disposition_reason:
            "external tool servers were withheld because their switches could not be read"
                .to_owned(),
        details: Map::from_iter([(
            "cause".to_owned(),
            Value::from(sanitize_failure_chain(error, FAILURE_TEXT_MAX_CODE_POINTS)),
        )]),
    });
}
