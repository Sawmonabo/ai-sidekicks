//! The read of the person's own Claude Code MCP config: the user and per-project servers in
//! `.claude.json`, each attached root's `.mcp.json`, the servers of every plugin the daemon's
//! terminal config folder lists as installed, whether or not Claude Code loads it, the per-project names kept
//! out of a root or switched off there, and the allow and deny lists. Every credential-bearing
//! value is dropped at the read: a declaration keeps names only, and a remote address is held
//! whole only in memory, for the duplicate match. Whether Claude Code loads a plugin is its own
//! verdict, which no read here decides. The one read that keeps values takes a single server's
//! entry for the probe that sends it, which drops it once sent. Beside the read sit the observe,
//! compose, guarded edit and write of one server's entry in the person's own config, which keep
//! values only in memory.

use std::collections::BTreeMap;
use std::error::Error;
use std::io;
use std::path::{Path, PathBuf};

use serde::Deserialize;
use serde::de::{DeserializeOwned, IgnoredAny};
use serde_json::{Map, Value};
use sidekicks_contracts::mcp::server::config::McpServerConfigView;
use sidekicks_contracts::mcp::server::requests::McpRootReadFailureCause;
use sidekicks_contracts::mcp::server::{McpServerBindingRef, McpServerName};
use sidekicks_contracts::place::PlacedPath;
use sidekicks_contracts::plugin::PluginToken;
use sidekicks_platforms::PathRules;
use sidekicks_provider::driver::mcp_server::address::{ServerAddressIdentity, read_server_address};
use sidekicks_provider::driver::mcp_server::read::{McpServerPolicy, McpServerSignInSettings};
use sidekicks_provider::inbound_json::decode_inbound_json;
use sidekicks_std::missing_entry::is_gone;

use self::policy::read_server_policy;
use self::root::read_claude_mcp_root;
use crate::DESCRIPTOR;
use crate::account::credentials::CUSTOM_SIGN_IN_HOST_VARIABLE;
use crate::session::rules::{CLAUDE_USER_SETTINGS_FILE, compose_claude_tool_server_name};
use crate::session::settings_file::{
    ClaudeSettingsReadError, find_claude_setting, list_managed_settings_files,
    read_claude_settings_file,
};
use crate::spawn::environment::{ClaudeConfigPlaces, claude_configured_places};

mod compose;
mod edit;
mod entry;
mod lock;
mod observe;
mod policy;
mod project_key;
mod root;
mod session_tool_servers;
pub(crate) mod trust;
mod write;

pub(crate) use self::compose::compose_claude_mcp_entry;
pub(crate) use self::entry::{ClaudeDeclaredEntry, ClaudePluginFolders, ClaudeServerEntryReader};
pub(crate) use self::project_key::resolve_claude_config_project_key;
pub(crate) use self::session_tool_servers::{
    ClaudeProjectToolServers, list_claude_session_config_homes, mirror_claude_switch_offs,
    read_claude_project_switch_offs, read_claude_session_tool_servers,
};

// The settings key naming a project's `.mcp.json` servers its sessions refuse.
const DISABLED_MCPJSON_SERVERS_KEY: &str = "disabledMcpjsonServers";
// The stem of the person's own config file, `.claude<suffix>.json`, which holds the `user` and
// per-project servers.
const PERSON_CONFIG_FILE_STEM: &str = ".claude";
// The suffix the config file takes where Claude Code's sign-in moves to a custom host.
const CUSTOM_SIGN_IN_CONFIG_SUFFIX: &str = "-custom-oauth";
// The legacy config file in the config folder, read in place of `.claude.json` where it holds
// anything.
const LEGACY_PERSON_CONFIG_FILE: &str = ".config.json";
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

/// Where the person's own Claude Code config sits: `.claude.json` and `settings.json` in the
/// folder `CLAUDE_CONFIG_DIR` names where the person's environment sets it, as Claude Code reads
/// them, else `.claude.json` in the home folder and `settings.json` in its `.claude` folder; the
/// config file is `.claude-custom-oauth.json` where the environment sets
/// `CLAUDE_CODE_CUSTOM_OAUTH_URL`, and a non-empty legacy `.config.json` in that config folder is
/// read in place of either.
#[derive(Clone, Debug)]
pub(crate) struct ClaudePersonConfigFiles {
    /// The file of the `user` and per-project servers.
    pub(crate) person_config: PathBuf,
    /// The user settings file.
    pub(crate) user_settings: PathBuf,
}

/// Where the read finds the person's Claude Code config and the files beside it.
pub(crate) struct ClaudeMcpConfigSources<'sources> {
    /// The person's own config files.
    pub(crate) person: &'sources ClaudePersonConfigFiles,
    /// The folder of the administrator's managed settings; `None` where the system has none.
    pub(crate) managed_settings_folder: Option<&'sources Path>,
    /// Each plugin the terminal's config folder lists as installed, as its roots reader read them.
    pub(crate) installed_plugins: &'sources [InstalledPluginRoot],
    /// The attached project roots.
    pub(crate) roots: &'sources [ClaudeMcpRoot],
}

/// One server a Claude Code config declares: its binding, its declaration with every
/// credential-bearing value reduced to its name, and what Claude Code's duplicate match compares
/// it by, held only in memory.
#[derive(Clone, Debug)]
pub(crate) struct ClaudeMcpServer {
    /// The binding.
    pub(crate) binding: McpServerBindingRef,
    /// The redacted declaration.
    pub(crate) config: McpServerConfigView,
    /// What it is matched by; `None` for an address that does not parse, which matches nothing.
    pub(crate) endpoint: Option<ClaudeMcpEndpoint>,
    /// Whether the account's organization manages a connector's sign-in, as the organization's
    /// connector list reads it; `None` for every other server and where the list was not read.
    pub(crate) organization_managed: Option<bool>,
    /// The sign-in settings its entry's `oauth` member names, for an `http` or `sse` server
    /// signed in to at its address; `None` for a program, a WebSocket server and a connector.
    pub(crate) sign_in_settings: Option<McpServerSignInSettings>,
    /// The id of the plugin it was read from, `<name>@<marketplace>`, by which Claude Code's
    /// plugin list gives its verdict; `None` for every server no plugin declares.
    pub(crate) plugin_id: Option<String>,
}

/// What Claude Code compares a plugin's server or a connector by to find that it duplicates a
/// server ranked above it: its folded whole address, or its command and arguments.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ClaudeMcpEndpoint {
    /// A remote server's folded address.
    Address(ServerAddressIdentity),
    /// A program's command and arguments.
    Command {
        /// The program.
        command: String,
        /// Its arguments.
        args: Vec<String>,
    },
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
    /// The names of `.mcp.json` servers the root's sessions refuse: `disabledMcpjsonServers`
    /// across the user, project, project-local and managed settings and the root's entry in
    /// `.claude.json`. Every other `.mcp.json` server loads, approved or not, since a session's
    /// processes run non-interactively with the project settings source on.
    pub(crate) kept_out_server_names: Vec<McpServerName>,
    /// The names Claude Code's own per-project switch turns off at the root.
    pub(crate) switched_off_server_names: Vec<McpServerName>,
    /// Whether the read took all of the root's config.
    pub(crate) read: ClaudeRootRead,
}

/// Whether the read took all of a root's config, and where it did not, why where it knows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ClaudeRootRead {
    /// All of it.
    Whole,
    /// Part of it: the root's key in `.claude.json` could not be worked out, or the system refused
    /// access to its `.mcp.json`, which reads as holding no servers.
    Partial {
        /// `NoAccess` where the system refused access to the key's folder or to the `.mcp.json`;
        /// `None` where the key failed for another reason.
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
    /// Each plugin installed in the terminal's config folder, as Claude Code loads it from its root.
    pub(crate) plugin_roots: Vec<ClaudePluginRoot>,
    /// What the read found at each attached root, in the order the roots were given.
    pub(crate) roots: Vec<ClaudeMcpRootConfig>,
    /// The allow and deny lists of the user and managed settings.
    pub(crate) server_policy: McpServerPolicy,
    /// Whether the system refused access to the person's `.claude.json`, so no `user` or `local`
    /// server is read.
    pub(crate) is_person_config_refused: bool,
}

/// One plugin installed in the terminal's config folder and the name Claude Code loads it under from
/// its install root with `--plugin-dir-no-mcp`, which its `system/init` frame names it by.
#[derive(Clone, Debug)]
pub(crate) struct ClaudePluginRoot {
    /// The plugin's name in its servers' bindings.
    pub(crate) name: PluginToken,
    /// Its install root.
    pub(crate) root: PathBuf,
    /// The name Claude Code loads it under from that root: the string `name` of its manifest
    /// where that is an object holding one, else the root's folder name, which can differ from
    /// the name the binding takes.
    pub(crate) loaded_name: String,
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

// A list of server names.
type ClaudeNameList = Tolerated<Vec<Tolerated<String>>>;

// The parts of `.claude.json` the read takes; Claude Code keeps much else there.
#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ClaudePersonConfigFile {
    #[serde(default)]
    mcp_servers: ClaudeServerMap,
    #[serde(default)]
    projects: Tolerated<BTreeMap<String, Tolerated<ClaudeProjectEntry>>>,
}

// One project's entry in `.claude.json`, keyed by its root.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
#[expect(
    clippy::struct_field_names,
    reason = "the fields name the file's own members"
)]
struct ClaudeProjectEntry {
    #[serde(default)]
    mcp_servers: ClaudeServerMap,
    #[serde(default)]
    disabled_mcp_servers: ClaudeNameList,
    #[serde(default)]
    disabled_mcpjson_servers: ClaudeNameList,
}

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

/// One plugin `installed_plugins.json` lists in the terminal config folder. It derives no `Debug`, since its
/// manifest carries values.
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

impl ClaudePersonConfigFiles {
    /// The person's files as a Claude Code process started in `environment` on `home` reads them,
    /// in the folder `CLAUDE_CONFIG_DIR` names, else in `home`: the config file as Claude Code
    /// picks it, a non-empty `.config.json` in the config folder over the `.claude.json` beside
    /// it, which takes the custom sign-in suffix where `CLAUDE_CODE_CUSTOM_OAUTH_URL` holds
    /// anything.
    pub(crate) async fn resolve(environment: &[(String, String)], home: &Path) -> Self {
        let places = claude_configured_places(environment, PathRules::NATIVE)
            .unwrap_or_else(|| ClaudeConfigPlaces::in_home(home.to_path_buf()));
        Self::resolve_in(environment, places).await
    }

    async fn resolve_in(environment: &[(String, String)], places: ClaudeConfigPlaces) -> Self {
        let suffix = PathRules::NATIVE
            .environment_value(environment, CUSTOM_SIGN_IN_HOST_VARIABLE)
            .filter(|host| !host.is_empty())
            .map_or("", |_host| CUSTOM_SIGN_IN_CONFIG_SUFFIX);
        let person_config_file = format!("{PERSON_CONFIG_FILE_STEM}{suffix}.json");
        let ClaudeConfigPlaces {
            config_folder,
            config_file_folder,
        } = places;
        let person_config = config_file_folder.join(&person_config_file);
        let legacy_config = config_folder.join(LEGACY_PERSON_CONFIG_FILE);
        let is_legacy_read = tokio::fs::metadata(&legacy_config)
            .await
            .is_ok_and(|metadata| metadata.is_file() && metadata.len() > 0);
        Self {
            person_config: if is_legacy_read {
                legacy_config
            } else {
                person_config
            },
            user_settings: config_folder.join(CLAUDE_USER_SETTINGS_FILE),
        }
    }
}

/// Reads the person's Claude Code MCP config from `sources`. A file that is absent, not the
/// daemon's to read or not JSON of the expected shape declares nothing; a `.claude.json` the
/// system refused access to declares nothing and is marked refused, since its `user` and `local`
/// servers are unread; a root whose key in `.claude.json` cannot be worked out, or whose
/// `.mcp.json` the system refused access to, is read as [`read_claude_mcp_root`] reads it and
/// marked read in part. Fails with the path and the system's error on any other read failure.
pub(crate) async fn read_claude_mcp_config(
    sources: &ClaudeMcpConfigSources<'_>,
) -> Result<ClaudeMcpConfigReading, ClaudeSettingsReadError> {
    let provider = DESCRIPTOR.provider_id();
    let read_person_config =
        read_json_file_naming_failure::<ClaudePersonConfigFile>(&sources.person.person_config);
    let (person_config, is_person_config_refused) = match read_person_config.await {
        Ok(file) => (file.unwrap_or_default(), false),
        // Logged at `debug`: the list names the refused file, and it is read on each read.
        Err(error) if is_refused(&error) => {
            tracing::debug!(
                error = &error as &(dyn Error + 'static),
                "the person's Claude Code config was refused access, so it declares no server"
            );
            (ClaudePersonConfigFile::default(), true)
        }
        Err(error) => return Err(error),
    };
    let user_settings = read_settings(&sources.person.user_settings).await?;
    let managed_settings = match sources.managed_settings_folder {
        Some(folder) => read_managed_settings(folder).await?,
        None => Vec::new(),
    };
    let person_wide_kept_out: Vec<McpServerName> = user_settings
        .iter()
        .chain(&managed_settings)
        .flat_map(|settings| read_setting_names(settings, DISABLED_MCPJSON_SERVERS_KEY))
        .collect();

    let user_servers = read_servers(&person_config.mcp_servers, |server_name| {
        McpServerBindingRef::User {
            provider: provider.clone(),
            server_name,
        }
    });
    let projects = person_config.projects.read();
    let mut roots = Vec::with_capacity(sources.roots.len());
    for root in sources.roots {
        roots.push(read_claude_mcp_root(root, &provider, projects, &person_wide_kept_out).await?);
    }

    let (plugin_servers, plugin_roots) = read_plugin_servers(sources.installed_plugins).await;
    Ok(ClaudeMcpConfigReading {
        user_servers,
        plugin_servers,
        plugin_roots,
        roots,
        server_policy: read_server_policy(user_settings.as_ref(), &managed_settings),
        is_person_config_refused,
    })
}

impl ClaudeOAuthMember {
    /// The sign-in settings and the scopes a remote entry with this member names: the client id,
    /// the callback Claude Code registers for a positive `callbackPort`
    /// (`http://localhost:<port>/callback`), the metadata address as written, and the space-split
    /// scopes, `None` where they name none. Every remote entry's settings ask for `offline_access`
    /// where the authorization server lists it, as Claude Code does.
    pub(super) fn read_sign_in(&self) -> (McpServerSignInSettings, Option<Vec<String>>) {
        let absent = ClaudeServerOAuth::default();
        let oauth = self.read().unwrap_or(&absent);
        let settings = McpServerSignInSettings {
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

impl ClaudePersonConfigFile {
    // The entry the file holds for the project filed under `project_key`, where it is of the
    // expected shape.
    fn project(&self, project_key: &str) -> Option<&ClaudeProjectEntry> {
        self.projects
            .read()
            .and_then(|projects| projects.get(project_key))
            .and_then(Tolerated::read)
    }
}

/// Whether `kept_out_server_names` names `server_name`, matched as Claude Code matches them: a
/// `plugin:` name exactly, any other after the fold of each character outside ASCII letters,
/// digits, `_` and `-` to `_`, so `my server` keeps out `my_server`.
pub(crate) fn is_kept_out_server(
    kept_out_server_names: &[McpServerName],
    server_name: &McpServerName,
) -> bool {
    let server_name = server_name.as_str();
    kept_out_server_names.iter().any(|kept_out| {
        let kept_out = kept_out.as_str();
        if kept_out.starts_with("plugin:") || server_name.starts_with("plugin:") {
            kept_out == server_name
        } else {
            compose_claude_tool_server_name(kept_out)
                == compose_claude_tool_server_name(server_name)
        }
    })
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

/// A JSON file read whole as a value: `None` where it is absent. Fails where it cannot be read,
/// a refused read included, or is not JSON, for a read that reports each such file.
pub(super) async fn read_json_value(path: &Path) -> io::Result<Option<Value>> {
    read_present_file(path)
        .await?
        .map(|bytes| serde_json::from_str(&decode_inbound_json(&bytes)).map_err(io::Error::from))
        .transpose()
}

// The bytes of the file at `path`, `None` where it is absent; fails on any other read failure.
async fn read_present_file(path: &Path) -> io::Result<Option<Vec<u8>>> {
    match tokio::fs::read(path).await {
        Ok(bytes) => Ok(Some(bytes)),
        Err(failure) if is_gone(&failure) => Ok(None),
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

async fn read_settings(path: &Path) -> Result<Option<Map<String, Value>>, ClaudeSettingsReadError> {
    read_claude_settings_file(path)
        .await
        .map_err(|failure| ClaudeSettingsReadError {
            path: path.to_path_buf(),
            failure,
        })
}

// Each managed settings file in the order Claude Code applies them; fails on the first file or
// folder that could not be read, which may have kept a server out.
async fn read_managed_settings(
    folder: &Path,
) -> Result<Vec<Map<String, Value>>, ClaudeSettingsReadError> {
    let mut failures = Vec::new();
    let files = list_managed_settings_files(folder, &mut failures).await;
    if let Some(failure) = failures.into_iter().next() {
        return Err(failure);
    }
    let mut settings = Vec::with_capacity(files.len());
    for file in files {
        settings.extend(read_settings(&file).await?);
    }
    Ok(settings)
}

fn read_setting_names(settings: &Map<String, Value>, key: &str) -> Vec<McpServerName> {
    find_claude_setting(settings, &[key])
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|name| McpServerName::new(name.as_str()?.to_owned()).ok())
        .collect()
}

fn read_names(list: &ClaudeNameList) -> Vec<McpServerName> {
    read_raw_names(list)
        .into_iter()
        .filter_map(|name| McpServerName::new(name).ok())
        .collect()
}

// The names of `list`, as Claude Code wrote them; an entry that is not a string is skipped.
fn read_raw_names(list: &ClaudeNameList) -> Vec<String> {
    list.read()
        .into_iter()
        .flatten()
        .filter_map(|name| name.read().cloned())
        .collect()
}

// The servers of one map, each bound by `bind`; an entry with a name the wire cannot carry or a
// shape no transport reads is skipped.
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
            let (config, endpoint, sign_in_settings) = read_server_entry(entry.read()?)?;
            Some(ClaudeMcpServer {
                binding: bind(server_name),
                config,
                endpoint,
                organization_managed: None,
                sign_in_settings,
                plugin_id: None,
            })
        })
        .collect()
}

// The redacted declaration of one entry, its endpoint and, for an `http` or `sse` entry, the
// sign-in settings its `oauth` member names; `None` for a transport the declaration view has no
// form for.
#[expect(
    clippy::zero_sized_map_values,
    reason = "only the keys are read; each value is skipped unread so none outlives the parse"
)]
fn read_server_entry(
    entry: &ClaudeServerEntry,
) -> Option<(
    McpServerConfigView,
    Option<ClaudeMcpEndpoint>,
    Option<McpServerSignInSettings>,
)> {
    let names = |map: &Option<BTreeMap<String, IgnoredAny>>| {
        map.as_ref().map(|map| map.keys().cloned().collect())
    };
    match normalize_transport_type(entry.transport.as_deref()) {
        None | Some(STDIO_TYPE) => {
            let command = entry.command.clone()?;
            let endpoint = ClaudeMcpEndpoint::Command {
                command: command.clone(),
                args: entry.args.clone().unwrap_or_default(),
            };
            let config = McpServerConfigView::Stdio {
                command,
                args: entry.args.clone(),
                env_var_names: names(&entry.env),
                enabled: None,
                required: None,
                startup_timeout_sec: None,
                tool_timeout_sec: None,
            };
            Some((config, Some(endpoint), None))
        }
        Some(transport @ (HTTP_TYPE | SSE_TYPE | WS_TYPE)) => {
            let address = read_server_address(entry.url.as_deref()?);
            let url = address.stripped_url;
            let url_query_param_names =
                (!address.query_param_names.is_empty()).then_some(address.query_param_names);
            let header_names = names(&entry.headers);
            let endpoint = address.identity.map(ClaudeMcpEndpoint::Address);
            if transport == WS_TYPE {
                let config = McpServerConfigView::Ws {
                    url,
                    url_query_param_names,
                    header_names,
                };
                return Some((config, endpoint, None));
            }
            let (sign_in_settings, oauth_scopes) = entry.oauth.read_sign_in();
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
            Some((config, endpoint, Some(sign_in_settings)))
        }
        Some(_) => None,
    }
}

// The servers of each plugin in `installed_plugins`, those of the plugin's root `.mcp.json` then
// those its manifest declares inline, a name taken once and kept with the id of the plugin it was
// read from, and each plugin's root. Every plugin is read whether or not Claude Code loads it, and
// a `.mcp.json` that cannot be read declares nothing.
async fn read_plugin_servers(
    installed_plugins: &[InstalledPluginRoot],
) -> (Vec<ClaudeMcpServer>, Vec<ClaudePluginRoot>) {
    let mut servers: Vec<ClaudeMcpServer> = Vec::new();
    let mut roots: Vec<ClaudePluginRoot> = Vec::new();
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
        let loaded_name = match manifest_name(plugin.manifest.as_ref()) {
            Some(name) => name.to_owned(),
            None => plugin
                .root
                .file_name()
                .map_or_default(|folder| folder.to_string_lossy().into_owned()),
        };
        roots.push(ClaudePluginRoot {
            name: plugin.name.clone(),
            root: plugin.root.clone(),
            loaded_name,
        });
    }
    (servers, roots)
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
        let manifest_file = install
            .install_path
            .join(".claude-plugin")
            .join("plugin.json");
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
            root: install.install_path.clone(),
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
