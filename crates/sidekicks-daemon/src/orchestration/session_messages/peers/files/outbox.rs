//! Snapshot admission and retirement share a durable ownership record. A
//! canceled waiter cannot delete a snapshot whose receipt committed first.

use std::fs::File;
use std::io;
use std::path::Path;

use sidekicks_platforms::{FileFacts, HeldFolder, file_facts_of};
use sidekicks_session::messaging::peers::snapshots::{self, Snapshot};
use sidekicks_store::database::connection::read_pool::ReadLength;

use super::{
    ClientUuid, Delivery, RemovalRoot, SelectedAttachment, SessionMessageService, SessionSendError,
    StoredTree, TemporaryUploads, internal, outbox_path,
};

pub(super) const PENDING: &str = "pending";
const PAYLOAD: &str = "payload";

// Publish by the verified open file. Flush both before and after the rename.
// A directory flush alone cannot commit the new name on every volume.
pub(super) fn publish(tree: &StoredTree, selected: &SelectedAttachment) -> io::Result<FileFacts> {
    let held = tree.held()?;
    let path = tree.path();
    let input = selected.open()?;
    let verified = file_facts_of(&input)?;
    let target = Path::new(PAYLOAD);
    held.rename_regular_file_while(path, Path::new(PENDING), &input, target, || {
        tree.verify()?;
        selected.open()?;
        Ok(())
    })?;
    held.flush_regular_file(path, target, verified.identity)?;
    tree.flush_ancestry()?;
    let (_, published) = tree
        .held()?
        .open_isolated_file(path, target)?
        .ok_or(io::ErrorKind::NotFound)?;
    if published
        != (FileFacts {
            changed: published.changed,
            ..verified
        })
    {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(published)
}

fn select(root: &RemovalRoot, snapshot: &Snapshot) -> io::Result<StoredTree> {
    let tree = root.select(&outbox_path(root.path(), snapshot.owner, &snapshot.key))?;
    tree.require_recorded_tree(&snapshot.folder)?;
    Ok(tree)
}

pub(super) fn open_payload(data: &Path, snapshot: &Snapshot) -> io::Result<(StoredTree, File)> {
    let tree = select(&RemovalRoot::open(data)?, snapshot)?;
    let (file, facts) = tree
        .held()?
        .open_isolated_file(tree.path(), Path::new(PAYLOAD))?
        .ok_or(io::ErrorKind::NotFound)?;
    if snapshot.published != Some(facts) || snapshot.entry != facts.identity {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok((tree, file))
}

// Before admission the file may still have its provisional name. Save its
// precise facts before a removal can leave an interrupted exclusive claim.
fn partial(tree: &StoredTree, snapshot: &Snapshot) -> io::Result<Option<FileFacts>> {
    if !tree.is_present() || snapshot.published.is_some() {
        return Ok(None);
    }
    let mut partial = None;
    let held = tree.held()?;
    for name in [PENDING, PAYLOAD] {
        if let Some((_, facts)) = held.open_isolated_file(tree.path(), Path::new(name))? {
            if snapshot.entry != facts.identity || partial.is_some() {
                return Err(io::ErrorKind::InvalidData.into());
            }
            partial = Some(facts);
        }
    }
    Ok(partial)
}

fn remove_snapshot(root: &RemovalRoot, tree: &StoredTree, snapshot: &Snapshot) -> io::Result<()> {
    if tree.is_present() {
        let held = tree.held()?;
        if let Some(facts) = snapshot.published {
            if facts.identity != snapshot.entry {
                return Err(io::ErrorKind::InvalidData.into());
            }
            for name in [PAYLOAD, PENDING] {
                if held.remove_retiring_file(tree.path(), Path::new(name), facts, |_, _, _| {
                    tree.verify()
                })? {
                    break;
                }
            }
        }
        // An unknown sibling or a changed entry is never ours to erase.
        tree.flush_ancestry()?;
        held.remove_empty(tree.path())?;
    }
    let gone = select(root, snapshot)?;
    if gone.is_present() {
        return Err(io::ErrorKind::InvalidData.into());
    }
    gone.flush_ancestry()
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
        let pending_path = outbox_path(&data, snapshot.owner, &snapshot.key).join(PENDING);
        let (root, tree, mut snapshot, partial) =
            TemporaryUploads::after_writer(pending_path, move || {
                let root = RemovalRoot::open(&data)?;
                let tree = select(&root, &snapshot)?;
                let pending = partial(&tree, &snapshot)?;
                Ok::<_, io::Error>((root, tree, snapshot, pending))
            })
            .await
            .map_err(internal)?;
        if let Some(facts) = partial {
            self.write_private(vec![snapshot.seal_partial(facts).map_err(internal)?])
                .await?;
            snapshot.published = Some(facts);
        }
        let absent_at_startup = startup && !tree.is_present();
        tokio::task::spawn_blocking(move || remove_snapshot(&root, &tree, &snapshot))
            .await
            .map_err(internal)?
            .map_err(internal)?;
        // Where directory removal cannot be flushed, retain the evidence until
        // a subsequent startup has independently observed the missing folder.
        if HeldFolder::DURABLE_DIRECTORY_FLUSH || absent_at_startup {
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
