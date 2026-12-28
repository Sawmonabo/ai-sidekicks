//! A plugin in the Agent Plugins format: a root `plugin.json` naming the format's schema, its
//! servers in the root `mcp.json` with that file's own schema, each typed `stdio` or
//! `streamable-http`. Each server is read into the entry Codex's config takes, as Codex normalizes
//! one: the plugin's folder and data folder filled in where an entry names them, a program and a
//! working folder kept inside the plugin's folder, and an address refused where Codex refuses it.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::Deserialize;
use serde_json::{Map, Value};
use sha2::{Digest as _, Sha256};
use sidekicks_platforms::PathRules;
use sidekicks_platforms::wsl::process_path;
use sidekicks_provider::driver::plugin::inventory::child;
use sidekicks_store::database::stored_column::StoredJsonFault;
use url::Url;

use super::{PackageServers, PluginFileReadError, legacy_servers, read_json_file};
use crate::mcp::config::server_entry::{
    COMMAND_MEMBER, ENV_MEMBER, ENV_VARS_MEMBER, is_stdio_overlay,
};
use crate::plugins::installation::AGENT_MANIFEST;

// The servers' file at the plugin's root and its schema.
const CODEX_OVERLAY: &str = ".codex-plugin/plugin.json";
const MCP_FILE: &str = "mcp.json";
const MCP_SCHEMA: &str = "https://agent-plugins.org/schemas/1.0.0/mcp.schema.json";
// The variables a server's arguments, environment and working folder name the plugin's folder and
// its data folder by, which Codex also sets in the program's environment.
const PLUGIN_ROOT_VARIABLE: &str = "PLUGIN_ROOT";
const PLUGIN_DATA_VARIABLE: &str = "PLUGIN_DATA";
// Agent plugins share their own data folder across installed versions.
const PLUGIN_DATA_FOLDER: &str = "plugins/data/agent-plugins";
// The prefix of a path inside the plugin's folder.
const RELATIVE_PREFIX: &str = "./";
// Headers the client owns, which Codex drops from a server's entry.
const CLIENT_OWNED_HEADERS: [&str; 2] = ["authorization", "mcp-session-id"];

// The servers' file.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct AgentFormatMcpFile {
    #[serde(rename = "$schema")]
    schema: String,
    mcp_servers: BTreeMap<String, Value>,
}

// One server of the servers' file. Its values may carry credentials and are never printed.
#[derive(Deserialize)]
#[serde(tag = "type", deny_unknown_fields)]
enum AgentFormatServer {
    #[serde(rename = "stdio")]
    Stdio {
        command: String,
        #[serde(default)]
        args: Vec<String>,
        #[serde(default)]
        env: BTreeMap<String, String>,
        cwd: Option<String>,
    },
    #[serde(rename = "streamable-http")]
    StreamableHttp {
        url: String,
        headers: Option<BTreeMap<String, String>>,
    },
    #[serde(rename = "sse")]
    Sse {},
}

// The plugin's folder and its data folder, which a server's entry names.
struct PluginFolders {
    root: PathBuf,
    data: PathBuf,
    rules: PathRules,
}

/// Read the servers for a recognized Agent Plugins manifest. Fails if the server file
/// cannot be read or does not conform to its declared format.
pub(super) async fn read_agent_format_servers(
    home: &Path,
    plugin_root: &Path,
    plugin_key: &str,
    receipt: &mut blake3::Hasher,
) -> Result<PackageServers, PluginFileReadError> {
    let mcp_file = Path::new(MCP_FILE);
    let Some(file) = read_json_file(plugin_root, mcp_file).await? else {
        return Ok(PackageServers::default());
    };
    // Compare the source declarations across account homes before path expansion.
    serde_json::to_writer(&mut *receipt, &file).expect("a decoded JSON file can be serialized");
    let file = AgentFormatMcpFile::deserialize(&file)
        .ok()
        .filter(|file| file.schema == MCP_SCHEMA)
        .ok_or_else(|| PluginFileReadError::Malformed {
            file: mcp_file.to_path_buf(),
            failure: None,
        })?;
    let (plugin, marketplace) =
        plugin_key
            .rsplit_once('@')
            .ok_or_else(|| PluginFileReadError::Malformed {
                file: PathBuf::from(AGENT_MANIFEST),
                failure: None,
            })?;
    let mut digest = Sha256::new();
    digest.update(marketplace.as_bytes());
    digest.update([0]);
    digest.update(plugin.as_bytes());
    let data_key = base16ct::lower::encode_string(&digest.finalize());
    let data = child(home, PLUGIN_DATA_FOLDER)
        .and_then(|base| child(&base, &data_key))
        .ok_or_else(|| PluginFileReadError::Malformed {
            file: mcp_file.to_owned(),
            failure: None,
        })?;
    let folders = PluginFolders {
        root: plugin_root.to_path_buf(),
        data,
        rules: if sidekicks_platforms::distribution_of(plugin_root).is_some() {
            PathRules::Posix
        } else {
            PathRules::NATIVE
        },
    };
    let mut servers = Map::new();
    for (name, server) in file.mcp_servers {
        match AgentFormatServer::deserialize(&server)
            .map_err(|error| {
                format!(
                    "the server declaration is invalid: {}",
                    StoredJsonFault::from(error)
                )
            })
            .and_then(|server| folders.compose_entry(server))
        {
            Ok(entry) => {
                servers.insert(name, Value::Object(entry));
            }
            Err(reason) => {
                tracing::warn!(%reason, "Skipping an invalid plugin server declaration");
                // Keep the name for the off switch, even if the declaration was unreadable.
                servers.insert(name, Value::Null);
            }
        }
    }
    if let Some(overlay) = read_json_file(plugin_root, Path::new(CODEX_OVERLAY)).await? {
        let entries = legacy_servers(plugin_root, CODEX_OVERLAY, &overlay).await?;
        serde_json::to_writer(receipt, &entries).expect("a decoded JSON overlay can be serialized");
        for (name, server) in entries {
            if let Some(Value::Object(entry)) = servers.get_mut(&name)
                && entry.contains_key(COMMAND_MEMBER)
                && let Value::Object(overlay) = server
                && is_stdio_overlay(&overlay)
            {
                apply_environment(entry, &overlay, folders.rules);
            }
        }
    }
    Ok(PackageServers {
        entries: servers,
        data_folder: Some(folders.data),
    })
}

// Codex's compatibility manifest may supply local variable names, never values or a command.
// Let the inherited variable provide its own value in place of a literal self-reference.
fn apply_environment(
    entry: &mut Map<String, Value>,
    overlay: &Map<String, Value>,
    rules: PathRules,
) {
    let Some(variables) = overlay.get(ENV_VARS_MEMBER).and_then(Value::as_array) else {
        return;
    };
    let mut inherited = Vec::new();
    for variable in variables {
        let Some(name) = variable.as_str().or_else(|| variable.get("name")?.as_str()) else {
            return;
        };
        match variable.get("source").filter(|source| !source.is_null()) {
            Some(value) if value == "remote" => {}
            Some(value) if value != "local" => return,
            _ => inherited.push((name, variable)),
        }
    }
    if let Some(env) = entry.get_mut(ENV_MEMBER).and_then(Value::as_object_mut) {
        env.retain(|key, value| {
            let Some(reference) = value
                .as_str()
                .and_then(|value| value.strip_prefix("${"))
                .and_then(|value| value.strip_suffix('}'))
            else {
                return true;
            };
            !inherited.iter().any(|(name, _)| {
                let source = rules.environment_name_key(name);
                rules.environment_name_key(key) == source
                    && rules.environment_name_key(reference) == source
            })
        });
    }
    if !inherited.is_empty() {
        let variables = inherited
            .into_iter()
            .map(|(_, variable)| variable.clone())
            .collect();
        entry.insert(ENV_VARS_MEMBER.to_owned(), Value::Array(variables));
    }
}

impl PluginFolders {
    // `server` as the entry Codex's config takes; the reason Codex refuses it otherwise.
    fn compose_entry(&self, server: AgentFormatServer) -> Result<Map<String, Value>, String> {
        let mut entry = Map::new();
        match server {
            AgentFormatServer::Stdio {
                command,
                args,
                env,
                cwd,
            } => {
                let command = match command.strip_prefix(RELATIVE_PREFIX) {
                    Some(relative) => Self::contain(&self.root, relative)?,
                    None if is_bare_name(&command) => command,
                    None => return Err("the program is neither a name nor in the plugin".into()),
                };
                let cwd = match cwd {
                    None => process_path(&self.root),
                    Some(cwd) => self.resolve_working_folder(&cwd)?,
                };
                let mut environment = Map::new();
                for (name, value) in env {
                    let key = self.rules.environment_name_key(&name);
                    if matches!(key.as_ref(), PLUGIN_ROOT_VARIABLE | PLUGIN_DATA_VARIABLE)
                        || environment.contains_key(key.as_ref())
                    {
                        return Err("a plugin environment name is reserved or repeated".into());
                    }
                    environment.insert(key.into_owned(), Value::String(self.expand(&value)));
                }
                let mut env = environment;
                env.insert(
                    PLUGIN_ROOT_VARIABLE.to_owned(),
                    Value::String(process_path(&self.root)),
                );
                env.insert(
                    PLUGIN_DATA_VARIABLE.to_owned(),
                    Value::String(process_path(&self.data)),
                );
                entry.insert("command".to_owned(), Value::String(command));
                entry.insert(
                    "args".to_owned(),
                    args.iter()
                        .map(|argument| Value::String(self.expand(argument)))
                        .collect(),
                );
                entry.insert("env".to_owned(), Value::Object(env));
                entry.insert("cwd".to_owned(), Value::String(cwd));
            }
            AgentFormatServer::StreamableHttp { url, headers } => {
                check_address(&url)?;
                entry.insert("url".to_owned(), Value::String(url));
                let headers: Map<String, Value> = headers
                    .into_iter()
                    .flatten()
                    .filter(|(name, _value)| {
                        !CLIENT_OWNED_HEADERS
                            .iter()
                            .any(|owned| name.eq_ignore_ascii_case(owned))
                    })
                    .map(|(name, value)| (name, Value::String(value)))
                    .collect();
                if !headers.is_empty() {
                    entry.insert("http_headers".to_owned(), Value::Object(headers));
                }
            }
            AgentFormatServer::Sse {} => {
                return Err("the legacy SSE transport is not one Codex reads".into());
            }
        }
        Ok(entry)
    }

    // `value` with the plugin's folder and data folder filled in where it names them.
    fn expand(&self, value: &str) -> String {
        value
            .replace(
                &format!("${{{PLUGIN_ROOT_VARIABLE}}}"),
                &process_path(&self.root),
            )
            .replace(
                &format!("${{{PLUGIN_DATA_VARIABLE}}}"),
                &process_path(&self.data),
            )
    }

    // A working folder `./…`, `${PLUGIN_ROOT}[/…]` or `${PLUGIN_DATA}[/…]`, kept inside its
    // folder.
    fn resolve_working_folder(&self, cwd: &str) -> Result<String, String> {
        if let Some(relative) = cwd.strip_prefix(RELATIVE_PREFIX) {
            return Self::contain(&self.root, relative);
        }
        for (variable, folder) in [
            (PLUGIN_ROOT_VARIABLE, &self.root),
            (PLUGIN_DATA_VARIABLE, &self.data),
        ] {
            let Some(rest) = cwd.strip_prefix(&format!("${{{variable}}}")) else {
                continue;
            };
            if rest.is_empty() {
                return Ok(process_path(folder));
            }
            if let Some(relative) = rest.strip_prefix('/') {
                return Self::contain(folder, relative);
            }
        }
        Err("the working folder is not in the plugin's folders".into())
    }

    // `relative` in `folder`, refused where it climbs out of it or is absolute.
    fn contain(folder: &Path, relative: &str) -> Result<String, String> {
        if relative.is_empty() || relative.contains('\\') {
            return Err("the plugin path is not portable".into());
        }
        child(folder, relative)
            .map(|path| process_path(&path))
            .ok_or_else(|| "a path leaves the plugin's folder".into())
    }
}

// Whether `command` is a program's name alone, found on the search path.
fn is_bare_name(command: &str) -> bool {
    !command.is_empty()
        && !command.contains(['/', '\\'])
        && Path::new(command)
            .file_name()
            .is_some_and(|name| name == command)
}

// Refuses an address Codex refuses: one not absolute `http` or `https`, one carrying a user name,
// password or fragment, and plain `http` to anything but the loopback.
fn check_address(address: &str) -> Result<(), String> {
    let url = Url::parse(address).map_err(|_failure| "the address is not absolute".to_owned())?;
    let is_loopback = match url.host() {
        Some(url::Host::Domain(domain)) => domain.eq_ignore_ascii_case("localhost"),
        Some(url::Host::Ipv4(address)) => address.is_loopback(),
        Some(url::Host::Ipv6(address)) => address.is_loopback(),
        None => false,
    };
    match url.scheme() {
        "https" => {}
        "http" if is_loopback => {}
        _ => return Err("the address is neither https nor http to the loopback".into()),
    }
    if !url.username().is_empty() || url.password().is_some() || url.fragment().is_some() {
        return Err("the address carries a user name, password or fragment".into());
    }
    Ok(())
}
