//! Resolve the package Codex reports without choosing another installation by age or sort order.

use std::io;
use std::path::{Path, PathBuf};

use serde_json::Value;
use sidekicks_provider::driver::plugin::inventory::{child, read_bytes};
use sidekicks_provider::inbound_json::decode_inbound_json;

/// A root manifest only takes precedence when it identifies the Agent Plugins format.
pub(crate) const AGENT_MANIFEST: &str = "plugin.json";
const AGENT_SCHEMA: &str = "https://agent-plugins.org/schemas/1.0.0/plugin.schema.json";
const REMOTE_RECEIPT: &str = ".codex-remote-plugin-install.json";
const MANIFESTS: [&str; 3] = [
    ".codex-plugin/plugin.json",
    ".claude-plugin/plugin.json",
    ".cursor-plugin/plugin.json",
];

/// The selected installation with the same manifest for the library and server configuration.
pub(crate) struct Package {
    /// The root directory on the host.
    pub(crate) folder: PathBuf,
    /// The file selected in provider precedence order, relative to the root.
    pub(crate) file: &'static str,
    /// May contain sensitive server options and must never be logged.
    pub(crate) manifest: Value,
}

/// The provider's selected package, relative to the terminal or account running it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Installation {
    marketplace: String,
    name: String,
    version: Option<String>,
    remote_id: Option<String>,
}

impl Package {
    fn read(folder: PathBuf) -> io::Result<Option<Self>> {
        for file in std::iter::once(AGENT_MANIFEST).chain(MANIFESTS) {
            let Some(path) = child(&folder, file) else {
                return Ok(None);
            };
            let bytes = match read_bytes(&path) {
                Ok(bytes) => bytes,
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error),
            };
            let manifest = match serde_json::from_str::<Value>(&decode_inbound_json(&bytes)) {
                Ok(value) => value,
                Err(error) => {
                    tracing::warn!(file, line = error.line(), "Invalid plugin manifest");
                    return Ok(None);
                }
            };
            if file == AGENT_MANIFEST {
                match manifest["$schema"].as_str() {
                    Some(AGENT_SCHEMA) => {}
                    Some(schema) if schema.starts_with("https://agent-plugins.org/schemas/") => {
                        return Ok(None);
                    }
                    _ => continue,
                }
            }
            return Ok(Some(Self {
                folder,
                file,
                manifest,
            }));
        }
        Ok(None)
    }
}

impl Installation {
    /// The human-readable source of a plugin server. Its remote id stays in the binding.
    pub(crate) fn label(&self) -> String {
        format!("{} · {}", self.name, self.marketplace)
    }

    /// Each field identifies one directory within the provider's cache.
    pub(super) fn new(
        marketplace: &str,
        name: &str,
        version: Option<&str>,
        remote_id: Option<&str>,
    ) -> Option<Self> {
        // Codex's PluginId accepts dots only between nonempty plugin name components.
        // An embedded @ would make a local scope indistinguishable from a remote one.
        let component = |part: &str| {
            !part.is_empty()
                && part
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
        };
        if !component(marketplace)
            || !name.split('.').all(component)
            || remote_id.is_some_and(|id| {
                id.trim().is_empty()
                    || id.contains('@')
                    || id.contains(char::is_control)
                    || version.is_none()
            })
        {
            return None;
        }
        if let Some(segment) = version
            && Path::new(segment).file_name()? != segment
        {
            return None;
        }
        Some(Self {
            marketplace: marketplace.to_owned(),
            name: name.to_owned(),
            version: version.map(str::to_owned),
            remote_id: remote_id.map(str::to_owned),
        })
    }

    /// Resolves a version folder or a unique revision with a matching manifest on a blocking
    /// thread. Fails if an installation cannot be inspected to establish a unique match.
    pub(crate) fn resolve(&self, home: &Path) -> io::Result<Option<Package>> {
        let Some(base) = child(home, "plugins/cache")
            .and_then(|root| child(&root, &self.marketplace))
            .and_then(|market| child(&market, &self.name))
        else {
            return Ok(None);
        };
        let Some(receipt) = child(&base, REMOTE_RECEIPT) else {
            return Ok(None);
        };
        if let Some(remote_id) = &self.remote_id {
            // For remote packages the version identifies the exact installed directory.
            let Some(exact) = self
                .version
                .as_ref()
                .and_then(|version| child(&base, version))
            else {
                return Ok(None);
            };
            let bytes = read_bytes(&receipt)?;
            let Ok(record) = serde_json::from_slice::<Value>(&bytes) else {
                return Ok(None);
            };
            if record["schema_version"] != 1
                || record["remote_plugin_id"].as_str().map(str::trim) != Some(remote_id.as_str())
            {
                return Ok(None);
            }
            return Ok(
                Package::read(exact)?.filter(|package| package.manifest["name"] == self.name)
            );
        }
        // A local catalog name cannot authorize a remote installation.
        if receipt.try_exists()? {
            return Ok(None);
        }
        let entries = match std::fs::read_dir(&base) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        };
        // Codex always prefers `local`. Otherwise the catalog can describe a different
        // revision from the one Codex loads. Never guess among eligible cache directories,
        // including a malformed newer installation with no readable manifest.
        let mut selected = None;
        let mut ambiguous = false;
        for entry in entries {
            let entry = entry?;
            if !entry.file_type()?.is_dir() {
                continue;
            }
            let Ok(version) = entry.file_name().into_string() else {
                continue;
            };
            if !version.bytes().all(|byte| {
                byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'+')
            }) {
                continue;
            }
            if version == "local" {
                selected = Some(entry.path());
                ambiguous = false;
                break;
            }
            ambiguous |= selected.replace(entry.path()).is_some();
        }
        let Some(folder) = selected.filter(|_| !ambiguous) else {
            return Ok(None);
        };
        Ok(Package::read(folder)?.filter(|package| {
            package.manifest["name"] == self.name
                && package.manifest["version"].as_str() == self.version.as_deref()
                && (self.version.is_some() || package.manifest["version"].is_null())
        }))
    }
}
