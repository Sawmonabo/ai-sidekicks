//! The package caches are disposable. Each clear shares its tool's install lock, so it never
//! unlinks a package while an install is copying files from that cache.

use std::io;

use sidekicks_contracts::daemon::config::{
    DaemonPackageCacheReading, PackageCacheClearTarget, PackageCacheReading,
};
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_platforms::allocated_file_bytes;
use sidekicks_std::file::run_on_blocking_thread;
use sidekicks_std::missing_entry::MissingEntry as _;
use sidekicks_store::data_folder::removal::StoredTree;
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
        let folder = self.select_cache(runtime).await?;
        let folder = if clear && folder.is_present() {
            self.clear_cache(runtime, folder).await?;
            self.select_cache(runtime).await?
        } else {
            folder
        };
        let bytes = cache_bytes(folder).await?;
        Ok(PackageCacheReading {
            bytes: SafeInt::new(bytes).ok_or("the cache size cannot be represented")?,
            read_at: WireInstant::now(),
        })
    }

    async fn select_cache(&self, runtime: ScriptRuntime) -> io::Result<StoredTree> {
        let path = self.cache_folder(runtime);
        let root = self.data_folder.clone();
        run_on_blocking_thread(move || root.select(&path))
            .await
            .map_err(io::Error::from)
    }

    /// Called only after an install succeeded, while it still holds this tool's lock.
    pub(super) async fn apply_cache_limit(
        &self,
        runtime: ScriptRuntime,
        folder: StoredTree,
        limit: Option<SafeInt<1>>,
    ) -> Result<(), PortError> {
        if let Some(limit) = limit
            && cache_bytes(folder.clone()).await? > limit.get()
        {
            self.clear_cache(runtime, folder).await?;
        }
        Ok(())
    }

    async fn clear_cache(
        &self,
        runtime: ScriptRuntime,
        folder: StoredTree,
    ) -> Result<(), PortError> {
        match runtime {
            ScriptRuntime::Bun => run_on_blocking_thread(move || folder.remove()).await?,
            ScriptRuntime::Python => {
                self.command(
                    runtime,
                    None,
                    &folder,
                    &["cache", "clean"],
                    &CancellationToken::new(),
                )
                .await?;
            }
        }
        Ok(())
    }
}

async fn cache_bytes(root: StoredTree) -> io::Result<u64> {
    run_on_blocking_thread(move || allocated_bytes(&root))
        .await
        .map_err(io::Error::from)
}

fn allocated_bytes(root: &StoredTree) -> io::Result<u64> {
    if !root.is_present() {
        return Ok(0);
    }
    // Queue names only. A single cache can contain more packages than the
    // process has file handles. Bind each folder under the held root on use.
    let mut folders = vec![root.path().to_owned()];
    let mut bytes = 0_u64;
    while let Some(path) = folders.pop() {
        let folder = if path == root.path() {
            root.clone()
        } else {
            root.descendant(&path)?
        };
        if !folder.is_present() {
            continue;
        }
        folder.verify()?;
        let Some(entries) = std::fs::read_dir(folder.path()).none_if_missing()? else {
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
        folder.verify()?;
    }
    root.verify()?;
    Ok(bytes)
}
