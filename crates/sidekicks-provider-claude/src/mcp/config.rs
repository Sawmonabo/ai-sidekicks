//! The person's own MCP declarations and installed plugins, before the provider reports which
//! servers it loaded. Only a sign-in, resource request or guarded edit needs the original values.

use std::collections::BTreeMap;
use std::error::Error;
use std::io;
use std::path::{Path, PathBuf};

use serde::Deserialize;
use serde::de::{DeserializeOwned, IgnoredAny};
use serde_json::Value;
use sidekicks_contracts::mcp::server::config::McpServerConfigView;
use sidekicks_contracts::mcp::server::requests::McpRootReadFailureCause;
use sidekicks_contracts::mcp::server::{McpServerBindingRef, McpServerName};
use sidekicks_contracts::place::PlacedPath;
use sidekicks_contracts::plugin::PluginToken;
use sidekicks_ipc::redaction::RedactedError;
use sidekicks_platforms::is_path_gone;
use sidekicks_provider::driver::mcp_server::address::{McpSignInEndpoint, read_server_address};
use sidekicks_provider::driver::mcp_server::read::McpServerSignInSettings;
use sidekicks_provider::inbound_json::decode_inbound_json;
use sidekicks_std::file::bounded_read::{FileSnapshot, read_within_ceiling};

use self::root::read_claude_mcp_root;
use crate::DESCRIPTOR;
use crate::session::process::CLAUDE_OUTPUT_LINE_MAX_BYTES;
use crate::session::settings_file::{ClaudeSettingsReadError, read_settings_bytes};

mod compose;
mod edit;
mod entry;
mod launch_probe;
mod lock;
mod observe;
mod person;
mod project_key;
pub(crate) mod publication;
mod root;
mod session_tool_servers;
pub(crate) mod trust;
mod write;

pub(crate) use self::compose::{ENV_MEMBER, HEADERS_MEMBER, compose_claude_mcp_entry};
pub(crate) use self::entry::{ClaudeDeclaredEntry, ClaudePluginFolders, ClaudeServerEntryReader};
pub(crate) use self::launch_probe::ClaudeLaunchProbe;
pub(crate) use self::person::{
    ClaudePersonConfigFiles, ConfigFile, ConfigProfile, check_person_paths,
};
pub(crate) use self::session_tool_servers::{
    ClaudeProjectToolServers, list_claude_session_config_homes, read_claude_session_tool_servers,
    record_unread_switches,
};

/// The settings key naming a project's `.mcp.json` servers its sessions refuse.
pub(crate) const DISABLED_MCPJSON_SERVERS_KEY: &str = "disabledMcpjsonServers";
// A project's or a plugin's file of servers.
const SERVERS_FILE: &str = ".mcp.json";
// The `type` of an entry reached over a WebSocket, which only the read takes.
const WS_TYPE: &str = "ws";

/// The member of a Claude Code config file, a server file or a plugin's manifest that lists
/// servers by name.
pub(crate) const MCP_SERVERS_MEMBER: &str = "mcpServers";

/// The member of the person's config that holds each project's own settings, by the key
/// [`project_key::resolve_claude_config_project_key`] finds for its root.
pub(crate) const PROJECTS_MEMBER: &str = "projects";

/// The member of a project's entry in Claude Code's config listing the servers switched off for
/// the project.
pub(crate) const DISABLED_MCP_SERVERS_MEMBER: &str = "disabledMcpServers";

/// The member of a server entry naming the address an `http` or `sse` entry reaches.
pub(crate) const URL_MEMBER: &str = "url";

/// The member of a server entry naming the client its owner issued, through which Claude Code
/// signs in to the server itself.
pub(crate) const OAUTH_MEMBER: &str = "oauth";

/// The member of a server entry naming a program Claude Code runs for each request's headers.
pub(crate) const HEADERS_HELPER_MEMBER: &str = "headersHelper";

/// The `type` of an entry that starts a program, and the transport of an entry with no `type`.
pub(crate) const STDIO_TYPE: &str = "stdio";

/// The `type` of an entry reached over streamable HTTP.
pub(crate) const HTTP_TYPE: &str = "http";

/// The `type` of an entry reached over server-sent events.
pub(crate) const SSE_TYPE: &str = "sse";

// Claude Code's alias for `http` in a server entry's `type`.
const STREAMABLE_HTTP_TYPE: &str = "streamable-http";

/// `transport`, a server entry's `type`, as Claude Code reads it: `streamable-http` as `http`,
/// which Claude Code accepts in every server entry, and any other value as written.
pub(crate) fn normalize_transport_type(transport: Option<&str>) -> Option<&str> {
    match transport {
        Some(STREAMABLE_HTTP_TYPE) => Some(HTTP_TYPE),
        other => other,
    }
}

/// A remote entry's `oauth` member, read leniently: one that is no object reads as naming nothing.
pub(super) type ClaudeOAuthMember = Tolerated<ClaudeServerOAuth>;

/// What an entry's `oauth` member names for its sign-in, each member read on its own, so a
/// malformed one reads as absent and never drops the entry; `xaa` is not read. None of the members
/// is `${VAR}`-filled, as Claude Code fills none. It derives no `Debug`, so no value prints.
#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct ClaudeServerOAuth {
    #[serde(default)]
    client_id: Tolerated<String>,
    #[serde(default)]
    callback_port: Tolerated<u64>,
    #[serde(default)]
    scopes: Tolerated<String>,
    #[serde(default)]
    auth_server_metadata_url: Tolerated<String>,
}

/// One attached project root and the folder its files are read at on this computer.
#[derive(Clone, Debug)]
pub(crate) struct ClaudeMcpRoot {
    /// The root, with the distribution it is in;
    /// [`project_key::resolve_claude_config_project_key`] finds the key `.claude.json` files the
    /// project under from its path.
    pub(crate) root: PlacedPath,
    /// The folder the root's `.mcp.json` and settings files are read at.
    pub(crate) folder: PathBuf,
}

/// Where the read finds the person's Claude Code config and the files beside it.
pub(crate) struct ClaudeMcpConfigSources<'sources> {
    /// The person's own config files, absent if the profile was refused.
    pub(crate) person: Option<&'sources ClaudePersonConfigFiles>,
    /// Each plugin the terminal's config folder lists as installed, as its roots reader read them.
    pub(crate) installed_plugins: &'sources [InstalledPluginRoot],
    /// The attached project roots.
    pub(crate) roots: &'sources [ClaudeMcpRoot],
}

/// One server a Claude Code config declares: its binding, its declaration with every
/// credential-bearing value reduced to its name.
#[derive(Clone, Debug)]
pub(crate) struct ClaudeMcpServer {
    /// The binding.
    pub(crate) binding: McpServerBindingRef,
    /// The redacted declaration.
    pub(crate) config: McpServerConfigView,
    /// Whether the account's organization manages a connector's sign-in, as the organization's
    /// connector list reads it; `None` for every other server and where the list was not read.
    pub(crate) organization_managed: Option<bool>,
    /// The connector's own description where the account's list supplied it.
    pub(crate) description: Option<String>,
    /// The endpoint comparison and OAuth settings for a declared HTTP or SSE server.
    /// A status row alone cannot supply them.
    pub(crate) sign_in_settings: Option<McpServerSignInSettings>,
    /// The id of the plugin it was read from, `<name>@<marketplace>`, by which Claude Code's
    /// plugin list gives its verdict; `None` for every server no plugin declares.
    pub(crate) plugin_id: Option<String>,
}

/// What the read found at one attached root.
#[derive(Clone, Debug)]
pub(crate) struct ClaudeMcpRootConfig {
    /// The root.
    pub(crate) root: PlacedPath,
    /// The `local` servers `.claude.json` files under the root.
    pub(crate) local_servers: Vec<ClaudeMcpServer>,
    /// The `project` servers of the root's `.mcp.json`.
    pub(crate) project_servers: Vec<ClaudeMcpServer>,
    /// The person's current choices, absent when a switch list could not be checked.
    pub(crate) switches: Option<ClaudeProjectSwitches>,
    /// Whether the read took all of the root's config.
    pub(crate) read: ClaudeRootRead,
}

/// Switches from the person's profile apply independently of any process's status report.
#[derive(Clone, Debug)]
pub(crate) struct ClaudeProjectSwitches {
    /// Reported names switched off for this project, across scopes.
    pub(super) disabled: Vec<String>,
    /// Names rejected only in this project's `.mcp.json`.
    pub(super) rejected: Vec<String>,
}

/// Whether the read took all of a root's config, and where it did not, why where it knows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ClaudeRootRead {
    /// All of it.
    Whole,
    /// A project file could not be read or the provider did not answer for this root.
    Partial {
        /// The cause when access was explicitly denied.
        cause: Option<McpRootReadFailureCause>,
    },
}

/// The person's Claude Code MCP config as the read found it.
#[derive(Clone, Debug)]
pub(crate) struct ClaudeMcpConfigReading {
    /// The `user` servers.
    pub(crate) user_servers: Vec<ClaudeMcpServer>,
    /// The servers of the plugins installed in the terminal's config folder.
    pub(crate) plugin_servers: Vec<ClaudeMcpServer>,
    /// What the read found at each attached root, in the order the roots were given.
    pub(crate) roots: Vec<ClaudeMcpRootConfig>,
    /// Whether the person's `.claude.json` could not be read safely.
    pub(crate) is_person_config_refused: bool,
}

// A value the read takes when it has the shape it expects, and skips otherwise, so one malformed
// entry leaves the rest of the file read.
#[derive(Deserialize)]
#[serde(untagged)]
pub(super) enum Tolerated<T> {
    Read(T),
    Skipped(IgnoredAny),
}

// A file's `mcpServers` map, by server name.
type ClaudeServerMap = Tolerated<BTreeMap<String, Tolerated<ClaudeServerEntry>>>;

// A file holding servers under `mcpServers`: a project's or a plugin's `.mcp.json`, or a plugin's
// manifest.
#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ClaudeMcpServersFile {
    #[serde(default)]
    mcp_servers: ClaudeServerMap,
}

// One server entry. Environment and header values are skipped as they are read, so no value
// outlives the parse; the address is held only until it is stripped and folded. It derives no
// `Debug`, so nothing prints the address.
#[derive(Deserialize)]
#[expect(
    clippy::zero_sized_map_values,
    reason = "only the keys are read; each value is skipped unread so none outlives the parse"
)]
struct ClaudeServerEntry {
    #[serde(rename = "type", default)]
    transport: Option<String>,
    #[serde(default)]
    command: Option<String>,
    #[serde(default)]
    args: Option<Vec<String>>,
    #[serde(default)]
    env: Option<BTreeMap<String, IgnoredAny>>,
    #[serde(default)]
    url: Option<String>,
    #[serde(default)]
    headers: Option<BTreeMap<String, IgnoredAny>>,
    #[serde(default)]
    oauth: ClaudeOAuthMember,
}

// The terminal config folder's list of installed plugins, by plugin id (`<name>@<marketplace>`).
#[derive(Default, Deserialize)]
struct ClaudeInstalledPluginsFile {
    #[serde(default)]
    plugins: Tolerated<BTreeMap<String, Tolerated<Vec<Tolerated<ClaudeInstalledPlugin>>>>>,
}

// One install of a plugin.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ClaudeInstalledPlugin {
    install_path: PathBuf,
}

/// One plugin `installed_plugins.json` lists in the terminal config folder. It derives no
/// `Debug`, since its manifest carries values.
pub(crate) struct InstalledPluginRoot {
    /// The name its servers' bindings take.
    pub(crate) name: PluginToken,
    /// Its whole id, `<name>@<marketplace>`.
    pub(crate) id: String,
    /// The root of its first install.
    pub(crate) root: PathBuf,
    /// Its manifest, values included, parsed once for the read; `None` where it is missing,
    /// unreadable, not JSON or not a JSON object.
    pub(crate) manifest: Option<Value>,
}

/// Reads declarations independently so a failed file leaves the others available.
/// A refused file is named on the inventory even if Claude Code can report its servers.
pub(crate) async fn read_claude_mcp_config(
    sources: &ClaudeMcpConfigSources<'_>,
) -> ClaudeMcpConfigReading {
    let provider = DESCRIPTOR.provider_id();
    let mut projects = Vec::with_capacity(sources.roots.len());
    for root in sources.roots {
        projects.push(read_claude_mcp_root(root, &provider).await);
    }
    let plugin_servers = read_plugin_servers(sources.installed_plugins).await;
    // Check both switch lists and declarations from one bounded snapshot. Keep no
    // profile values across another file read.
    let person_read = match sources.person {
        Some(person) => read_present_file(&person.person_config)
            .await
            .and_then(|bytes| bytes.as_deref().map(decode_config).transpose()),
        None => Ok(None),
    };
    if let Err(error) = &person_read {
        tracing::warn!(
            error = &RedactedError::new(error) as &(dyn Error + 'static),
            "Claude Code's personal server declarations and switches could not be read"
        );
    }
    let is_person_config_refused = sources.person.is_none() || person_read.is_err();
    let config = person_read.as_ref().ok().and_then(Option::as_ref);
    let user_servers = personal_servers(config, |server_name| McpServerBindingRef::User {
        provider: provider.clone(),
        server_name,
    });
    let roots = projects
        .into_iter()
        .map(|(mut root, key)| {
            if !is_person_config_refused && let Some(key) = key {
                root.read_personal(&provider, &key, config);
            }
            if root.switches.is_none() && root.read == ClaudeRootRead::Whole {
                root.read = ClaudeRootRead::Partial { cause: None };
            }
            root
        })
        .collect();
    ClaudeMcpConfigReading {
        user_servers,
        plugin_servers,
        roots,
        is_person_config_refused,
    }
}

fn personal_servers(
    entry: Option<&Value>,
    bind: impl Fn(McpServerName) -> McpServerBindingRef,
) -> Vec<ClaudeMcpServer> {
    entry
        .and_then(|value| value.get(MCP_SERVERS_MEMBER))
        .and_then(|servers| ClaudeServerMap::deserialize(servers).ok())
        .map_or_default(|servers| read_servers(&servers, bind))
}

impl ClaudeOAuthMember {
    /// Capture the complete declaration before redaction. An unreadable
    /// comparison leaves the server visible without an actionable sign-in.
    pub(super) fn declared_sign_in(
        &self,
        url: &str,
    ) -> Option<(McpServerSignInSettings, Option<Vec<String>>)> {
        match McpSignInEndpoint::declared(url) {
            Ok(endpoint) => Some(self.read_sign_in(endpoint)),
            Err(error) => {
                tracing::warn!(
                    error = &RedactedError::new(&error) as &(dyn Error + 'static),
                    "could not identify the declared MCP sign-in address"
                );
                None
            }
        }
    }

    /// The sign-in settings and the scopes a remote entry with this member names: the client id,
    /// the callback Claude Code registers for a positive `callbackPort`
    /// (`http://localhost:<port>/callback`), the metadata address as written, and the space-split
    /// scopes, `None` where they name none. Every remote entry's settings ask for `offline_access`
    /// where the authorization server lists it, as Claude Code does.
    pub(super) fn read_sign_in(
        &self,
        declared_endpoint: McpSignInEndpoint,
    ) -> (McpServerSignInSettings, Option<Vec<String>>) {
        let absent = ClaudeServerOAuth::default();
        let oauth = self.read().unwrap_or(&absent);
        let settings = McpServerSignInSettings {
            declared_endpoint: Some(declared_endpoint),
            client_id: oauth.client_id.read().cloned(),
            callback_url: oauth
                .callback_port
                .read()
                .filter(|port| **port > 0)
                .map(|port| format!("http://localhost:{port}/callback")),
            authorization_server_metadata_url: oauth.auth_server_metadata_url.read().cloned(),
            asks_offline_access_where_listed: true,
        };
        let scopes = oauth.scopes.read().map(|scopes| {
            scopes
                .split_whitespace()
                .map(str::to_owned)
                .collect::<Vec<String>>()
        });
        (settings, scopes.filter(|scopes| !scopes.is_empty()))
    }
}

impl<T> Default for Tolerated<T> {
    fn default() -> Self {
        Self::Skipped(IgnoredAny)
    }
}

impl<T> Tolerated<T> {
    fn read(&self) -> Option<&T> {
        match self {
            Self::Read(value) => Some(value),
            Self::Skipped(_) => None,
        }
    }
}

// The value at `keys` in `value`, each key a member of the object before it; `None` where one is
// missing.
fn value_at<'value>(value: &'value Value, keys: &[impl AsRef<str>]) -> Option<&'value Value> {
    keys.iter()
        .try_fold(value, |value, key| value.get(key.as_ref()))
}

/// A JSON file read into `File`: `None` where the daemon cannot read it or it does not parse as
/// `File`. Fails on any other read failure.
pub(super) async fn read_json_file<File: DeserializeOwned>(
    path: &Path,
) -> Result<Option<File>, ClaudeSettingsReadError> {
    match read_json_file_reporting_refusal(path).await {
        Err(failure) if failure.kind() == io::ErrorKind::PermissionDenied => Ok(None),
        read => read.map_err(|failure| ClaudeSettingsReadError {
            path: path.to_path_buf(),
            failure,
        }),
    }
}

/// A JSON file read into `File` as [`read_json_file`] reads it, except that one the system
/// refused access to fails with `PermissionDenied`, for a read that names it.
pub(super) async fn read_json_file_reporting_refusal<File: DeserializeOwned>(
    path: &Path,
) -> io::Result<Option<File>> {
    Ok(read_present_file(path)
        .await?
        .and_then(|bytes| serde_json::from_str(&decode_inbound_json(&bytes)).ok()))
}

async fn read_checked_config(file: &ConfigFile) -> io::Result<Option<Value>> {
    read_checked_file(file, |bytes| decode_config(bytes).map(Some)).await
}

fn decode_config(bytes: &[u8]) -> io::Result<Value> {
    let bytes = bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(bytes);
    let config: Value = serde_json::from_slice(bytes)?;
    if !config.is_object() {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(config)
}

/// Open a profile at its checked target, keeping any other account's files out.
async fn read_checked_file<T: Send + 'static>(
    file: &ConfigFile,
    decode: impl FnOnce(&[u8]) -> io::Result<Option<T>> + Send + 'static,
) -> io::Result<Option<T>> {
    let checked = file.clone();
    read_within_ceiling(&file.file, move |path| {
        checked.verify_now()?;
        let snapshot =
            FileSnapshot::read_isolated(&checked.parent, path, CLAUDE_OUTPUT_LINE_MAX_BYTES)?;
        let config = match snapshot {
            Some(snapshot) => {
                let config = decode(&snapshot.bytes)?;
                if !snapshot.matches_isolated(&checked.parent, path)? {
                    return Err(io::ErrorKind::NotFound.into());
                }
                config
            }
            None => None,
        };
        checked.verify_now()?;
        Ok(config)
    })
    .await
}

// The bytes of the file at `path`, `None` where it is absent; fails on any other read failure.
async fn read_present_file(path: &Path) -> io::Result<Option<Vec<u8>>> {
    match read_settings_bytes(path).await {
        Ok(bytes) => Ok(Some(bytes)),
        Err(failure) if is_path_gone(&failure) => Ok(None),
        Err(failure) => Err(failure),
    }
}

/// A JSON file read into `File` as [`read_json_file_reporting_refusal`] reads it, any read
/// failure, a refused access among them, failing with the file's path.
pub(super) async fn read_json_file_naming_failure<File: DeserializeOwned>(
    path: &Path,
) -> Result<Option<File>, ClaudeSettingsReadError> {
    read_json_file_reporting_refusal(path)
        .await
        .map_err(|failure| ClaudeSettingsReadError {
            path: path.to_path_buf(),
            failure,
        })
}

/// Whether `error` is the system's refusal of access to its file.
pub(super) fn is_refused(error: &ClaudeSettingsReadError) -> bool {
    error.failure.kind() == io::ErrorKind::PermissionDenied
}

// One of a plugin's own JSON files read into `File`, as [`read_json_file`] reads one, except that
// any other read failure is logged at `warn` and reads as absent too: one plugin's file never
// fails the read, since Claude Code's own list reports that plugin.
pub(super) async fn read_plugin_file<File: DeserializeOwned>(path: &Path) -> Option<File> {
    read_json_file(path).await.unwrap_or_else(|error| {
        tracing::warn!(
            path = %path.display(),
            error = &error as &(dyn Error + 'static),
            "a plugin's file could not be read, so it reads as absent"
        );
        None
    })
}

// Keep a named declaration even if the driver has no form for its transport.
fn read_servers(
    servers: &ClaudeServerMap,
    bind: impl Fn(McpServerName) -> McpServerBindingRef,
) -> Vec<ClaudeMcpServer> {
    servers
        .read()
        .into_iter()
        .flatten()
        .filter_map(|(name, entry)| {
            let server_name = McpServerName::new(name.clone()).ok()?;
            let (config, sign_in_settings) = entry
                .read()
                .and_then(read_server_entry)
                .unwrap_or((McpServerConfigView::Unknown { enabled: None }, None));
            Some(ClaudeMcpServer {
                binding: bind(server_name),
                config,
                organization_managed: None,
                description: None,
                sign_in_settings,
                plugin_id: None,
            })
        })
        .collect()
}

// The redacted declaration of one entry and, for an `http` or `sse` entry, the
// sign-in settings its `oauth` member names; `None` for a transport the declaration view has no
// form for.
#[expect(
    clippy::zero_sized_map_values,
    reason = "only the keys are read; each value is skipped unread so none outlives the parse"
)]
fn read_server_entry(
    entry: &ClaudeServerEntry,
) -> Option<(McpServerConfigView, Option<McpServerSignInSettings>)> {
    let names = |map: &Option<BTreeMap<String, IgnoredAny>>| {
        map.as_ref().map(|map| map.keys().cloned().collect())
    };
    match normalize_transport_type(entry.transport.as_deref()) {
        None | Some(STDIO_TYPE) => {
            let command = entry.command.clone()?;
            let config = McpServerConfigView::Stdio {
                command,
                args: entry.args.clone(),
                env_var_names: names(&entry.env),
                enabled: None,
                required: None,
                startup_timeout_sec: None,
                tool_timeout_sec: None,
            };
            Some((config, None))
        }
        Some(transport @ (HTTP_TYPE | SSE_TYPE | WS_TYPE)) => {
            let declared = entry.url.as_deref()?;
            let address = read_server_address(declared);
            let url = address.stripped_url;
            let url_query_param_names =
                (!address.query_param_names.is_empty()).then_some(address.query_param_names);
            let header_names = names(&entry.headers);
            if transport == WS_TYPE {
                let config = McpServerConfigView::Ws {
                    url,
                    url_query_param_names,
                    header_names,
                };
                return Some((config, None));
            }
            let (sign_in_settings, oauth_scopes) = entry.oauth.declared_sign_in(declared).unzip();
            let oauth_scopes = oauth_scopes.flatten();
            let config = if transport == HTTP_TYPE {
                McpServerConfigView::Http {
                    url,
                    url_query_param_names,
                    header_names,
                    bearer_token_env_var: None,
                    env_http_headers: None,
                    oauth_scopes,
                    oauth_resource: None,
                    enabled: None,
                    required: None,
                    startup_timeout_sec: None,
                    tool_timeout_sec: None,
                }
            } else {
                McpServerConfigView::Sse {
                    url,
                    url_query_param_names,
                    header_names,
                    bearer_token_env_var: None,
                    env_http_headers: None,
                    oauth_scopes,
                    oauth_resource: None,
                    enabled: None,
                    required: None,
                    startup_timeout_sec: None,
                    tool_timeout_sec: None,
                }
            };
            Some((config, sign_in_settings))
        }
        Some(_) => Some((McpServerConfigView::Unknown { enabled: None }, None)),
    }
}

// The servers of each plugin in `installed_plugins`, those of the plugin's root `.mcp.json` then
// those its manifest declares inline, a name taken once and kept with the id of the plugin it was
// read from. Every plugin is read whether or not Claude Code loads it, and
// a `.mcp.json` that cannot be read declares nothing.
async fn read_plugin_servers(installed_plugins: &[InstalledPluginRoot]) -> Vec<ClaudeMcpServer> {
    let mut servers: Vec<ClaudeMcpServer> = Vec::new();
    for plugin in installed_plugins {
        let servers_file: Option<ClaudeMcpServersFile> =
            read_plugin_file(&plugin.root.join(SERVERS_FILE)).await;
        let inline = plugin
            .manifest
            .as_ref()
            .and_then(|manifest| ClaudeMcpServersFile::deserialize(manifest).ok());
        for file in [servers_file, inline].into_iter().flatten() {
            let read = read_servers(&file.mcp_servers, |server_name| {
                McpServerBindingRef::Plugin {
                    provider: DESCRIPTOR.provider_id(),
                    scope_ref: plugin.name.clone(),
                    server_name,
                }
            });
            for mut server in read {
                if !servers.iter().any(|kept| kept.binding == server.binding) {
                    server.plugin_id = Some(plugin.id.clone());
                    servers.push(server);
                }
            }
        }
    }
    servers
}

/// Each plugin `installed_plugins.json` lists in `plugin_home`, whether or not Claude Code loads
/// it, named as Claude Code names it in its servers' `plugin:<name>:<server>`: by its manifest's
/// string `name` where the manifest is a JSON object holding one the wire carries, else by its
/// id's part before the marketplace, which for a built-in npm marketplace id such as
/// `@team/db.tools@npm` is the scoped package name. Only a plugin no wire row can name, its id's
/// name part refused too, is left out. A manifest that cannot be read or is not a JSON object
/// declares no inline server, and the plugin stays; whether Claude Code loads the plugin is its own
/// list's verdict. Fails as `installed_plugins.json` cannot be read, a refused access among the
/// failures.
pub(crate) async fn read_installed_plugin_roots(
    plugin_home: &Path,
) -> Result<Vec<InstalledPluginRoot>, ClaudeSettingsReadError> {
    let installed: ClaudeInstalledPluginsFile =
        read_json_file_naming_failure(&plugin_home.join("plugins").join("installed_plugins.json"))
            .await?
            .unwrap_or_default();
    let mut plugins = Vec::new();
    for (plugin_id, installs) in installed.plugins.read().into_iter().flatten() {
        let Some(install) = installs
            .read()
            .and_then(|installs| installs.iter().find_map(Tolerated::read))
        else {
            continue;
        };
        let root = match sidekicks_platforms::distribution_of(plugin_home) {
            Some(mut location) => {
                location.linux_path = install.install_path.to_string_lossy().into_owned();
                location.windows_path()
            }
            None => install.install_path.clone(),
        };
        let manifest_file = root.join(".claude-plugin").join("plugin.json");
        let manifest = read_plugin_file::<Value>(&manifest_file)
            .await
            .filter(Value::is_object);
        let id_name = plugin_id
            .rsplit_once('@')
            .map_or(plugin_id.as_str(), |(name, _)| name);
        let Some(name) = manifest_name(manifest.as_ref())
            .and_then(|name| PluginToken::new(name.to_owned()).ok())
            .or_else(|| PluginToken::new(id_name.to_owned()).ok())
        else {
            continue;
        };
        plugins.push(InstalledPluginRoot {
            name,
            id: plugin_id.clone(),
            root,
            manifest,
        });
    }
    Ok(plugins)
}

// The string `name` a plugin's manifest holds, where it holds one.
fn manifest_name(manifest: Option<&Value>) -> Option<&str> {
    manifest?.get("name")?.as_str()
}

#[cfg(test)]
mod tests;
