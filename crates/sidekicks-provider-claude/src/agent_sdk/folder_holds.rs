//! The version folders a call of the SDK runs on, each held from the check that its file is there
//! until the call lets its module go, so no sweep removes a folder a call still runs on.

use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};

use sidekicks_std::file::publish_without_replacing::require_published_file;
use sidekicks_std::file::version_folders::remove_other_versions;
use sidekicks_std::missing_entry::MissingEntry as _;

use super::{AgentSdkModule, SDK_FILE_NAME};

/// The held version folders, with the lock a folder's removal and a hold's start both take.
#[derive(Debug, Default)]
pub(super) struct FolderHolds {
    // Taken across a sweep's removals and across a hold's check that its file is there, so no
    // folder is removed between that check and its hold.
    changes: tokio::sync::Mutex<()>,
    // Each held folder, with how many holds it has.
    counts: Mutex<HashMap<PathBuf, usize>>,
}

/// One hold on a version folder, given back when the last clone of its module is dropped.
#[derive(Debug)]
pub(super) struct FolderHold {
    holds: Arc<FolderHolds>,
    folder: PathBuf,
}

impl FolderHolds {
    /// The SDK's file in `folder`, held, or `None` when absent. Fails if another kind of entry
    /// occupies the name or the file cannot be inspected.
    pub(super) async fn hold(
        self: &Arc<Self>,
        folder: &Path,
    ) -> io::Result<Option<AgentSdkModule>> {
        let _changes = self.changes.lock().await;
        if require_published_file(&folder.join(SDK_FILE_NAME))
            .await
            .none_if_missing()?
            .is_none()
        {
            return Ok(None);
        }
        Ok(Some(self.module_at(folder.to_path_buf())))
    }

    /// The module at `folder`, held, with no check that its file is there.
    pub(super) fn module_at(self: &Arc<Self>, folder: PathBuf) -> AgentSdkModule {
        *self.counts().entry(folder.clone()).or_default() += 1;
        AgentSdkModule {
            _hold: Arc::new(FolderHold {
                holds: Arc::clone(self),
                folder: folder.clone(),
            }),
            folder,
        }
    }

    /// Removes every version folder in `sdk_folder` that is neither named in `asked` nor held.
    /// Fails as `remove_other_versions` does.
    pub(super) async fn remove_unheld(
        &self,
        sdk_folder: &Path,
        asked: &[String],
    ) -> io::Result<()> {
        let _changes = self.changes.lock().await;
        let held: Vec<String> = self
            .counts()
            .keys()
            .filter_map(|folder| Some(folder.file_name()?.to_str()?.to_owned()))
            .collect();
        let kept: Vec<&str> = asked.iter().chain(&held).map(String::as_str).collect();
        remove_other_versions(sdk_folder, &kept).await
    }

    fn counts(&self) -> MutexGuard<'_, HashMap<PathBuf, usize>> {
        self.counts
            .lock()
            .expect("the held folders' lock is never held across a panic")
    }
}

impl Drop for FolderHold {
    fn drop(&mut self) {
        let mut counts = self.holds.counts();
        if let Some(count) = counts.get_mut(&self.folder) {
            *count -= 1;
            if *count == 0 {
                counts.remove(&self.folder);
            }
        }
    }
}
