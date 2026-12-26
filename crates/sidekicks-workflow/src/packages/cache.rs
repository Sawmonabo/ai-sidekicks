//! The package caches are disposable. Each clear shares its tool's install lock, so it never
//! unlinks a package while an install is copying files from that cache.

use std::io;
use std::path::PathBuf;

use sidekicks_contracts::daemon::config::{
    DaemonPackageCacheReading, PackageCacheClearTarget, PackageCacheReading,
};
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_platforms::allocated_file_bytes;
use sidekicks_std::missing_entry::MissingEntry as _;
use tokio_util::sync::CancellationToken;

use super::CodePackages;
use crate::engine::ports::{PortError, ScriptRuntime};

impl CodePackages {
    /// Reads each cache once, after clearing the requested targets if any. Fails on a read,
    /// cleanup or tool error.
    pub async fn caches(
        &self,
        clear: Option<PackageCacheClearTarget>,
    ) -> Result<DaemonPackageCacheReading, PortError> {
        let bun = self
            .read_cache(
                ScriptRuntime::Bun,
                matches!(
                    clear,
                    Some(PackageCacheClearTarget::Bun | PackageCacheClearTarget::All)
                ),
            )
            .await?;
        let uv = self
            .read_cache(
                ScriptRuntime::Python,
                matches!(
                    clear,
                    Some(PackageCacheClearTarget::Uv | PackageCacheClearTarget::All)
                ),
            )
            .await?;
        let mut totals = DaemonPackageCacheReading { bun, uv };
        if let Some(host) = self.tools.host() {
            let request = crate::wsl::Request::Caches(clear);
            for (place, _) in sidekicks_platforms::wsl::statuses(host) {
                if let Some(guest) = sidekicks_platforms::wsl::request_if_running::<
                    DaemonPackageCacheReading,
                >(host, &place, &request)
                .await?
                {
                    for (total, part) in [(&mut totals.bun, guest.bun), (&mut totals.uv, guest.uv)]
                    {
                        total.bytes = SafeInt::new(total.bytes.get() + part.bytes.get())
                            .ok_or("the cache size cannot be represented")?;
                        total.read_at = WireInstant::now();
                    }
                }
            }
        }
        Ok(totals)
    }

    async fn read_cache(
        &self,
        runtime: ScriptRuntime,
        clear: bool,
    ) -> Result<PackageCacheReading, PortError> {
        let _guard = self.cache_lock(runtime).lock().await;
        if clear {
            self.clear_cache(runtime).await?;
        }
        let bytes = self.cache_bytes(runtime).await?;
        Ok(PackageCacheReading {
            bytes: SafeInt::new(bytes).ok_or("the cache size cannot be represented")?,
            read_at: WireInstant::now(),
        })
    }

    /// Called only after an install succeeded, while it still holds this tool's lock.
    pub(super) async fn apply_cache_limit(
        &self,
        runtime: ScriptRuntime,
        limit: Option<SafeInt<1>>,
    ) -> Result<(), PortError> {
        if let Some(limit) = limit
            && self.cache_bytes(runtime).await? > limit.get()
        {
            self.clear_cache(runtime).await?;
        }
        Ok(())
    }

    async fn clear_cache(&self, runtime: ScriptRuntime) -> Result<(), PortError> {
        let path = self.cache_folder(runtime);
        match runtime {
            ScriptRuntime::Bun => {
                tokio::fs::remove_dir_all(path).await.none_if_missing()?;
            }
            ScriptRuntime::Python => {
                if tokio::fs::try_exists(path).await? {
                    self.command(
                        runtime,
                        self.data_folder.path(),
                        &["cache", "clean"],
                        &CancellationToken::new(),
                    )
                    .await?;
                }
            }
        }
        Ok(())
    }

    async fn cache_bytes(&self, runtime: ScriptRuntime) -> Result<u64, PortError> {
        let root = self.cache_folder(runtime);
        Ok(tokio::task::spawn_blocking(move || allocated_bytes(root)).await??)
    }
}

fn allocated_bytes(root: PathBuf) -> io::Result<u64> {
    let mut folders = vec![root];
    let mut bytes = 0_u64;
    while let Some(folder) = folders.pop() {
        let Some(entries) = std::fs::read_dir(folder).none_if_missing()? else {
            continue;
        };
        for entry in entries {
            let entry = entry?;
            let kind = entry.file_type()?;
            if kind.is_dir() {
                folders.push(entry.path());
            } else if kind.is_file() {
                bytes = bytes.saturating_add(allocated_file_bytes(&entry.path())?);
            }
        }
    }
    Ok(bytes)
}
