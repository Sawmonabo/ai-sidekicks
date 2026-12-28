//! Read package manifests on the installation's own disk. The host computes each revision.
//! Neither manifests nor raw marketplace records cross the distribution channel.

use std::io;
use std::path::Path;

use serde::{Deserialize, Serialize};
use sidekicks_contracts::plugin::{
    PLUGIN_CATALOG_PAGE_LIMIT_MAX, PluginItem, PluginSource, PluginSummary,
};
use sidekicks_contracts::wire::text::NonEmptyText;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::plugin::inventory::{child, empty_items, metadata, read_files};
use sidekicks_provider::driver::plugin::{
    InstalledPlugins, PluginRoot, PluginTarget, plugin_failure, plugin_source,
};
use sidekicks_provider::installation::UpdateSource;
use sidekicks_std::file::bounded_read::read_within_ceiling;

use super::installation::{Installation, Package};
use super::{INSTALL_RECORD, Listing, MARKETPLACES, Selection};
use crate::service::supervisor::CodexService;

/// A bounded group of status or library reads, or the selected row's agent descriptions.
#[derive(Serialize, Deserialize)]
pub(crate) struct PluginFiles {
    rows: Vec<FileSelection>,
    purpose: Purpose,
}

#[derive(Serialize, Deserialize)]
enum Purpose {
    Status,
    Roots,
    Detail(Option<PluginSource>),
}

#[derive(Serialize, Deserialize)]
struct FileSelection {
    summary: PluginSummary,
    package: Option<PackageVersion>,
}

#[derive(Serialize, Deserialize)]
struct PackageVersion {
    local: Option<String>,
    remote_id: Option<String>,
}

/// Only projected metadata crosses the distribution channel.
#[derive(Serialize, Deserialize)]
pub(crate) enum PluginReading {
    /// One result per enabled row in listing order.
    Installed(Vec<PackageStatus>),
    /// The provider's public source and agent descriptions.
    Detail(PluginSource, Vec<PluginItem>),
}

/// A status-only request checks the same manifest without scanning its files.
#[derive(Serialize, Deserialize)]
pub(crate) enum PackageStatus {
    /// The package was found, with its contents when requested by a library.
    Found(Option<PluginRoot>),
    /// No package matched the provider's selected installation.
    Missing,
    /// The package could not be read.
    Unreadable,
}

impl Listing {
    pub(super) async fn installed(
        self,
        service: &CodexService,
        target: PluginTarget,
        read_roots: bool,
    ) -> Result<InstalledPlugins, DriverError> {
        let mut plugins = Vec::new();
        let mut roots = Vec::new();
        let mut entries = self
            .selections()
            .filter(|entry| entry.plugin.installed)
            .peekable();
        while entries.peek().is_some() {
            let mut positions = Vec::new();
            let mut rows = Vec::new();
            for entry in entries.by_ref().take(PLUGIN_CATALOG_PAGE_LIMIT_MAX) {
                let summary = entry.summary(&target)?;
                if entry.plugin.enabled {
                    positions.push(plugins.len());
                    rows.push(FileSelection {
                        summary: summary.clone(),
                        package: entry.package_version(),
                    });
                }
                plugins.push(summary);
            }
            if rows.is_empty() {
                continue;
            }
            let purpose = if read_roots {
                Purpose::Roots
            } else {
                Purpose::Status
            };
            let request = PluginFiles { rows, purpose };
            let PluginReading::Installed(results) = request.read(service).await? else {
                return Err(invalid_reply());
            };
            if results.len() != positions.len() {
                return Err(invalid_reply());
            }
            for (index, status) in positions.into_iter().zip(results) {
                let error = match status {
                    PackageStatus::Found(root) => {
                        if root.is_some() != read_roots {
                            return Err(invalid_reply());
                        }
                        roots.extend(root);
                        continue;
                    }
                    PackageStatus::Missing => "Codex couldn't find this plugin's files.",
                    PackageStatus::Unreadable => "Couldn't read this plugin's files.",
                };
                plugins[index].load_error = NonEmptyText::new(error.to_owned());
            }
        }
        Ok(InstalledPlugins {
            target,
            plugins,
            roots,
        })
    }
}

impl Selection {
    fn package_version(&self) -> Option<PackageVersion> {
        if self.marketplace.path.is_none() != self.plugin.remote_plugin_id.is_some()
            || self.plugin.id != format!("{}@{}", self.plugin.name, self.marketplace.name)
        {
            return None;
        }
        Some(PackageVersion {
            local: self.plugin.local_version.clone(),
            remote_id: self.plugin.remote_plugin_id.clone(),
        })
    }

    pub(super) fn installation(&self) -> Option<Installation> {
        self.package_version()?
            .installation(&self.marketplace.name, &self.plugin.name)
    }

    pub(super) async fn read_details(
        &self,
        service: &CodexService,
        target: &PluginTarget,
    ) -> Result<(PluginSource, Vec<PluginItem>), DriverError> {
        let source = if self.plugin.source["type"] == "git" {
            Some(plugin_source(
                &self.marketplace.name,
                self.plugin.source["url"].as_str(),
                self.plugin.source["sha"].as_str(),
            )?)
        } else {
            None
        };
        let request = PluginFiles {
            rows: vec![FileSelection {
                summary: self.summary(target)?,
                package: self.package_version(),
            }],
            purpose: Purpose::Detail(source),
        };
        match request.read(service).await? {
            PluginReading::Detail(source, agents) => Ok((source, agents)),
            PluginReading::Installed(_) => Err(invalid_reply()),
        }
    }
}

impl PackageVersion {
    fn installation(&self, marketplace: &str, name: &str) -> Option<Installation> {
        Installation::new(
            marketplace,
            name,
            self.local.as_deref(),
            self.remote_id.as_deref(),
        )
    }
}

impl FileSelection {
    fn resolve(&self, home: &Path) -> io::Result<Option<Package>> {
        let installation = self.package.as_ref().and_then(|version| {
            version.installation(
                self.summary.marketplace.as_str(),
                self.summary.name.as_str(),
            )
        });
        match installation {
            Some(installation) => installation.resolve(home),
            None => Ok(None),
        }
    }

    fn installed(&self, home: &Path, roots: bool) -> PackageStatus {
        match self.resolve(home) {
            Ok(Some(package)) => {
                let root = roots.then(|| {
                    read_files(
                        &self.summary,
                        &package.folder,
                        &package.manifest,
                        &mut empty_items(),
                    )
                });
                PackageStatus::Found(root)
            }
            Ok(None) => PackageStatus::Missing,
            Err(error) => {
                tracing::warn!(
                    plugin = %self.summary.id.as_str(),
                    error = &error as &(dyn std::error::Error + 'static),
                    "Could not read an installed plugin"
                );
                PackageStatus::Unreadable
            }
        }
    }

    fn source(&self, home: &Path) -> io::Result<PluginSource> {
        let market = self.summary.marketplace.as_str();
        let root = home.join(MARKETPLACES);
        UpdateSource::require_native_path(&root)?;
        let record =
            child(&root, market).map_or_default(|folder| metadata(&folder, INSTALL_RECORD));
        plugin_source(
            market,
            record["source"].as_str(),
            record["revision"].as_str(),
        )
        .map_err(io::Error::other)
    }
}

impl PluginFiles {
    /// Resolve the selected versions without returning any private manifest data.
    /// A failed package remains a visible installed row. A failed detail read propagates.
    pub(crate) async fn on_disk(self, home: &Path) -> io::Result<PluginReading> {
        read_within_ceiling(home, move |home| {
            // A cached terminal can outlive the links checked when its catalog was opened.
            UpdateSource::require_native_path(home)?;
            match self.purpose {
                Purpose::Detail(source) => {
                    let [row] = self.rows.as_slice() else {
                        return Err(io::ErrorKind::InvalidInput.into());
                    };
                    let mut files = empty_items();
                    if let Some(package) = row.resolve(home)? {
                        read_files(&row.summary, &package.folder, &package.manifest, &mut files);
                    }
                    let source = match source {
                        Some(source) => source,
                        None => row.source(home)?,
                    };
                    Ok(PluginReading::Detail(source, files.agents))
                }
                Purpose::Status | Purpose::Roots => {
                    let roots = matches!(self.purpose, Purpose::Roots);
                    Ok(PluginReading::Installed(
                        self.rows
                            .iter()
                            .map(|row| row.installed(home, roots))
                            .collect(),
                    ))
                }
            }
        })
        .await
    }
}

fn invalid_reply() -> DriverError {
    plugin_failure("Codex returned an incomplete plugin inventory.")
}
