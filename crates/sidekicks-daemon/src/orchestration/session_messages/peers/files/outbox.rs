//! Snapshot admission and retirement share a durable ownership record. A
//! canceled waiter cannot delete a snapshot whose receipt committed first.

use std::fs::File;
use std::io;
use std::path::Path;

use sidekicks_platforms::{FileFacts, HeldFolder};
use sidekicks_session::messaging::peers::snapshots::{self, Snapshot};
use sidekicks_store::database::connection::read_pool::ReadLength;

use super::{
    ClientUuid, Delivery, RemovalRoot, SessionMessageService, SessionSendError, StoredTree,
    TemporaryUploads, internal, outbox_path,
};

fn select(root: &RemovalRoot, snapshot: &Snapshot) -> io::Result<StoredTree> {
    let tree = root.select(&outbox_path(root.path(), snapshot.owner))?;
    tree.require_recorded_tree(&snapshot.folder)?;
    Ok(tree)
}

pub(super) fn open_payload(data: &Path, snapshot: &Snapshot) -> io::Result<(StoredTree, File)> {
    let tree = select(&RemovalRoot::open(data)?, snapshot)?;
    let (file, facts) = tree
        .held()?
        .open_isolated_file(tree.path(), Path::new(snapshot.key.as_str()))?
        .ok_or(io::ErrorKind::NotFound)?;
    if snapshot.published != Some(facts) || snapshot.entry != facts.identity {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok((tree, file))
}

// A crash after publication but before acceptance leaves the original entry
// at its final name. Record its precise facts before an exclusive removal.
fn partial(tree: &StoredTree, snapshot: &Snapshot) -> io::Result<Option<FileFacts>> {
    if !tree.is_present() || snapshot.published.is_some() {
        return Ok(None);
    }
    let name = Path::new(snapshot.key.as_str());
    let Some((_, facts)) = tree.held()?.open_isolated_file(tree.path(), name)? else {
        return Ok(None);
    };
    if snapshot.entry != facts.identity {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(Some(facts))
}

fn remove_snapshot(tree: &StoredTree, snapshot: &Snapshot) -> io::Result<bool> {
    let mut removed = false;
    if tree.is_present()
        && let Some(facts) = snapshot.published
    {
        if facts.identity != snapshot.entry {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let name = Path::new(snapshot.key.as_str());
        removed = tree
            .held()?
            .remove_retiring_file(tree.path(), name, facts, |_, _, _| tree.verify())?;
    }
    tree.flush_ancestry()?;
    Ok(removed)
}

impl SessionMessageService {
    pub(super) async fn outbound_snapshot(
        &self,
        key: ClientUuid,
    ) -> Result<Option<Snapshot>, SessionSendError> {
        self.directory
            .pool
            .read(ReadLength::Short, move |reader| {
                Snapshot::read(reader, key).map_err(SessionSendError::from)
            })
            .await
    }

    async fn clear_snapshot(&self, key: ClientUuid, startup: bool) -> Result<(), SessionSendError> {
        self.write_private(vec![snapshots::claim(&key)]).await?;
        let Some(snapshot) = self
            .outbound_snapshot(key.clone())
            .await?
            .filter(|snapshot| snapshot.retiring)
        else {
            return Ok(());
        };
        let data = self.paths.1.clone();
        let slot = outbox_path(&data, snapshot.owner).join(snapshot.key.as_str());
        let (tree, mut snapshot, partial) = TemporaryUploads::with_snapshot(slot, move || {
            let tree = select(&RemovalRoot::open(&data)?, &snapshot)?;
            let pending = partial(&tree, &snapshot)?;
            Ok::<_, io::Error>((tree, snapshot, pending))
        })
        .await
        .map_err(internal)?;
        if let Some(facts) = partial {
            self.write_private(vec![snapshot.seal_partial(facts).map_err(internal)?])
                .await?;
            snapshot.published = Some(facts);
        }
        let removed = tokio::task::spawn_blocking(move || remove_snapshot(&tree, &snapshot))
            .await
            .map_err(internal)?
            .map_err(internal)?;
        // Retain evidence until a subsequent startup observes the missing
        // file on filesystems that cannot commit removals by directory flush.
        if HeldFolder::DURABLE_DIRECTORY_FLUSH || (startup && !removed) {
            self.write_private(vec![snapshots::forget(&key)]).await?;
        }
        Ok(())
    }

    pub(super) async fn retire_snapshot(&self, key: ClientUuid) {
        if let Err(error) = self.clear_snapshot(key, false).await {
            tracing::warn!(%error, "could not retire an outgoing attachment");
        }
    }

    pub(in super::super) async fn retire_outbound_files(&self, row: &Delivery) {
        if row.binding.outgoing {
            for file in &row.binding.files {
                self.retire_snapshot(file.key.clone()).await;
            }
        }
    }

    /// Runs before live callbacks can acquire a new provisional selection.
    pub(in crate::orchestration::session_messages) async fn recover_outbox_files(
        &self,
    ) -> Result<(), SessionSendError> {
        let mut after = 0;
        loop {
            let batch = self
                .directory
                .pool
                .read(ReadLength::Short, move |reader| {
                    snapshots::pending(reader, after).map_err(SessionSendError::from)
                })
                .await?;
            if batch.is_empty() {
                return Ok(());
            }
            for (sequence, key) in batch {
                after = sequence;
                if let Err(error) = self.clear_snapshot(key, true).await {
                    tracing::warn!(%error, "could not recover an interrupted outgoing attachment");
                }
            }
        }
    }
}
