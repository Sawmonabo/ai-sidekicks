//! An organization's MCP servers for Claude Code: whether its administrator's MCP file is on this
//! computer and the entries it declares, and the servers a Claude Code process reports from it and
//! from the managed settings' `managedMcpServers`, a remote one served with its address's host
//! only. A `managedMcpServers` entry is kept whole as written, its headers included, for a probe
//! and a sign-in, only where the account's process reports it loaded; one Claude Code dropped
//! stays listed from the settings and is never sent. Where the file and the managed settings both
//! declare a name, Claude Code loads the file's entry, so one reader answers that entry for the
//! listing, the probe and the sign-in alike.

use std::collections::BTreeMap;
use std::io;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

use serde::Deserialize;
use serde_json::{Map, Value};
use sidekicks_contracts::mcp::server::config::McpServerConfigView;
use sidekicks_contracts::mcp::server::{McpServerBindingRef, McpServerName};
use sidekicks_provider::driver::mcp_server::address::{
    ServerAddressIdentity, ServerAddressReading, read_server_address,
};
use url::{Position, Url};

use crate::DESCRIPTOR;
use crate::mcp::config::{
    ClaudeMcpEndpoint, ClaudeMcpServer, ClaudeOAuthMember, MCP_SERVERS_MEMBER,
    normalize_transport_type, read_json_file,
};
use crate::mcp::machine_probe::variables::expand_remote_address;
use crate::session::transport::mcp_status::ClaudeMcpServerStatusRow;

/// The administrator's MCP file, whose entries a sign-in reads for its server's address and its
/// takeover, and whose presence makes Claude Code exit at startup when it is told to load only the
/// servers it is given or, on a workstation, is handed servers with `--mcp-config`.
const CLAUDE_MANAGED_MCP_FILE: &str = "managed-mcp.json";

/// The managed setting holding the organization's server entries by name.
pub(crate) const MANAGED_MCP_SERVERS_SETTING: &str = "managedMcpServers";

// The source, or scope where a row sends no source, of an `mcp_status` row Claude Code loaded
// from `managedMcpServers`.
const MANAGED_SETTINGS_SOURCE: &str = "managed";

// The source, or scope, of a row Claude Code loaded from the administrator's MCP file.
const MANAGED_MCP_FILE_SOURCE: &str = "enterprise";

/// An organization's servers as one account's process reports them: each one's declaration, and
/// each `managedMcpServers` entry the process loaded, as written, its whole address, headers and
/// `oauth` included. It derives no `Debug`, so no entry's values print.
pub(crate) struct ClaudeOrganizationServers {
    /// The servers, a remote one served with its address's host only.
    pub(crate) servers: Vec<ClaudeMcpServer>,
    /// Each `managedMcpServers` entry the process loaded, as written, by its server's name.
    pub(crate) entries: BTreeMap<McpServerName, Map<String, Value>>,
}

/// An organization server's entry as Claude Code loads it, by where it is declared.
pub(crate) enum ClaudeManagedEntry {
    /// The administrator's MCP file's entry, whose `${VAR}` Claude Code fills when it loads it.
    McpFile(Map<String, Value>),
    /// An account's `managedMcpServers` entry, which Claude Code loads as written.
    ManagedSettings(Map<String, Value>),
}

impl ClaudeManagedEntry {
    /// The entry's members, wherever it is declared.
    pub(crate) fn into_members(self) -> Map<String, Value> {
        match self {
            Self::McpFile(entry) | Self::ManagedSettings(entry) => entry,
        }
    }
}

// An organization's server entry as a listing reads it: a `managedMcpServers` entry as
// `get_settings` reports it, whose `type` Claude Code reads as `http` or `sse`, `streamable-http`
// as `http`, and loads one only at an `https:` address that names no program, no environment and
// no headers program; or an entry of the administrator's MCP file, which may also name a program.
#[derive(Deserialize)]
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

/// The entry of the organization's server `server_name` as Claude Code loads it: the one
/// `file_servers`, the administrator's MCP file's servers, declares by that name, else the one
/// `organization_entries` answers, an account's `managedMcpServers` entry, which is awaited only
/// where the file does not declare the name. A file entry of no object form reads as none. Fails
/// as `organization_entries` fails.
pub(crate) async fn read_managed_entry<E>(
    file_servers: Option<&Map<String, Value>>,
    server_name: &McpServerName,
    organization_entries: impl Future<Output = Result<Option<Map<String, Value>>, E>>,
) -> Result<Option<ClaudeManagedEntry>, E> {
    match file_servers.and_then(|servers| servers.get(server_name.as_str())) {
        Some(Value::Object(entry)) => Ok(Some(ClaudeManagedEntry::McpFile(entry.clone()))),
        Some(
            Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_) | Value::Array(_),
        ) => Ok(None),
        None => Ok(organization_entries
            .await?
            .map(ClaudeManagedEntry::ManagedSettings)),
    }
}

/// Lists each organization server among `servers` that `file_servers`, the administrator's MCP
/// file's servers, declares from that file's entry as [`read_managed_entry`] answers it, whole:
/// its transport, its address with its `${VAR}` filled from `environment`, as Claude Code fills
/// it in that file, its program and its `oauth`. Any other server, or one whose entry is of no
/// form a declaration reads, stays as listed.
pub(crate) async fn take_managed_entries(
    servers: &mut [ClaudeMcpServer],
    file_servers: Option<&Map<String, Value>>,
    environment: &[(String, String)],
) {
    for server in servers {
        let McpServerBindingRef::Managed { server_name, .. } = &server.binding else {
            continue;
        };
        // A managed settings entry is already listed as Claude Code loads it, so none is asked.
        let no_settings_entry = std::future::ready(Ok::<_, std::convert::Infallible>(None));
        let Ok(Some(ClaudeManagedEntry::McpFile(entry))) =
            read_managed_entry(file_servers, server_name, no_settings_entry).await
        else {
            continue;
        };
        let Ok(entry) = ClaudeManagedServerEntry::deserialize(Value::Object(entry)) else {
            continue;
        };
        let address = entry
            .url
            .as_deref()
            .map(|url| read_server_address(&expand_remote_address(url, environment)));
        let program = entry
            .command
            .map(|command| (command, entry.args.unwrap_or_default()));
        if let Some(entry_server) = managed_server(
            server_name.as_str(),
            entry.transport.as_deref(),
            address,
            program,
            Some(&entry.oauth),
        ) {
            *server = entry_server;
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
    for (name, written, entry) in read_managed_server_entries(effective_settings) {
        let address = entry.url.as_deref().map(read_server_address);
        if let Some(server) = managed_server(
            name,
            entry.transport.as_deref(),
            address,
            None,
            Some(&entry.oauth),
        ) {
            if let (McpServerBindingRef::Managed { server_name, .. }, Some(written)) =
                (&server.binding, written.as_object())
                && is_loaded_from_managed_settings(rows, name)
            {
                entries.insert(server_name.clone(), written.clone());
            }
            push_unlisted(&mut servers, server);
        }
    }
    for row in rows {
        if !is_organization_row(row) {
            continue;
        }
        let (Some(name), Some(config)) = (row.name.as_deref(), row.config.as_ref()) else {
            continue;
        };
        let program = config
            .command
            .clone()
            .map(|command| (command, config.args.clone().unwrap_or_default()));
        let address = config.address.as_ref().map(copy_address);
        // A row reports no `oauth`, so it names no sign-in settings of its own.
        if let Some(server) =
            managed_server(name, config.transport.as_deref(), address, program, None)
        {
            push_unlisted(&mut servers, server);
        }
    }
    ClaudeOrganizationServers { servers, entries }
}

/// Whether `row`, an `mcp_status` row, reports one of the organization's servers: a `managed` or
/// an `enterprise` one.
pub(crate) fn is_organization_row(row: &ClaudeMcpServerStatusRow) -> bool {
    matches!(
        row.origin(),
        Some(MANAGED_SETTINGS_SOURCE | MANAGED_MCP_FILE_SOURCE)
    )
}

// Whether `rows` report the server `name` loaded from `managedMcpServers`: a row of that name
// whose source is `managed`. A row of the administrator's MCP file, whose entry wins a shared
// name, or of any other scope, means the settings' entry did not load.
fn is_loaded_from_managed_settings(rows: &[ClaudeMcpServerStatusRow], name: &str) -> bool {
    rows.iter().any(|row| {
        row.name.as_deref() == Some(name) && row.origin() == Some(MANAGED_SETTINGS_SOURCE)
    })
}

/// The name and folded whole address of each `managedMcpServers` entry in `effective_settings`,
/// a `get_settings` reply's merged settings, that names an address that parses.
pub(crate) fn read_organization_addresses(
    effective_settings: Option<&Value>,
) -> Vec<(String, ServerAddressIdentity)> {
    read_managed_server_entries(effective_settings)
        .filter_map(|(name, _, entry)| {
            let identity = read_server_address(entry.url.as_deref()?).identity?;
            Some((name.clone(), identity))
        })
        .collect()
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
        .filter_map(|(name, entry)| {
            Some((
                name,
                entry,
                ClaudeManagedServerEntry::deserialize(entry).ok()?,
            ))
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
// for a name that is no server name, or a transport with no declaration form.
fn managed_server(
    name: &str,
    transport: Option<&str>,
    address: Option<ServerAddressReading>,
    program: Option<(String, Vec<String>)>,
    oauth: Option<&ClaudeOAuthMember>,
) -> Option<ClaudeMcpServer> {
    let server_name = McpServerName::new(name.to_owned()).ok()?;
    let transport = normalize_transport_type(transport);
    let (config, endpoint, sign_in_settings) = match (transport, address, program) {
        (Some("ws"), Some(address), _) => (
            remote_server_view("ws", address_host(&address.stripped_url), None, None)?,
            address.identity.map(ClaudeMcpEndpoint::Address),
            None,
        ),
        (Some(transport @ ("http" | "sse")), Some(address), _) => {
            let (sign_in_settings, oauth_scopes) =
                oauth.map(ClaudeOAuthMember::read_sign_in).unzip();
            (
                remote_server_view(
                    transport,
                    address_host(&address.stripped_url),
                    None,
                    oauth_scopes.flatten(),
                )?,
                address.identity.map(ClaudeMcpEndpoint::Address),
                sign_in_settings,
            )
        }
        (None | Some("stdio"), _, Some((command, args))) => (
            McpServerConfigView::Stdio {
                command: command.clone(),
                args: Some(args.clone()),
                env_var_names: None,
                enabled: None,
                required: None,
                startup_timeout_sec: None,
                tool_timeout_sec: None,
            },
            Some(ClaudeMcpEndpoint::Command { command, args }),
            None,
        ),
        _ => return None,
    };
    Some(ClaudeMcpServer {
        binding: McpServerBindingRef::Managed {
            provider: DESCRIPTOR.provider_id(),
            server_name,
        },
        config,
        endpoint,
        organization_managed: None,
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
    use crate::mcp::machine_probe::sent_entry::compose_tool_server_entry;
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
