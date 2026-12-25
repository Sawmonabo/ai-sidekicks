//! Resolve only the server entries Codex declared in its selected installation. A probe,
//! sign-in or sandbox wrap needs the transport in that installation's own files.

use std::collections::{BTreeMap, BTreeSet};
use std::error::Error;
use std::io;
use std::path::{Path, PathBuf};

use agent_format::read_agent_format_servers;
use serde::Deserialize;
use serde_json::{Map, Value};
use sidekicks_contracts::mcp::server::{McpServerBindingRef, McpServerName};
use sidekicks_platforms::PathRules;
use sidekicks_provider::driver::mcp_server::read::{McpPluginLaunch, McpServerDeclaration};
use sidekicks_provider::driver::mcp_server::write::ENTRY_SWITCH_MEMBER;
use sidekicks_provider::driver::plugin::inventory::{child, read_bytes};
use sidekicks_provider::inbound_json::decode_inbound_json;

use crate::DESCRIPTOR;
use crate::mcp::config::server_entry::{
    AUTH_MEMBER, COMMAND_MEMBER, CWD_MEMBER, CodexServerTransport, OAUTH_MEMBER,
    read_codex_server_entry, read_codex_server_transport,
};
use crate::plugins::InstalledServers;
use crate::plugins::installation::{AGENT_MANIFEST, Package};
use crate::session::errors::CodexError;
use crate::thread::settings::MCP_SERVERS_KEY;
use crate::transport::connection::CodexAppServerConnection;

mod agent_format;

/// The provider disables the server on any presence of this retired policy.
pub(crate) const RETIRED_AUTH: &str = "ema_auth";
/// The plugin-wide default applies only to packages with no explicit switch.
pub(crate) const PLUGIN_DEFAULT: &str = "_default";

// The MCP file a plugin's folder holds where its manifest names none.
const DEFAULT_MCP_FILE: &str = ".mcp.json";
// The member of an MCP file, or of a manifest, holding the servers.
const MCP_SERVERS_MEMBER: &str = "mcpServers";
// The prefix a manifest's path to its MCP file starts with, relative to the plugin's folder.
const MANIFEST_PATH_PREFIX: &str = "./";
// The member of a plugin's server entry naming its transport, which Codex's config does not take.
const TRANSPORT_TYPE_MEMBER: &str = "type";
// The sign-in client's members a plugin's file may spell in camel case, and Codex's spelling.
const OAUTH_MEMBER_SPELLINGS: [(&str, &str); 4] = [
    ("callbackUrl", "callback_url"),
    ("callbackPort", "callback_port"),
    ("clientId", "client_id"),
    ("clientSecret", "client_secret"),
];

/// One server a plugin declares, with its redacted declaration and its
/// entry as the plugin's file writes it, credential values included, for the probe that sends it.
/// It derives no `Debug`, so nothing prints a value.
pub(crate) struct CodexPluginServer {
    /// The declaration, bound to its plugin and read-only.
    pub(crate) declaration: McpServerDeclaration,
    /// The key Codex's config names the plugin by: `<plugin>@<marketplace>`.
    pub(crate) plugin_key: String,
    /// The selected package, independent of its home and expanded transport.
    receipt: blake3::Hash,
    /// The entry as the plugin's file writes it.
    entry: Map<String, Value>,
    /// The folder of the plugin's version Codex runs, which a relative working folder names.
    plugin_root: PathBuf,
    /// A local package can change versions in place without renaming its command.
    installation_revision: blake3::Hash,
    /// The private data directory, created only when the program is actually selected.
    pub(crate) data_folder: Option<PathBuf>,
}

/// Creates a selected Agent Plugin's data directory. Fails if the account cannot prepare it.
pub(crate) async fn prepare_plugin_data(folder: Option<&Path>) -> Result<(), CodexError> {
    if let Some(folder) = folder {
        tokio::fs::create_dir_all(folder)
            .await
            .map_err(|failure| CodexError::Transport {
                detail: "Codex couldn’t prepare the plugin’s data folder.".to_owned(),
                cause: Some(Box::new(failure)),
            })?;
    }
    Ok(())
}

#[derive(Default)]
struct PackageServers {
    entries: Map<String, Value>,
    data_folder: Option<PathBuf>,
}

/// Why one plugin's servers could not be read. A file is named inside the plugin's folder, never
/// by its full path, which may lie under the person's own folder.
#[derive(Debug, thiserror::Error)]
enum PluginFileReadError {
    /// A file could not be read.
    #[error("{} could not be read", file.display())]
    Unreadable {
        /// The file, inside the plugin's folder.
        file: PathBuf,
        /// The system's error.
        #[source]
        failure: io::Error,
    },
    /// A file is not JSON of the shape Codex reads.
    #[error("{} is not a plugin manifest or MCP file Codex reads", file.display())]
    Malformed {
        /// The file, inside the plugin's folder.
        file: PathBuf,
        /// The parse error, where the file is not JSON at all.
        #[source]
        failure: Option<serde_json::Error>,
    },
}

// The members of a plugin's manifest the read takes.
#[derive(Deserialize)]
struct CodexPluginManifest {
    #[serde(default, rename = "mcpServers")]
    mcp_servers: Option<Value>,
}

/// Whether configuration permits a provider-enabled plugin to remain active.
pub(crate) fn allows_plugin(plugins: &Map<String, Value>, id: &str) -> bool {
    let enabled = |key: &str| plugins.get(key)?.get(ENTRY_SWITCH_MEMBER)?.as_bool();
    enabled(id)
        .or_else(|| enabled(PLUGIN_DEFAULT))
        .unwrap_or(true)
}

impl CodexPluginServer {
    /// Bind the approved policy to the installation folder and the effective declaration.
    /// Only this comparison and the tool settings leave the driver.
    pub(crate) fn launch_policy(&self, entry: Map<String, Value>) -> Option<McpPluginLaunch> {
        let mut entry = Value::Object(entry);
        let selected = read_codex_server_entry(&entry, &self.declaration.binding)?;
        entry.sort_all_objects();
        let mut digest = blake3::Hasher::new();
        digest.update(self.installation_revision.as_bytes());
        serde_json::to_writer(&mut digest, &entry).ok()?;
        Some(McpPluginLaunch {
            checks: Vec::new(),
            receipt: self.receipt,
            tool_defaults: selected.tool_defaults,
            revision: digest.finalize(),
        })
    }

    /// The server switch from the current folder overrides the package default.
    pub(crate) fn is_enabled(&self, plugins: &Map<String, Value>) -> bool {
        if !allows_plugin(plugins, &self.plugin_key) {
            return false;
        }
        let name = self.declaration.binding.server_name().as_str();
        let policy = plugins
            .get(&self.plugin_key)
            .and_then(|plugin| plugin.get(MCP_SERVERS_KEY)?.get(name));
        if policy.is_some_and(|entry| entry.get(RETIRED_AUTH).is_some()) {
            return false;
        }
        policy
            .and_then(|entry| entry.get(ENTRY_SWITCH_MEMBER))
            .or_else(|| self.entry.get(ENTRY_SWITCH_MEMBER))
            .is_none_or(|switch| switch == true)
    }

    /// The transport its entry declares, as Codex compares it with its requirements.
    pub(crate) fn read_transport(&self) -> Option<CodexServerTransport> {
        read_codex_server_transport(&Value::Object(self.entry.clone()))
    }

    /// The entry as Codex's config takes it, as Codex reads its own plugins' entries: the
    /// transport's `type` dropped, the sign-in client's members in Codex's spelling, a relative
    /// working folder made absolute in the plugin's folder, and an explicit switch retained.
    pub(crate) fn compose_codex_entry(&self) -> Map<String, Value> {
        let mut entry = self.entry.clone();
        entry.remove(TRANSPORT_TYPE_MEMBER);
        if let Some(Value::Object(mut oauth)) = entry.remove(OAUTH_MEMBER) {
            for (spelled, codex_spelling) in OAUTH_MEMBER_SPELLINGS {
                if let Some(value) = oauth.remove(spelled) {
                    oauth.entry(codex_spelling).or_insert(value);
                }
            }
            if !oauth.is_empty() {
                entry.insert(OAUTH_MEMBER.to_owned(), Value::Object(oauth));
            }
        }
        if let Some(Value::String(folder)) = entry.get(CWD_MEMBER)
            && !Path::new(folder).is_absolute()
            && !(sidekicks_platforms::distribution_of(&self.plugin_root).is_some()
                && folder.starts_with('/'))
        {
            let folder = sidekicks_platforms::wsl::process_path(&self.plugin_root.join(folder));
            entry.insert(CWD_MEMBER.to_owned(), Value::String(folder));
        }
        entry
            .entry(ENTRY_SWITCH_MEMBER)
            .or_insert(Value::Bool(true));
        entry
    }
}

/// Reads transports from the provider-selected cache versions for this service.
pub(crate) async fn read_plugin_server_entries(
    connection: &CodexAppServerConnection,
    home: &Path,
    folder: &Path,
) -> Result<Vec<CodexPluginServer>, CodexError> {
    let plugins = crate::plugins::InstalledCatalog::new(connection)
        .servers(&[folder])
        .await?;
    Ok(server_entries(home, &plugins).await.declarations)
}

/// Catalog servers verified against the selected on-disk package.
#[derive(Default)]
pub(crate) struct PluginServers {
    /// Switch off every installed name, including those absent from the remote catalog.
    pub(crate) installed: BTreeMap<String, BTreeSet<String>>,
    /// Only the intersection can be enabled, wrapped or signed in.
    pub(crate) declarations: Vec<CodexPluginServer>,
}

/// The transport records needed by a sandbox wrap, a sign-in or a machine probe.
pub(crate) async fn server_entries(home: &Path, plugins: &[InstalledServers]) -> PluginServers {
    let mut servers = PluginServers::default();
    for plugin in plugins {
        let plugin_key = plugin.id.clone();
        let package = plugin.installation.clone();
        let folder = home.to_owned();
        let lookup = tokio::task::spawn_blocking(move || package.resolve(&folder)).await;
        let mut package = match lookup
            .map_err(io::Error::other)
            .and_then(std::convert::identity)
        {
            Ok(Some(package)) => package,
            Ok(None) => continue,
            Err(error) => {
                tracing::warn!(
                    plugin = %plugin_key,
                    error = &error as &(dyn Error + 'static),
                    "could not read the installed plugin folder"
                );
                continue;
            }
        };
        package.manifest.sort_all_objects();
        let mut digest = blake3::Hasher::new();
        let version = package
            .folder
            .file_name()
            .unwrap_or_default()
            .as_encoded_bytes();
        digest.update(&(version.len() as u64).to_le_bytes());
        digest.update(version);
        serde_json::to_writer(
            &mut digest,
            &(&plugin.scope, package.file, &package.manifest),
        )
        .expect("a manifest decoded from JSON can be serialized");
        let read = read_plugin_server_map(home, &package, &plugin_key, &mut digest).await;
        let PackageServers {
            entries,
            data_folder,
        } = match read {
            Ok(entries) => entries,
            Err(error) => {
                tracing::warn!(
                    plugin = %plugin_key,
                    error = &error as &(dyn Error + 'static),
                    "a codex plugin's mcp servers could not be read; it declares none"
                );
                continue;
            }
        };
        let receipt = digest.finalize();
        digest.update(package.folder.as_os_str().as_encoded_bytes());
        let installation_revision = digest.finalize();
        let mut names = plugin.servers.clone();
        names.extend(entries.keys().cloned());
        servers.installed.insert(plugin_key.clone(), names);
        for (name, mut entry) in entries {
            if !plugin.servers.contains(&name) {
                continue;
            }
            let Ok(server_name) = McpServerName::new(name) else {
                continue;
            };
            let binding = McpServerBindingRef::Plugin {
                provider: DESCRIPTOR.provider_id(),
                scope_ref: plugin.scope.clone(),
                server_name,
            };
            let Some(members) = entry.as_object_mut() else {
                continue;
            };
            // Only host configuration can grant the helper access to environment variables.
            members.remove("http_headers_helper_env_vars");
            if !supported_auth(members) {
                continue;
            }
            let (Some(declared), Value::Object(entry)) =
                (read_codex_server_entry(&entry, &binding), entry)
            else {
                continue;
            };
            servers.declarations.push(CodexPluginServer {
                declaration: McpServerDeclaration {
                    binding,
                    config: declared.config,
                    superseded_in: Vec::new(),
                    disabled_in: Vec::new(),
                    is_read_only: true,
                    sign_in_settings: declared.sign_in_settings,
                    is_switch_kept_by_daemon: true,
                    tool_defaults: declared.tool_defaults,
                    kept_out_by: Vec::new(),
                    native_signed_in: None,
                    display_name: None,
                    plugin_label: Some(plugin.installation.label()),
                    unreported_text: None,
                    description: None,
                    organization_managed: None,
                    plugin_verdict: None,
                },
                data_folder: data_folder
                    .clone()
                    .filter(|_| entry.contains_key(COMMAND_MEMBER)),
                plugin_key: plugin_key.clone(),
                receipt,
                installation_revision,
                entry,
                plugin_root: package.folder.clone(),
            });
        }
    }
    servers
}

fn supported_auth(entry: &Map<String, Value>) -> bool {
    entry
        .get(AUTH_MEMBER)
        .is_none_or(|auth| matches!(auth.as_str(), Some("oauth" | "chatgpt")))
}

// Resolve the server map from the same manifest that selected the installed revision.
async fn read_plugin_server_map(
    home: &Path,
    package: &Package,
    plugin_key: &str,
    digest: &mut blake3::Hasher,
) -> Result<PackageServers, PluginFileReadError> {
    let plugin_root = &package.folder;
    if package.file == AGENT_MANIFEST {
        return read_agent_format_servers(home, plugin_root, plugin_key, digest).await;
    }
    let entries = legacy_servers(plugin_root, package.file, &package.manifest).await?;
    serde_json::to_writer(digest, &entries).expect("a decoded JSON server map can be serialized");
    Ok(PackageServers {
        entries,
        data_folder: None,
    })
}

async fn legacy_servers(
    plugin_root: &Path,
    file: &str,
    manifest: &Value,
) -> Result<Map<String, Value>, PluginFileReadError> {
    let manifest_file = PathBuf::from(file);
    let manifest = CodexPluginManifest::deserialize(manifest).map_err(|failure| {
        PluginFileReadError::Malformed {
            file: manifest_file.clone(),
            failure: Some(failure),
        }
    })?;
    let mcp_file = match manifest.mcp_servers {
        Some(inline @ Value::Object(_)) => {
            return read_server_map(inline).ok_or(PluginFileReadError::Malformed {
                file: manifest_file,
                failure: None,
            });
        }
        // Codex ignores a path that leaves the plugin's folder, and then reads the default file.
        Some(Value::String(path)) => resolve_manifest_path(plugin_root, &path)
            .unwrap_or_else(|| PathBuf::from(DEFAULT_MCP_FILE)),
        Some(_) | None => PathBuf::from(DEFAULT_MCP_FILE),
    };
    match read_json_file(plugin_root, &mcp_file).await? {
        Some(file) => read_server_map(file).ok_or(PluginFileReadError::Malformed {
            file: mcp_file,
            failure: None,
        }),
        None => Ok(Map::new()),
    }
}

// The servers of an MCP file: `{"mcpServers": {…}}`, or the map of servers itself.
fn read_server_map(file: Value) -> Option<Map<String, Value>> {
    let Value::Object(mut members) = file else {
        return None;
    };
    match members.remove(MCP_SERVERS_MEMBER) {
        Some(Value::Object(servers)) => Some(servers),
        Some(other) => {
            members.insert(MCP_SERVERS_MEMBER.to_owned(), other);
            Some(members)
        }
        None => Some(members),
    }
}

// The file a manifest's `./`-relative path names in `plugin_root`, inside that folder; `None` for
// a path Codex refuses: one without the prefix, one naming the folder itself, one that climbs out
// by a `..` between the system's own separators, and one that joins outside the folder, by a
// rooted or absolute part.
fn resolve_manifest_path(plugin_root: &Path, path: &str) -> Option<PathBuf> {
    let relative = path.strip_prefix(MANIFEST_PATH_PREFIX)?;
    if relative.is_empty()
        || relative
            .split(|character: char| PathRules::NATIVE.is_separator(character))
            .any(|part| part == "..")
    {
        return None;
    }
    plugin_root
        .join(relative)
        .starts_with(plugin_root)
        .then(|| PathBuf::from(relative))
}

// The JSON in `file` inside `plugin_root`; `None` where there is no such file.
async fn read_json_file(
    plugin_root: &Path,
    file: &Path,
) -> Result<Option<Value>, PluginFileReadError> {
    let root = plugin_root.to_owned();
    let name = file.to_owned();
    let read = tokio::task::spawn_blocking(move || {
        name.to_str()
            .and_then(|relative| child(&root, relative))
            .ok_or_else(|| io::Error::other("The plugin file is outside its package."))
            .and_then(|path| read_bytes(&path))
    })
    .await;
    let bytes = match read
        .map_err(io::Error::other)
        .and_then(std::convert::identity)
    {
        Ok(bytes) => bytes,
        Err(failure) if failure.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(failure) => {
            return Err(PluginFileReadError::Unreadable {
                file: file.to_path_buf(),
                failure,
            });
        }
    };
    serde_json::from_str(&decode_inbound_json(&bytes))
        .map(Some)
        .map_err(|failure| PluginFileReadError::Malformed {
            file: file.to_path_buf(),
            failure: Some(failure),
        })
}
