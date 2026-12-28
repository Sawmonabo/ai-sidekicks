//! A restore must still see the last Move admitted here even if SQLite was lost.
//! The marker names one immutable operation. Only the database decides who owns it.
//! Losing or erasing the entire data folder also loses this evidence. An older
//! backup alone cannot say whether a move took place after that backup was made.

use std::io;

use sidekicks_contracts::session::transfer::SessionTransferId;
use sidekicks_platforms::ConditionalWrite;
use sidekicks_std::file::atomic_write::write_and_flush_while;
use sidekicks_std::file::bounded_read::FileSnapshot;
use tokio::sync::Mutex;

use super::lock::{DataFolderAccess, DataFolderLock};
use super::removal::RemovalRoot;
use crate::database::connection::read_pool::{DatabaseReadPool, ReadLength};

/// Private to this installation, outside both the backup and transient payload storage.
pub const MOVE_MARKER: &str = "last-session-move";

/// The service's one writer for the marker shared by all outgoing moves.
pub struct MoveMarker {
    folder: Mutex<DataFolderAccess>,
}

fn snapshot(root: &RemovalRoot) -> io::Result<Option<FileSnapshot>> {
    FileSnapshot::read_isolated(root.held()?, &root.path().join(MOVE_MARKER), 36)
}

fn transfer(file: &FileSnapshot) -> io::Result<SessionTransferId> {
    let text = std::str::from_utf8(&file.bytes).map_err(io::Error::other)?;
    SessionTransferId::new(text).map_err(io::Error::other)
}

/// Read under the data lock. Only an absent marker means there is nothing to prove.
/// Fails on a displaced, inaccessible or invalid record.
pub fn last_move(root: &RemovalRoot) -> io::Result<Option<SessionTransferId>> {
    snapshot(root)?.as_ref().map(transfer).transpose()
}

impl MoveMarker {
    /// Follow the current installation's lock without extending its service lifetime.
    pub fn new(lock: &DataFolderLock) -> Self {
        Self {
            folder: Mutex::new(lock.downgrade()),
        }
    }

    /// Publish before relinquishing, while this move is still in checking. Every snapshot
    /// with its terminal receipt also contains the earlier admissions, even when moves
    /// finish out of order. Refuse to overwrite evidence absent from a recreated database.
    pub async fn record(&self, reads: &DatabaseReadPool, id: SessionTransferId) -> io::Result<()> {
        let folder = self.folder.lock().await;
        let previous = folder.mutate(snapshot).await??;
        let prior = previous.as_ref().map(transfer).transpose()?;
        let current = reads
            .read(ReadLength::Short, move |db| {
                let valid = db.query_row(
                    "SELECT EXISTS(SELECT 1 FROM session_transfers
                            WHERE id=?1 AND incoming=0 AND mode='move' AND phase='checking')
                        AND (?2 IS NULL OR EXISTS(SELECT 1 FROM session_transfers
                            WHERE id=?2 AND incoming=0 AND mode='move'))",
                    (id.to_string(), prior.map(|op| op.to_string())),
                    |row| row.get::<_, bool>(0),
                )?;
                Ok::<_, Box<dyn std::error::Error + Send + Sync>>(valid)
            })
            .await
            .map_err(io::Error::other)?;
        if !current {
            return Err(io::Error::other(
                "The session move record is missing or changed",
            ));
        }
        folder
            .mutate(move |root| {
                write_and_flush_while(
                    &root.path().join(MOVE_MARKER),
                    id.to_string().as_bytes(),
                    root.held()?,
                    ConditionalWrite::Private(previous.as_ref().map(FileSnapshot::file)),
                    || root.verify().map(|()| true),
                    || true,
                )
                .map_err(io::Error::other)?
                .ok_or(io::ErrorKind::InvalidData)?;
                root.verify()
            })
            .await?
    }
}
