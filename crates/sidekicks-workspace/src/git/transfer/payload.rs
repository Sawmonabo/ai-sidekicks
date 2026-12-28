//! Keep the selected operation and its private payload bound across each batch.
//! A WSL guest receives only a path below the mounted data directory.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use sidekicks_platforms::HeldFolder;
use sidekicks_store::data_folder::removal::StoredTree;
use tokio_util::sync::CancellationToken;

/// Operation storage selected by the caller. Refuse redirected or canceled work.
#[derive(Clone)]
pub struct WorkspacePayload {
    owner: Owner,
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
            cancel: cancel.clone(),
        }
    }

    pub(super) fn mounted(path: PathBuf, cancel: CancellationToken) -> io::Result<Self> {
        let parent = path.parent().ok_or(io::ErrorKind::InvalidInput)?;
        let owner = Owner::Guest(
            path.clone(),
            Arc::new(HeldFolder::open(parent)?),
            Arc::new(HeldFolder::open(&path)?),
        );
        Ok(Self { owner, cancel })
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
