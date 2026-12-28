//! One private record binds recovery to this computer's complete set of Move owners.
//! It does not grant ownership. Losing or erasing the whole data folder also loses
//! this evidence. A backup alone cannot say whether a later move took place.

use std::error::Error;
use std::io;
use std::path::Path;

use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use sidekicks_contracts::session::transfer::{
    SessionTransferId, SessionTransferMode, SessionTransferPlan,
};
use sidekicks_platforms::ConditionalWrite;
use sidekicks_std::file::atomic_write::{write_and_flush, write_and_flush_while};
use sidekicks_std::file::bounded_read::FileSnapshot;
use tokio::sync::Mutex;

use super::lock::{DataFolderAccess, DataFolderLock};
use super::removal::RemovalRoot;
use crate::database::connection::read_pool::{DatabaseReadPool, ReadLength};

type Failure = Box<dyn Error + Send + Sync>;

/// Private to this installation, outside both the backup and transient payload storage.
pub const MOVE_MARKER: &str = "session-move-owners";

/// Serialize only the publication of a Move and its durable evidence.
pub struct MoveMarker {
    folder: Mutex<DataFolderAccess>,
}

/// The three transactions that can change ownership of the original session.
#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum MoveChange {
    /// Forward to the destination before requesting activation.
    Relinquish,
    /// Accept a Move, including a return to a previous owner.
    Activate,
    /// Resume locally after a confirmed nonactivation.
    HandBack,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Attempt {
    id: SessionTransferId,
    change: MoveChange,
    #[serde(deserialize_with = "Option::deserialize")]
    before: Option<String>,
}

#[derive(Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Evidence {
    #[serde(deserialize_with = "Option::deserialize")]
    owners: Option<String>,
    #[serde(deserialize_with = "Option::deserialize")]
    attempt: Option<Attempt>,
}

fn changed() -> io::Error {
    io::Error::other("The session move records do not match this computer")
}

fn snapshot(root: &RemovalRoot) -> io::Result<Option<FileSnapshot>> {
    FileSnapshot::read_isolated(root.held()?, &root.path().join(MOVE_MARKER), 512)
}

fn decode(file: Option<&FileSnapshot>) -> io::Result<Evidence> {
    file.map(|file| serde_json::from_slice(&file.bytes))
        .transpose()
        .map(Option::unwrap_or_default)
        .map_err(io::Error::other)
}

// Hash one framed row at a time in session order. Opening and Complete share
// the same forwarding owner. A hand-back instead binds that revision locally.
// The optional replacement is the exact owner the pending transaction will write.
fn owners(db: &Connection, next: Option<&Attempt>) -> rusqlite::Result<Option<String>> {
    let mut statement = db.prepare(
        "WITH replacement AS (
             SELECT session_id, CASE WHEN ?2 THEN machine_id END AS machine_id,
                    revision, id AS transfer_id
               FROM session_transfers WHERE id=?1 AND mode='move'
         ), owners AS (
             SELECT session_id, machine_id, revision, transfer_id FROM session_owners
              WHERE session_id NOT IN (SELECT session_id FROM replacement)
             UNION ALL SELECT * FROM replacement
         )
         SELECT json_array(o.session_id, o.machine_id, o.revision, o.transfer_id,
                           t.incoming, t.machine_id, t.pin, t.request_digest, t.inventory_digest)
           FROM owners o JOIN session_transfers t ON t.id=o.transfer_id
          WHERE t.mode='move' ORDER BY o.session_id",
    )?;
    let mut rows = statement.query((
        next.map(|op| op.id.to_string()),
        next.is_some_and(|op| op.change == MoveChange::Relinquish),
    ))?;
    let mut digest = blake3::Hasher::new();
    let mut present = false;
    while let Some(row) = rows.next()? {
        let entry: String = row.get(0)?;
        digest.update(entry.as_bytes()).update(b"\n");
        present = true;
    }
    Ok(present.then(|| digest.finalize().to_hex().to_string()))
}

impl Attempt {
    // Only an intact installation can prove that an interrupted publication did
    // not commit. Never infer this from an old backup or SQLite's recovered rows.
    fn eligible(&self, db: &Connection, interrupted: bool) -> rusqlite::Result<bool> {
        db.query_row(
            "SELECT EXISTS(SELECT 1 FROM session_transfers t
              WHERE id=?1 AND mode='move' AND incoming=?2 AND
                ((?3 AND phase='opening' AND EXISTS(SELECT 1 FROM session_owners o
                   WHERE o.transfer_id=t.id AND o.machine_id=t.machine_id AND o.revision=t.revision))
                OR (NOT ?3 AND (phase='checking'
                   OR (?4 AND phase IN ('sending','canceled','failed'))))))",
            (self.id.to_string(), self.change == MoveChange::Activate,
             self.change == MoveChange::HandBack, interrupted),
            |row| row.get(0),
        )
    }
}

impl Evidence {
    fn current(&self, db: &Connection) -> Result<Option<String>, Failure> {
        let current = owners(db, None)?;
        if self.owners == current {
            return Ok(current);
        }
        if let Some(op) = &self.attempt
            && op.before == current
            && op.eligible(db, true)?
            && owners(db, Some(op))? == self.owners
        {
            return Ok(current);
        }
        Err(changed().into())
    }

    fn replace(
        &self,
        root: &RemovalRoot,
        previous: Option<&FileSnapshot>,
    ) -> io::Result<FileSnapshot> {
        write_and_flush_while(
            &root.path().join(MOVE_MARKER),
            &serde_json::to_vec(self)?,
            root.held()?,
            ConditionalWrite::Private(previous.map(FileSnapshot::file)),
            || root.verify().map(|()| true),
            || true,
        )
        .map_err(io::Error::other)?
        .ok_or_else(changed)
    }
}

/// A rebuilt file must prove every current owner, including moves other than the
/// most recent. Neither an old Checking row nor missing rows prove a rollback.
pub fn verify_recovered(root: &RemovalRoot, recovered: &Connection) -> Result<(), Failure> {
    let evidence = decode(snapshot(root)?.as_ref())?;
    if evidence.owners != owners(recovered, None)? {
        return Err(changed().into());
    }
    Ok(())
}

/// An online snapshot with no outstanding operations must account for the
/// installation's moves before it can replace the last usable backup.
pub fn verify_settled_snapshot(
    root: &RemovalRoot,
    snapshot_db: &Connection,
) -> Result<(), Failure> {
    let evidence = decode(snapshot(root)?.as_ref())?;
    evidence.current(snapshot_db)?;
    Ok(())
}

/// Bind the replacement record to the accepted candidate. The restore journal
/// exchanges this private file and SQLite together, including on rollback.
pub fn stage_evidence(
    root: &RemovalRoot,
    live: Option<&Connection>,
    candidate: &Connection,
    stage: &Path,
) -> Result<(), Failure> {
    let evidence = decode(snapshot(root)?.as_ref())?;
    let target = owners(candidate, None)?;
    if evidence.owners.is_some() && evidence.owners != target {
        let Some(db) = live else {
            return Err(changed().into());
        };
        let original = evidence.current(db)?;
        if original.is_some() && original != target {
            return Err(changed().into());
        }
    }
    let settled = Evidence {
        owners: target,
        attempt: None,
    };
    write_and_flush(
        &stage.join(MOVE_MARKER),
        &serde_json::to_vec(&settled)?,
        0o600,
    )?;
    Ok(())
}

impl MoveMarker {
    /// Follow the current installation's lock without extending its service lifetime.
    pub fn new(lock: &DataFolderLock) -> Self {
        Self {
            folder: Mutex::new(lock.downgrade()),
        }
    }

    /// Persist the exact projected ownership before allowing the corresponding
    /// SQLite publication to start. A lost reply leaves the target protected.
    pub async fn publish<T, E>(
        &self,
        reads: &DatabaseReadPool,
        plan: &SessionTransferPlan,
        change: MoveChange,
        publication: impl Future<Output = Result<T, E>>,
    ) -> io::Result<Result<T, E>> {
        if plan.mode != SessionTransferMode::Move {
            return Ok(publication.await);
        }
        let folder = self.folder.lock().await;
        let previous = folder.mutate(snapshot).await??;
        let evidence = decode(previous.as_ref())?;
        let id = plan.transfer_id;
        let pending = reads
            .read(ReadLength::Long, move |db| {
                let tx = db.unchecked_transaction()?;
                let op = Attempt {
                    id,
                    change,
                    before: evidence.current(&tx)?,
                };
                if !op.eligible(&tx, false)? {
                    return Err::<_, Failure>(changed().into());
                }
                let owners = owners(&tx, Some(&op))?;
                if owners.is_none() || owners == op.before {
                    return Err(changed().into());
                }
                Ok(Evidence {
                    owners,
                    attempt: Some(op),
                })
            })
            .await
            .map_err(io::Error::other)?;
        let written = folder
            .mutate(move |root| {
                let file = pending.replace(root, previous.as_ref())?;
                Ok::<_, io::Error>((file, pending))
            })
            .await??;
        let result = publication.await;
        // The target already matches a successful commit. On an error, consult
        // the original database, since the writer might merely have lost the reply.
        if result.is_err() {
            let (file, pending) = written;
            let owners = reads
                .read(ReadLength::Long, move |db| {
                    let tx = db.unchecked_transaction()?;
                    pending.current(&tx)
                })
                .await
                .map_err(io::Error::other)?;
            folder
                .mutate(move |root| {
                    Evidence {
                        owners,
                        attempt: None,
                    }
                    .replace(root, Some(&file))
                })
                .await??;
        }
        Ok(result)
    }
}
