//! Keep the selected operation and its private payload bound across each batch.
//! A WSL guest receives only a path below the mounted data directory.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use sidekicks_platforms::HeldFolder;
use sidekicks_store::data_folder::removal::{CaptureSpace, StoredTree};
use tokio_util::sync::CancellationToken;

/// Operation storage selected by the caller. Refuse redirected or canceled work.
#[derive(Clone)]
pub struct WorkspacePayload {
    owner: Owner,
    pub(super) guest_admission: Option<CaptureSpace>,
    pub(super) cancel: CancellationToken,
}

#[derive(Clone)]
enum Owner {
    Local(StoredTree),
    Guest(PathBuf, Arc<HeldFolder>, Arc<HeldFolder>),
}

impl WorkspacePayload {
    /// Retain the original selection through every filesystem mutation.
    pub fn new(folder: StoredTree, cancel: &CancellationToken) -> Self {
        Self {
            owner: Owner::Local(folder),
            guest_admission: None,
            cancel: cancel.clone(),
        }
    }

    pub(super) fn mounted(path: PathBuf, cancel: CancellationToken) -> io::Result<Self> {
        let parent = path.parent().ok_or(io::ErrorKind::InvalidInput)?;
        let parent = Arc::new(HeldFolder::open(parent)?);
        let folder = Arc::new(HeldFolder::open(&path)?);
        let owner = Owner::Guest(path, parent, folder);
        Ok(Self {
            owner,
            cancel,
            guest_admission: None,
        })
    }

    pub(in crate::git) fn check(&self) -> io::Result<()> {
        canceled(&self.cancel)?;
        match &self.owner {
            Owner::Local(tree) => tree.held().map(drop),
            Owner::Guest(path, parent, folder) => {
                parent.require_named_entry(path.parent().ok_or(io::ErrorKind::InvalidInput)?)?;
                folder.require_named_entry(path)
            }
        }
    }

    // Called only from a blocking capture worker. Mounted payloads charge the
    // same host ledger as uploads and native source writes.
    pub(super) fn reserve(&self, bytes: u64) -> io::Result<Box<dyn Send>> {
        self.check()?;
        match &self.owner {
            Owner::Local(tree) => tree.reserve_capture(bytes),
            Owner::Guest(..) => self
                .guest_admission
                .as_ref()
                .ok_or(io::ErrorKind::InvalidData)?(bytes),
        }
    }

    pub(super) fn path(&self) -> &Path {
        match &self.owner {
            Owner::Local(tree) => tree.path(),
            Owner::Guest(path, ..) => path,
        }
    }
}

pub(super) fn canceled(cancel: &CancellationToken) -> io::Result<()> {
    if cancel.is_cancelled() {
        return Err(io::ErrorKind::Interrupted.into());
    }
    Ok(())
}
