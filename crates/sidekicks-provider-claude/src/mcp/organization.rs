//! Organization declarations from the administrator's file and the account's effective
//! settings. Only the entries Claude Code reports loading may supply a connection.

use std::collections::BTreeMap;
use std::io;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

use serde::Deserialize;
use serde_json::{Map, Value};
use sidekicks_contracts::mcp::server::config::McpServerConfigView;
use sidekicks_contracts::mcp::server::{McpServerBindingRef, McpServerName};
use sidekicks_provider::driver::mcp_server::address::{ServerAddressReading, read_server_address};
use url::{Position, Url};

use crate::DESCRIPTOR;
use crate::mcp::config::publication::digest;
use crate::mcp::config::{
    ClaudeDeclaredEntry, ClaudeMcpServer, ClaudeOAuthMember, HTTP_TYPE, MCP_SERVERS_MEMBER,
    SSE_TYPE, normalize_transport_type, read_json_file,
};
use crate::session::transport::mcp_status::ClaudeMcpServerStatusRow;

/// The administrator's MCP file, whose entries a sign-in reads for its server's address and its
/// takeover, and whose presence makes Claude Code exit at startup when it is told to load only the
/// servers it is given or, on a workstation, is handed servers with `--mcp-config`.
const CLAUDE_MANAGED_MCP_FILE: &str = "managed-mcp.json";

/// The managed setting holding the organization's server entries by name.
pub(crate) const MANAGED_MCP_SERVERS_SETTING: &str = "managedMcpServers";

/// The source, or scope where a row sends no source, of an `mcp_status` row Claude Code loaded
/// from `managedMcpServers`.
pub(crate) const MANAGED_SETTINGS_SOURCE: &str = "managed";

// The source, or scope, of a row Claude Code loaded from the administrator's MCP file.
const MANAGED_MCP_FILE_SOURCE: &str = "enterprise";

/// An organization's servers as one account's process reports them: each one's declaration, and
/// each `managedMcpServers` entry the process loaded, as written, its whole address, headers and
/// `oauth` included. It derives no `Debug`, so no entry's values print.
#[derive(Clone)]
pub(crate) struct ClaudeOrganizationServers {
    /// The servers, a remote one served with its address's host only.
    pub(crate) servers: Vec<ClaudeMcpServer>,
    /// Each `managedMcpServers` entry the process loaded, as written, by its server's name.
    pub(crate) entries: BTreeMap<McpServerName, Map<String, Value>>,
    // A status row identifies the source Claude loaded, even when it masks the entry.
    loaded: BTreeMap<McpServerName, ManagedStatus>,
}

/// Keep the transport evidence even when the status lacks enough detail for a config view.
#[derive(Clone, Copy, Debug)]
pub(super) struct ManagedStatus {
    /// The source Claude reported loading.
    pub(super) source: ManagedSource,
    may_be_remote: bool,
}

/// Which organization source actually supplied the loaded row.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ManagedSource {
    /// Administrator's file on the executing host.
    File,
    /// Effective settings from the account's process.
    Settings,
}

impl ManagedSource {
    /// Source reported by the process, including a scope-only status row.
    pub(super) fn of(row: &ClaudeMcpServerStatusRow) -> Option<Self> {
        match row.origin()? {
            MANAGED_MCP_FILE_SOURCE => Some(Self::File),
            MANAGED_SETTINGS_SOURCE => Some(Self::Settings),
            _ => None,
        }
    }

    /// The administrator file wins a duplicate name in either reply order.
    pub(super) fn record(
        self,
        loaded: &mut BTreeMap<McpServerName, ManagedStatus>,
        name: McpServerName,
        row: &ClaudeMcpServerStatusRow,
    ) {
        let status = ManagedStatus {
            source: self,
            may_be_remote: permits_remote_transport(row, None),
        };
        match self {
            Self::File => {
                loaded.insert(name, status);
            }
            Self::Settings => {
                loaded.entry(name).or_insert(status);
            }
        }
    }

    /// Select the complete entry from the actual administrator file at this location.
    pub(super) fn file_entry<'a>(
        name: &McpServerName,
        file: Option<&'a Map<String, Value>>,
    ) -> LoadedEntry<'a> {
        LoadedEntry {
            source: Self::File,
            may_be_remote: false,
            entry: file
                .and_then(|file| file.get(name.as_str()))
                .and_then(Value::as_object),
        }
    }
}

/// A status can omit its config. Reject explicit evidence of another transport
/// even where there isn't enough information to display a program or address.
pub(super) fn permits_remote_transport(
    row: &ClaudeMcpServerStatusRow,
    expected: Option<&str>,
) -> bool {
    let remote = |transport: Option<&str>| match normalize_transport_type(transport) {
        None => true,
        Some(kind @ (HTTP_TYPE | SSE_TYPE)) => expected.is_none_or(|expected| kind == expected),
        Some(_) => false,
    };
    remote(row.transport.as_deref())
        && row.config.as_ref().is_none_or(|config| {
            config.command.is_none()
                && config.connector_id.is_none()
                && remote(config.transport.as_deref())
        })
}

/// Only compare a distribution's effective settings with the approved source.
/// No settings or credentials are kept in a session's load report.
pub(super) fn settings_revisions(settings: &Value) -> BTreeMap<McpServerName, blake3::Hash> {
    settings
        .get(MANAGED_MCP_SERVERS_SETTING)
        .and_then(Value::as_object)
        .into_iter()
        .flatten()
        .filter_map(|(name, raw)| {
            let entry = LoadedEntry {
                source: ManagedSource::Settings,
                may_be_remote: false,
                entry: raw.as_object(),
            };
            Some((McpServerName::new(name.clone()).ok()?, entry.revision()?))
        })
        .collect()
}

impl ClaudeOrganizationServers {
    /// A probe can describe only the entry selected for this account.
    pub(super) fn loaded_row(&self, name: &McpServerName, row: &ClaudeMcpServerStatusRow) -> bool {
        row.name.as_deref() == Some(name.as_str())
            && self
                .loaded
                .get(name)
                .is_some_and(|status| ManagedSource::of(row) == Some(status.source))
    }

    /// A loaded row can authorize only the source named by Claude. Never fall back
    /// to a same-name server from another source or use the status row as an entry.
    pub(super) fn loaded_entry<'a>(
        &'a self,
        name: &McpServerName,
        file: Option<&'a Map<String, Value>>,
    ) -> Option<LoadedEntry<'a>> {
        let status = self.loaded.get(name)?;
        let entry = match status.source {
            ManagedSource::File => ManagedSource::file_entry(name, file).entry,
            ManagedSource::Settings => self.entries.get(name),
        };
        Some(LoadedEntry {
            source: status.source,
            may_be_remote: status.may_be_remote,
            entry,
        })
    }
}

/// The entry can be unavailable even though the account reported this server.
pub(super) struct LoadedEntry<'a> {
    /// The authority the account actually loaded, even beside a same-name entry.
    pub(super) source: ManagedSource,
    may_be_remote: bool,
    entry: Option<&'a Map<String, Value>>,
}

impl LoadedEntry<'_> {
    /// A status without its declaration can protect a previous grant only.
    pub(super) fn may_have_remote_grant(&self) -> bool {
        self.entry.is_none() && self.may_be_remote
    }

    /// Copy only the selected entry, never a provider's masked status or another account's config.
    pub(super) fn declaration(&self) -> Option<ClaudeDeclaredEntry> {
        Some(ClaudeDeclaredEntry {
            entry: Value::Object(self.entry?.clone()),
            plugin_folders: None,
        })
    }

    /// Bind a launch to the whole declaration, including headers and program environment.
    pub(super) fn revision(&self) -> Option<blake3::Hash> {
        let mut hash = blake3::Hasher::new();
        hash.update(match self.source {
            ManagedSource::File => MANAGED_MCP_FILE_SOURCE.as_bytes(),
            ManagedSource::Settings => MANAGED_SETTINGS_SOURCE.as_bytes(),
        });
        hash.update(&digest(self.entry)?);
        Some(hash.finalize())
    }
}

// The server declarations an administrator's file or managed settings can carry.
#[derive(Default, Deserialize)]
struct ClaudeManagedServerEntry {
    #[serde(rename = "type", default)]
    transport: Option<String>,
    #[serde(default)]
    url: Option<String>,
    #[serde(default)]
    command: Option<String>,
    #[serde(default)]
    args: Option<Vec<String>>,
    #[serde(default)]
    oauth: ClaudeOAuthMember,
}

/// Whether Claude Code can read an administrator's MCP file in `managed_settings_folder`, the
/// folder it reads its managed settings from; `false` where the system has none. Only the file's
/// presence is checked, never its contents: a parse that disagreed with Claude Code's own would
/// fail toward the startup exit.
pub(crate) async fn has_readable_managed_mcp_file(managed_settings_folder: Option<&Path>) -> bool {
    match managed_settings_folder {
        Some(folder) => open_managed_mcp_file(folder).await.is_ok(),
        None => false,
    }
}

/// The administrator's MCP file as a reader of its servers finds it.
pub(crate) enum ClaudeManagedMcpFile {
    /// Claude Code reads no such file: the system has no managed folder, or the file does not open.
    Absent,
    /// The system refused access to the file, which Claude Code then starts without, as without it.
    Refused,
    /// Its servers, by name, each entry as the administrator wrote it with its `${VAR}` unfilled.
    Servers(Map<String, Value>),
}

/// The servers of the administrator's MCP file in `managed_settings_folder`, as
/// [`read_managed_mcp_file`] reads them; `None` where Claude Code reads no such file.
pub(crate) async fn read_managed_mcp_servers(
    managed_settings_folder: Option<&Path>,
) -> Option<Map<String, Value>> {
    match read_managed_mcp_file(managed_settings_folder).await {
        ClaudeManagedMcpFile::Servers(servers) => Some(servers),
        ClaudeManagedMcpFile::Absent | ClaudeManagedMcpFile::Refused => None,
    }
}

/// The administrator's MCP file in `managed_settings_folder`, its readability and a refusal read
/// from one open: `Absent` where Claude Code can read no such file, `Refused` where the system
/// refused access to it, and no servers where the file does not parse, does not read once opened,
/// as a folder of its name does, or lists none, since it is still deployed. A file that does not
/// read is logged once per daemon life.
pub(crate) async fn read_managed_mcp_file(
    managed_settings_folder: Option<&Path>,
) -> ClaudeManagedMcpFile {
    static IS_UNREAD_FILE_LOGGED: AtomicBool = AtomicBool::new(false);
    let Some(folder) = managed_settings_folder else {
        return ClaudeManagedMcpFile::Absent;
    };
    match open_managed_mcp_file(folder).await {
        Ok(_file) => {}
        Err(failure) if failure.kind() == io::ErrorKind::PermissionDenied => {
            return ClaudeManagedMcpFile::Refused;
        }
        Err(_failure) => return ClaudeManagedMcpFile::Absent,
    }
    let file: Option<Map<String, Value>> = match read_json_file(
        &folder.join(CLAUDE_MANAGED_MCP_FILE),
    )
    .await
    {
        Ok(file) => file,
        Err(error) => {
            if !IS_UNREAD_FILE_LOGGED.swap(true, Ordering::Relaxed) {
                tracing::warn!(
                    error = &error as &(dyn std::error::Error + 'static),
                    "the administrator's MCP file did not read; it is read as listing no servers"
                );
            }
            None
        }
    };
    let servers = match file.and_then(|mut file| file.remove(MCP_SERVERS_MEMBER)) {
        Some(Value::Object(servers)) => servers,
        Some(
            Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_) | Value::Array(_),
        )
        | None => Map::new(),
    };
    ClaudeManagedMcpFile::Servers(servers)
}

// The open of the administrator's MCP file in the managed settings folder `folder`.
async fn open_managed_mcp_file(folder: &Path) -> io::Result<tokio::fs::File> {
    tokio::fs::File::open(folder.join(CLAUDE_MANAGED_MCP_FILE)).await
}

/// Adds the administrator's declarations even when the account's process reported no row.
/// A managed settings entry Claude Code selected remains authoritative.
pub(crate) fn add_file_declarations(
    account: &mut crate::mcp::precedence::ClaudeMcpAccountServers,
    file: &Map<String, Value>,
) {
    for (name, raw) in file {
        let entry = ClaudeManagedServerEntry::deserialize(raw).unwrap_or_default();
        let address = entry.url.as_deref().map(read_server_address);
        let program = entry
            .command
            .map(|command| (command, entry.args.unwrap_or_default()));
        if let Some(server) = managed_server(
            name,
            entry.transport.as_deref(),
            address,
            program,
            entry.url.as_deref().map(|url| (&entry.oauth, url)),
        ) && account
            .organization
            .loaded
            .get(server.binding.server_name())
            .is_none_or(|status| status.source != ManagedSource::Settings)
        {
            if let Some(existing) = account
                .organization
                .servers
                .iter_mut()
                .find(|item| item.binding == server.binding)
            {
                *existing = server;
            } else {
                account.organization.servers.push(server);
            }
        }
    }
}

/// The organization's servers among `rows`, an account's `mcp_status` rows, and in
/// `effective_settings`, its `get_settings` reply's merged settings: each `managedMcpServers`
/// entry, then each `managed` or `enterprise` row of a name not yet listed, so an entry Claude
/// Code reports both ways is listed once, by the settings' whole address. A `managedMcpServers`
/// entry is kept as written only where `rows` report Claude Code loaded it, by a row of its name
/// whose source, or scope where it sends none, is `managed`: Claude Code reports a row's address
/// cut short and its headers not at all, and an entry it dropped stays listed, unsent.
pub(crate) fn read_claude_organization_servers(
    rows: &[ClaudeMcpServerStatusRow],
    effective_settings: Option<&Value>,
) -> ClaudeOrganizationServers {
    let mut servers: Vec<ClaudeMcpServer> = Vec::new();
    let mut entries = BTreeMap::new();
    let mut loaded = BTreeMap::new();
    for row in rows {
        let Some(source) = ManagedSource::of(row) else {
            continue;
        };
        let Some(name) = row
            .name
            .as_ref()
            .and_then(|name| McpServerName::new(name.clone()).ok())
        else {
            continue;
        };
        source.record(&mut loaded, name, row);
    }
    for (name, written, entry) in read_managed_server_entries(effective_settings) {
        let address = entry.url.as_deref().map(read_server_address);
        if let Some(server) = managed_server(
            name,
            entry.transport.as_deref(),
            address,
            entry
                .command
                .map(|command| (command, entry.args.unwrap_or_default())),
            entry.url.as_deref().map(|url| (&entry.oauth, url)),
        ) {
            let server_name = server.binding.server_name();
            match loaded.get(server_name).map(|status| status.source) {
                Some(ManagedSource::File) => continue,
                Some(ManagedSource::Settings) => {
                    if let Some(written) = written.as_object() {
                        entries.insert(server_name.clone(), written.clone());
                    }
                }
                None => {}
            }
            push_unlisted(&mut servers, server);
        }
    }
    let mut organization = ClaudeOrganizationServers {
        servers,
        entries,
        loaded,
    };
    for row in rows {
        let Some(name) = row
            .name
            .as_ref()
            .and_then(|name| McpServerName::new(name.clone()).ok())
        else {
            continue;
        };
        if !organization.loaded_row(&name, row) {
            continue;
        }
        let config = row.config.as_ref();
        let program = config.and_then(|config| {
            config
                .command
                .clone()
                .map(|command| (command, config.args.clone().unwrap_or_default()))
        });
        let address = config
            .and_then(|config| config.address.as_ref())
            .map(copy_address);
        // A row reports no `oauth`, so it names no sign-in settings of its own.
        if let Some(server) = managed_server(
            name.as_str(),
            config
                .and_then(|config| config.transport.as_deref())
                .or(row.transport.as_deref()),
            address,
            program,
            None,
        ) {
            push_unlisted(&mut organization.servers, server);
        }
    }
    organization
}

/// Whether `row`, an `mcp_status` row, reports one of the organization's servers: a `managed` or
/// an `enterprise` one.
pub(crate) fn is_organization_row(row: &ClaudeMcpServerStatusRow) -> bool {
    ManagedSource::of(row).is_some()
}

// Each `managedMcpServers` entry in `effective_settings` that reads as a server entry, by name,
// with the entry as written.
fn read_managed_server_entries(
    effective_settings: Option<&Value>,
) -> impl Iterator<Item = (&String, &Value, ClaudeManagedServerEntry)> {
    effective_settings
        .and_then(|settings| settings.get(MANAGED_MCP_SERVERS_SETTING))
        .and_then(Value::as_object)
        .into_iter()
        .flatten()
        .map(|(name, entry)| {
            (
                name,
                entry,
                ClaudeManagedServerEntry::deserialize(entry).unwrap_or_default(),
            )
        })
}

/// The declaration of a remote server reached over `transport`, `http`, `sse` or `ws`, at `url`,
/// with the names of the query parameters stripped from it and, for `http` and `sse`, the
/// `oauth_scopes` its entry asks for; `None` for any other transport.
pub(crate) fn remote_server_view(
    transport: &str,
    url: String,
    url_query_param_names: Option<Vec<String>>,
    oauth_scopes: Option<Vec<String>>,
) -> Option<McpServerConfigView> {
    Some(match transport {
        "http" => McpServerConfigView::Http {
            url,
            url_query_param_names,
            header_names: None,
            bearer_token_env_var: None,
            env_http_headers: None,
            oauth_scopes,
            oauth_resource: None,
            enabled: None,
            required: None,
            startup_timeout_sec: None,
            tool_timeout_sec: None,
        },
        "sse" => McpServerConfigView::Sse {
            url,
            url_query_param_names,
            header_names: None,
            bearer_token_env_var: None,
            env_http_headers: None,
            oauth_scopes,
            oauth_resource: None,
            enabled: None,
            required: None,
            startup_timeout_sec: None,
            tool_timeout_sec: None,
        },
        "ws" => McpServerConfigView::Ws {
            url,
            url_query_param_names,
            header_names: None,
        },
        _ => return None,
    })
}

// One organization server named `name`: a remote one served with its address's host alone and
// the sign-in settings and scopes `oauth` names, none where it is `None` as a row's is, or a
// program with its command and arguments, its `transport` read as Claude Code reads it. `None`
// for a name the wire cannot carry.
fn managed_server(
    name: &str,
    transport: Option<&str>,
    address: Option<ServerAddressReading>,
    program: Option<(String, Vec<String>)>,
    oauth: Option<(&ClaudeOAuthMember, &str)>,
) -> Option<ClaudeMcpServer> {
    let server_name = McpServerName::new(name.to_owned()).ok()?;
    let transport = normalize_transport_type(transport);
    let (config, sign_in_settings) = match (transport, address, program) {
        (Some("ws"), Some(address), _) => (
            remote_server_view("ws", address_host(&address.stripped_url), None, None)?,
            None,
        ),
        (Some(transport @ ("http" | "sse")), Some(address), _) => {
            let (sign_in_settings, oauth_scopes) = oauth
                .and_then(|(member, url)| member.declared_sign_in(url))
                .unzip();
            (
                remote_server_view(
                    transport,
                    address_host(&address.stripped_url),
                    None,
                    oauth_scopes.flatten(),
                )?,
                sign_in_settings,
            )
        }
        (None | Some("stdio"), _, Some((command, args))) => (
            McpServerConfigView::Stdio {
                command,
                args: Some(args),
                env_var_names: None,
                enabled: None,
                required: None,
                startup_timeout_sec: None,
                tool_timeout_sec: None,
            },
            None,
        ),
        _ => (McpServerConfigView::Unknown { enabled: None }, None),
    };
    Some(ClaudeMcpServer {
        binding: McpServerBindingRef::Managed {
            provider: DESCRIPTOR.provider_id(),
            server_name,
        },
        config,
        organization_managed: None,
        description: None,
        sign_in_settings,
        plugin_id: None,
    })
}

// The host of a stripped address, with its port where it names one; empty where the address does
// not parse, as one holding a `${VAR}` host does.
fn address_host(stripped_url: &str) -> String {
    Url::parse(stripped_url)
        .ok()
        .filter(Url::has_host)
        .map_or_default(|url| url[Position::BeforeHost..Position::AfterPort].to_owned())
}

// A row's address, copied so the server built from it owns it.
fn copy_address(address: &ServerAddressReading) -> ServerAddressReading {
    ServerAddressReading {
        stripped_url: address.stripped_url.clone(),
        query_param_names: address.query_param_names.clone(),
        identity: address.identity.clone(),
    }
}

fn push_unlisted(servers: &mut Vec<ClaudeMcpServer>, server: ClaudeMcpServer) {
    if !servers
        .iter()
        .any(|listed| listed.binding == server.binding)
    {
        servers.push(server);
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};
    use sidekicks_contracts::mcp::server::McpServerName;
    use sidekicks_contracts::mcp::server::config::McpServerConfigView;

    use super::read_claude_organization_servers;
    use crate::mcp::sent_entry::compose_tool_server_entry;
    use crate::session::transport::control::ClaudeToolServerEntry;
    use crate::session::transport::mcp_status::ClaudeMcpServerStatusRow;

    // Only an entry the account's process reports loading from the managed settings is kept to
    // send, its headers and Claude Code's `streamable-http` alias included, while the listing still
    // holds every entry. Killed by entries kept from `get_settings` alone (`dropped`), by any
    // organization row counted (`shadowed`), by any row of the name counted (`personal`), and by
    // the alias dropped.
    #[test]
    fn an_organization_entry_is_sent_only_where_the_accounts_process_loaded_it() {
        let settings = json!({ "managedMcpServers": {
            "loaded": {
                "type": "http",
                "url": "https://loaded.example.com/mcp",
                "headers": { "X-Records-Key": "records-key" }
            },
            "alias": { "type": "streamable-http", "url": "https://alias.example.com/mcp" },
            "dropped": { "type": "http", "url": "https://dropped.example.com/mcp" },
            "shadowed": { "type": "http", "url": "https://shadowed.example.com/mcp" },
            "personal": { "type": "http", "url": "https://personal.example.com/mcp" }
        } });
        let rows: Vec<ClaudeMcpServerStatusRow> = serde_json::from_value(json!([
            { "name": "loaded", "status": "connected", "scope": "managed" },
            { "name": "alias", "status": "connected", "scope": "managed" },
            { "name": "shadowed", "status": "connected", "scope": "enterprise" },
            { "name": "personal", "status": "connected", "scope": "user" }
        ]))
        .expect("the test's rows read");

        let organization = read_claude_organization_servers(&rows, Some(&settings));

        let kept: Vec<&str> = organization
            .entries
            .keys()
            .map(McpServerName::as_str)
            .collect();
        assert_eq!(kept, ["alias", "loaded"]);
        let entry = |name: &str| {
            organization
                .entries
                .iter()
                .find(|(server_name, _entry)| server_name.as_str() == name)
                .map(|(_server_name, entry)| Value::Object(entry.clone()))
                .expect("the entry is kept")
        };
        let Some(ClaudeToolServerEntry::Http { url, .. }) =
            compose_tool_server_entry(entry("alias"))
        else {
            panic!("the alias entry sends as an http server");
        };
        assert_eq!(url, "https://alias.example.com/mcp");
        assert_eq!(entry("loaded")["headers"]["X-Records-Key"], "records-key");
        let listed = |name: &str| {
            organization
                .servers
                .iter()
                .find(|server| server.binding.server_name().as_str() == name)
                .map(|server| &server.config)
        };
        assert!(
            matches!(
                listed("alias"),
                Some(McpServerConfigView::Http { url, .. }) if url == "alias.example.com"
            ),
            "the alias entry lists as an http server at its host: {:?}",
            listed("alias")
        );
        assert!(listed("dropped").is_some(), "a dropped entry stays listed");
    }
}
