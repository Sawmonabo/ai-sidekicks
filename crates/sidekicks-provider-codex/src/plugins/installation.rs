//! Resolve the package Codex reports without choosing another installation by age or sort order.

use std::io;
use std::path::{Path, PathBuf};

use serde_json::Value;
use sidekicks_provider::driver::plugin::inventory::{child, read_bytes};
use sidekicks_provider::inbound_json::decode_inbound_json;

/// A root manifest only takes precedence when it identifies the Agent Plugins format.
pub(crate) const AGENT_MANIFEST: &str = "plugin.json";
const AGENT_SCHEMA: &str = "https://agent-plugins.org/schemas/1.0.0/plugin.schema.json";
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
#[derive(Clone, Debug)]
pub(crate) struct Installation {
    marketplace: String,
    name: String,
    version: String,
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
    /// Each field identifies one directory within the provider's cache.
    pub(super) fn new(marketplace: &str, name: &str, version: &str) -> Option<Self> {
        for segment in [marketplace, name, version] {
            if Path::new(segment).file_name()? != segment {
                return None;
            }
        }
        Some(Self {
            marketplace: marketplace.to_owned(),
            name: name.to_owned(),
            version: version.to_owned(),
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
        let Some(exact) = child(&base, &self.version) else {
            return Ok(None);
        };
        if exact.try_exists()? {
            return Package::read(exact);
        }
        let entries = match std::fs::read_dir(&base) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        };
        let mut found = None;
        for entry in entries {
            let entry = entry?;
            if !entry.file_type()?.is_dir() {
                continue;
            }
            let Some(package) = Package::read(entry.path())? else {
                continue;
            };
            if package.manifest["name"] == self.name && package.manifest["version"] == self.version
            {
                if found.is_some() {
                    return Ok(None);
                }
                found = Some(package);
            }
        }
        Ok(found)
    }
}
