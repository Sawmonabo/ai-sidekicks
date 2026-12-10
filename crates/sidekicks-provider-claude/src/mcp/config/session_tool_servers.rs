//! What a session process's start hands Claude Code of the person's own tool servers, which a
//! process on an account home never reads itself: the person's config file whole where it holds an
//! `mcpServers` object, the working folder's own servers from it as written, and the project
//! `.mcp.json` names kept out at start, as the person's files and every other account home's list
//! them; and the servers the person switched off for the project, which the start mirrors into
//! the account home the process runs on, so Claude Code starts none of them and a switch on in the
//! session works in place. Claude Code honors the lists of the home the process runs on and of the
//! project's own settings itself. A file that cannot be read or written, or is not JSON, changes
//! nothing and is recorded as a driver diagnostic; nothing here fails the start.

use std::error::Error;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::Deserialize;
use serde_json::{Map, Value};
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_ipc::redaction::sanitize_failure_chain;
use sidekicks_provider::driver::diagnostics::{
    DriverDiagnosticKind, DriverDiagnosticRecord, emit_driver_diagnostic,
};
use sidekicks_provider::driver::mcp_server::status::FAILURE_TEXT_MAX_CODE_POINTS;
use sidekicks_provider::driver::mcp_server::write::McpServerWriteOutcome;

use super::edit::edit_claude_project_switch_offs;
use super::project_key::resolve_claude_config_project_key;
use super::{
    ClaudePersonConfigFile, ClaudePersonConfigFiles, DISABLED_MCPJSON_SERVERS_KEY,
    MCP_SERVERS_MEMBER, PROJECTS_MEMBER, read_json_value, read_raw_names, read_raw_setting_names,
};
use crate::DESCRIPTOR;
use crate::mcp::resolve_account_config_files;
use crate::session::establishment::spawn_sources::ClaudeSpawnSources;

/// The longest the mirror of the person's switch-offs waits for Claude Code's lock on the account
/// home's config.
const SWITCH_OFF_MIRROR_WAIT: Duration = Duration::from_secs(5);

/// The config a session process's start reads beside what Claude Code reads itself: the person's
/// own files, the account home's the process runs on, and every other account home's.
pub(crate) struct ClaudeSessionConfigHomes {
    /// The person's own files.
    pub(crate) person: ClaudePersonConfigFiles,
    /// The files of the account home the process runs on, the person's own where it runs on none.
    pub(crate) own: ClaudePersonConfigFiles,
    /// The files of every account home but the one the process runs on.
    pub(crate) other_accounts: Vec<ClaudePersonConfigFiles>,
}

/// What a session process starts with of the person's tool servers. It derives no `Debug`, since
/// the project's servers carry values.
pub(crate) struct ClaudeSessionToolServers {
    /// The person's own config file, handed over whole where it holds an `mcpServers` object.
    pub(crate) person_config: Option<PathBuf>,
    /// The working folder's own servers in the person's config.
    pub(crate) project_servers: Option<ClaudeProjectToolServers>,
    /// The servers the person's config switches off for the project, as Claude Code wrote them,
    /// with the project's key; `None` where the key or the person's config could not be read.
    pub(crate) switch_offs: Option<ClaudeProjectSwitchOffs>,
    /// The project `.mcp.json` names kept out, as Claude Code wrote them: the person's config's
    /// own list for the project, then the person's and each other account home's settings'.
    pub(crate) disabled_mcpjson_server_names: Vec<String>,
}

/// The servers the person switched off for one project, by the project's key in Claude Code's
/// config, the main checkout's root.
pub(crate) struct ClaudeProjectSwitchOffs {
    project_key: String,
    server_names: Vec<String>,
}

/// The working folder's own servers from the person's config, as written, values and secrets
/// included, ready to be handed over in a file of their own. It derives no `Debug`.
pub(crate) struct ClaudeProjectToolServers {
    // `{"mcpServers": <the project's servers>}`.
    document: Map<String, Value>,
}

impl ClaudeProjectToolServers {
    /// The document Claude Code reads them from with `--mcp-config`.
    pub(crate) fn to_document(&self) -> Vec<u8> {
        serde_json::to_vec(&self.document).expect("a JSON object always serializes")
    }
}

/// The person's config files, as the daemon's own environment names them, and the files of every
/// account home of the provider's but the one a process started in `own_environment` reads. The
/// accounts that cannot be listed or resolved are recorded and left out; an account that is gone,
/// or whose home is, has no files.
pub(crate) async fn list_claude_session_config_homes(
    sources: &ClaudeSpawnSources,
    own_environment: &[(String, String)],
) -> ClaudeSessionConfigHomes {
    let home = &sources.home_folder;
    let person = ClaudePersonConfigFiles::resolve(&sources.base_environment, home).await;
    let own = ClaudePersonConfigFiles::resolve(own_environment, home).await;
    let mut other_accounts = Vec::new();
    let listed = match sources.ports.provider_account_registry.require_port() {
        Ok(registry) => registry
            .list(Some(DESCRIPTOR.provider_id()))
            .await
            .map_err(|error| Box::new(error) as Box<dyn Error + Send + Sync>),
        Err(error) => Err(Box::new(error) as Box<dyn Error + Send + Sync>),
    };
    match listed {
        Ok(accounts) => {
            for account in accounts {
                match resolve_account_config_files(sources, &account.account_id).await {
                    Ok(Some((files, _environment))) if files.person_config != own.person_config => {
                        other_accounts.push(files);
                    }
                    Ok(_own_or_gone) => {}
                    Err(error) => record_unread("an account's home", &error),
                }
            }
        }
        Err(error) => record_unread("the provider's accounts", &*error),
    }
    ClaudeSessionConfigHomes {
        person,
        own,
        other_accounts,
    }
}

/// Reads what a session process started in `working_folder` takes from `homes`: the person's
/// config file where it holds an `mcpServers` object, the folder's own servers in it, the servers
/// the person switched off for the project, and the `.mcp.json` names kept out. A file that is
/// absent adds nothing; one that cannot be read, is not JSON or is not of Claude Code's config's
/// shape, and a folder whose project key cannot be worked out, are recorded and add nothing.
pub(crate) async fn read_claude_session_tool_servers(
    homes: &ClaudeSessionConfigHomes,
    working_folder: &Path,
) -> ClaudeSessionToolServers {
    let mut read = ClaudeSessionToolServers {
        person_config: None,
        project_servers: None,
        switch_offs: None,
        disabled_mcpjson_server_names: Vec::new(),
    };
    let project_key =
        match resolve_claude_config_project_key(&working_folder.to_string_lossy()).await {
            Ok(project_key) => Some(project_key),
            Err(error) => {
                record_unread(&error.path.to_string_lossy(), &error);
                None
            }
        };
    let person_config = match read_json_value(&homes.person.person_config).await {
        Ok(config) => Some(config),
        Err(error) => {
            record_unread(&homes.person.person_config.to_string_lossy(), &error);
            None
        }
    };
    // An absent config switches nothing off.
    if let (Some(None), Some(project_key)) = (&person_config, &project_key) {
        read.switch_offs = Some(ClaudeProjectSwitchOffs {
            project_key: project_key.clone(),
            server_names: Vec::new(),
        });
    }
    if let Some(Some(mut config)) = person_config {
        if config.get(MCP_SERVERS_MEMBER).is_some_and(Value::is_object) {
            read.person_config = Some(homes.person.person_config.clone());
        }
        if let Some(project_key) = &project_key {
            match ClaudePersonConfigFile::deserialize(&config) {
                Ok(file) => {
                    let project = file.project(project_key);
                    read.switch_offs = Some(ClaudeProjectSwitchOffs {
                        project_key: project_key.clone(),
                        server_names: switched_off_names(&file, project_key),
                    });
                    if let Some(project) = project {
                        read.disabled_mcpjson_server_names =
                            read_raw_names(&project.disabled_mcpjson_servers);
                    }
                }
                Err(error) => {
                    record_unread(&homes.person.person_config.to_string_lossy(), &error);
                }
            }
            let project_servers = config
                .get_mut(PROJECTS_MEMBER)
                .and_then(|projects| projects.get_mut(project_key.as_str()))
                .and_then(|project| project.get_mut(MCP_SERVERS_MEMBER))
                .map(Value::take)
                .filter(Value::is_object);
            read.project_servers = project_servers.map(|servers| ClaudeProjectToolServers {
                document: Map::from_iter([(MCP_SERVERS_MEMBER.to_owned(), servers)]),
            });
        }
    }
    for files in std::iter::once(&homes.person).chain(&homes.other_accounts) {
        if let Some(Value::Object(settings)) = read_reported(&files.user_settings).await {
            read.disabled_mcpjson_server_names
                .extend(read_raw_setting_names(
                    &settings,
                    DISABLED_MCPJSON_SERVERS_KEY,
                ));
        }
    }
    read
}

/// The servers the person's config at `person_config` switches off for the project `project_key`,
/// as Claude Code wrote them; none where the file is absent. Fails as the file cannot be read, is
/// not JSON, or is not a config Claude Code writes.
pub(crate) async fn read_claude_project_switch_offs(
    person_config: &Path,
    project_key: &str,
) -> io::Result<Vec<String>> {
    let Some(config) = read_json_value(person_config).await? else {
        return Ok(Vec::new());
    };
    let file = ClaudePersonConfigFile::deserialize(&config)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    Ok(switched_off_names(&file, project_key))
}

/// Makes the list of servers switched off for the project in the config of the account home the
/// process runs on, `homes`' own, equal to the person's own list `switch_offs`, writing only that
/// list, so Claude Code starts none of them and its own switch on in the session works in place.
/// Nothing is written where the process runs on the person's own config; a write that does not
/// land is recorded under `provider_account_id`, the account the process runs on, and the process
/// starts with the home's own list.
pub(crate) async fn mirror_claude_switch_offs(
    homes: &ClaudeSessionConfigHomes,
    switch_offs: &ClaudeProjectSwitchOffs,
    provider_account_id: Option<ProviderAccountId>,
) {
    let own_config = &homes.own.person_config;
    if *own_config == homes.person.person_config {
        return;
    }
    let outcome = edit_claude_project_switch_offs(
        own_config,
        &switch_offs.project_key,
        &switch_offs.server_names,
        tokio::time::Instant::now() + SWITCH_OFF_MIRROR_WAIT,
    )
    .await;
    if let McpServerWriteOutcome::Applied { .. } = outcome {
        return;
    }
    emit_driver_diagnostic(&DriverDiagnosticRecord {
        provider: DESCRIPTOR.provider_id(),
        provider_account_id,
        kind: DriverDiagnosticKind::ToolServerSwitchOffsUnwritten,
        raw_wire_type: None,
        disposition_reason: "the session's process starts with its account home's own switch-offs"
            .to_owned(),
        details: Map::from_iter([
            ("file".to_owned(), Value::from(own_config.to_string_lossy())),
            ("outcome".to_owned(), Value::from(format!("{outcome:?}"))),
        ]),
    });
}

// The servers `file`, the person's config, switches off for the project `project_key`.
fn switched_off_names(file: &ClaudePersonConfigFile, project_key: &str) -> Vec<String> {
    file.project(project_key)
        .map_or_default(|project| read_raw_names(&project.disabled_mcp_servers))
}

// The JSON file at `path`, `None` where it is absent, or recorded and `None` where it cannot be
// read or is not JSON.
async fn read_reported(path: &Path) -> Option<Value> {
    read_json_value(path).await.unwrap_or_else(|error| {
        record_unread(&path.to_string_lossy(), &error);
        None
    })
}

// Records that `source` could not be read for a session process's start, which goes on without it.
fn record_unread(source: &str, error: &(dyn Error + 'static)) {
    emit_driver_diagnostic(&DriverDiagnosticRecord {
        provider: DESCRIPTOR.provider_id(),
        provider_account_id: None,
        kind: DriverDiagnosticKind::ToolServerConfigUnread,
        raw_wire_type: None,
        disposition_reason: "the session's process starts without the tool servers or switch-offs \
                             it holds"
            .to_owned(),
        details: Map::from_iter([
            ("source".to_owned(), Value::from(source)),
            (
                "cause".to_owned(),
                Value::from(sanitize_failure_chain(error, FAILURE_TEXT_MAX_CODE_POINTS)),
            ),
        ]),
    });
}
