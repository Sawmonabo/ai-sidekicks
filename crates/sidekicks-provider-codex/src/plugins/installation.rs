//! Resolve the package Codex reports without choosing another installation by age or sort order.

use std::io;
use std::path::{Path, PathBuf};

use sidekicks_provider::driver::plugin::inventory::{child, metadata};

/// The package metadata relative to an installed plugin's root.
pub(super) const MANIFEST: &str = ".codex-plugin/plugin.json";

/// The provider's selected package, relative to the terminal or account running it.
#[derive(Clone, Debug)]
pub(crate) struct Installation {
    marketplace: String,
    name: String,
    version: String,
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

    /// Run on a blocking thread. Some marketplace snapshots use a revision as the folder name
    /// and report the manifest version to clients. Never guess between two matching revisions.
    pub(crate) fn folder(&self, home: &Path) -> io::Result<Option<PathBuf>> {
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
            return Ok(exact.is_dir().then_some(exact));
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
            let manifest = metadata(&entry.path(), MANIFEST);
            if manifest["name"] == self.name && manifest["version"] == self.version {
                if found.is_some() {
                    return Ok(None);
                }
                found = Some(entry.path());
            }
        }
        Ok(found)
    }
}
