//! Claude Code reads switches from the project entry of its own home. Keep the account copy in
//! sync without writing the person's config, and let the provider load its own project winners.

use std::collections::HashMap;
use std::error::Error;
use std::io;
use std::path::{Path, PathBuf};

use serde::Deserialize;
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
use sidekicks_provider::driver::mcp_server::write::McpServerWriteOutcome;
use sidekicks_std::file::real_location::resolve_real_location;

use super::edit::{ClaudeSwitchChange, edit_claude_project_switch_offs};
use super::launch_probe::ClaudeLaunchProbe;
use super::project_key::resolve_claude_config_project_key;
use super::{
    ClaudePersonConfigFiles, DISABLED_MCP_SERVERS_MEMBER, DISABLED_MCPJSON_SERVERS_KEY,
    MCP_SERVERS_MEMBER, PROJECTS_MEMBER, read_json_value,
};
use crate::DESCRIPTOR;
use crate::mcp::precedence::claude_reported_server_name;
use crate::session::establishment::spawn_sources::ClaudeSpawnSources;

/// The config a session process's start reads beside what Claude Code reads itself: the person's
/// own files and the account home's the process runs on.
pub(crate) struct ClaudeSessionConfigHomes {
    /// The person's own files.
    pub(crate) person: ClaudePersonConfigFiles,
    /// The files of the account home the process runs on, the person's own where it runs on none.
    pub(crate) own: ClaudePersonConfigFiles,
}

/// The files and settings for this start. Server declarations can contain credentials.
#[derive(Default)]
pub(crate) struct ClaudeSessionToolServers {
    /// The person's whole config where none of its user entries shadows a project winner.
    pub(crate) person_config: Option<PathBuf>,
    /// The local entries and any user entries that require a filtered file.
    pub(crate) project_servers: Option<ClaudeProjectToolServers>,
    /// Names passed as local entries, which Claude Code reports as dynamic.
    pub(crate) local_server_names: Vec<String>,
    /// The project-file servers the person rejected at this root.
    pub(crate) disabled_mcpjson_server_names: Vec<String>,
    /// User declarations withheld before Claude Code could report a winner at this root.
    pub(crate) withheld_users: Vec<String>,
    /// Names excluded in the process's settings when its config cannot hold the switches.
    pub(crate) launch_exclusions: Option<Vec<String>>,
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
pub(crate) async fn list_claude_session_config_homes(
    sources: &ClaudeSpawnSources,
    own_environment: &[(String, String)],
    guest: Option<&sidekicks_provider::wsl::GuestHome>,
) -> ClaudeSessionConfigHomes {
    if let Some(guest) = guest {
        return ClaudeSessionConfigHomes {
            person: ClaudePersonConfigFiles::in_distribution(guest, &guest.environment).await,
            own: ClaudePersonConfigFiles::in_distribution(guest, own_environment).await,
        };
    }
    let home = &sources.home_folder;
    ClaudeSessionConfigHomes {
        person: ClaudePersonConfigFiles::resolve(&sources.base_environment.snapshot(), home).await,
        own: ClaudePersonConfigFiles::resolve(own_environment, home).await,
    }
}

/// Reads every switch before touching the account copy. A failed read leaves it intact and
/// tells the launcher that it cannot safely load external servers.
pub(crate) async fn read_claude_session_tool_servers(
    homes: &ClaudeSessionConfigHomes,
    working_folder: &Path,
    status_sink: Option<&McpServerStatusProducer>,
    managed: bool,
    probe: ClaudeLaunchProbe<'_>,
) -> io::Result<ClaudeSessionToolServers> {
    let project_key = resolve_claude_config_project_key(&working_folder.to_string_lossy())
        .await
        .map_err(io::Error::other)?;
    let sink = status_sink.ok_or_else(|| io::Error::other("missing session server switches"))?;
    let mut off = sink
        .read_servers_off_for_runs()
        .await
        .map_err(io::Error::other)?;
    let session = sink.read_switch_offs().await;
    let personal = &homes.person.person_config;
    let own = &homes.own.person_config;
    let (person_file, account_file) =
        tokio::try_join!(resolve_real_location(personal), resolve_real_location(own))?;
    let shares_config = person_file == account_file;
    let mut read = ClaudeSessionToolServers::default();
    // A managed launch accepts no config arguments. A shared home reads its own files.
    let mut config =
        if !shares_config && (!managed || matches!(session, SessionSwitchOffs::Project)) {
            read_json_value(personal).await?
        } else {
            None
        };
    let mut server_names = match session {
        SessionSwitchOffs::Project => {
            read_names(config.as_ref(), &project_key, DISABLED_MCP_SERVERS_MEMBER)?
        }
        SessionSwitchOffs::Chat(names) => names
            .into_iter()
            .map(|name| name.as_str().to_owned())
            .collect(),
        SessionSwitchOffs::Unread => return Err(io::Error::other("unread chat switches")),
    };
    // Reports for this root can belong to another profile or worktree. A shared config
    // cannot withhold just the user declaration, so ask this launch's provider first.
    let bindings = if shares_config && !managed {
        probe
            .shared_bindings(
                &homes.own,
                working_folder,
                &project_key,
                sink.project_root(),
                &off,
                &server_names,
            )
            .await?
    } else {
        sink.resolved_server_bindings()
    };
    // A managed file excludes personal declarations. A user's app switch must never
    // disable an administrator's server or an admitted project server with that name.
    off.retain(|binding| {
        let McpServerBindingRef::User { server_name, .. } = binding else {
            return true;
        };
        !managed
            && bindings
                .get(server_name)
                .is_none_or(|current| current == binding)
    });
    if !managed && let Some(config) = config.as_mut() {
        read.disabled_mcpjson_server_names =
            read_names(Some(config), &project_key, DISABLED_MCPJSON_SERVERS_KEY)?;
        read.take_declarations(config, personal, &project_key, &bindings, &mut off);
    }
    for binding in off {
        let name = claude_reported_server_name(&binding);
        if !server_names.contains(&name) {
            server_names.push(name);
        }
    }
    if shares_config {
        read.launch_exclusions = Some(server_names);
    } else {
        let outcome = edit_claude_project_switch_offs(
            &account_file,
            &project_key,
            ClaudeSwitchChange::Mirror(&server_names),
        )
        .await;
        if !matches!(outcome, McpServerWriteOutcome::Applied { .. }) {
            emit_driver_diagnostic(&DriverDiagnosticRecord {
                provider: DESCRIPTOR.provider_id(),
                provider_account_id: probe.account,
                kind: DriverDiagnosticKind::ToolServerSwitchOffsUnwritten,
                raw_wire_type: None,
                disposition_reason: "the process keeps these servers out in its launch settings"
                    .to_owned(),
                details: Map::from_iter([
                    ("file".to_owned(), Value::from(own.to_string_lossy())),
                    ("outcome".to_owned(), Value::from(format!("{outcome:?}"))),
                ]),
            });
            read.launch_exclusions = Some(server_names);
        }
    }
    Ok(read)
}

impl ClaudeSessionToolServers {
    fn take_declarations(
        &mut self,
        config: &mut Value,
        personal: &Path,
        project_key: &str,
        bindings: &HashMap<McpServerName, McpServerBindingRef>,
        off: &mut Vec<McpServerBindingRef>,
    ) {
        let take_servers = |entry: &mut Value| {
            entry
                .get_mut(MCP_SERVERS_MEMBER)
                .and_then(Value::as_object_mut)
                .map(std::mem::take)
        };
        let local = config
            .get_mut(PROJECTS_MEMBER)
            .and_then(|projects| projects.get_mut(project_key))
            .and_then(take_servers);
        let mut servers = local.unwrap_or_default();
        self.local_server_names = servers.keys().cloned().collect();
        if let Some(mut user) = take_servers(config) {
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
                    self.withheld_users.push(server_name.as_str().to_owned());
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

/// Reads only the project's switch list. Missing files switch nothing off. Other failures
/// leave the caller without a safe list.
pub(crate) async fn read_claude_project_switch_offs(
    person_config: &Path,
    project_key: &str,
) -> io::Result<Vec<String>> {
    let config = read_json_value(person_config).await?;
    read_names(config.as_ref(), project_key, DISABLED_MCP_SERVERS_MEMBER)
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
