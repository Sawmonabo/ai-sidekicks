//! A database backup has session history but none of the transient transfer trees.
//! Under the data lock, keep settled local receipts and refuse to roll an owner back.

use std::error::Error;
use std::io;
use std::path::Path;

use rusqlite::types::Value;
use rusqlite::{Connection, OpenFlags, OptionalExtension as _, Row, params_from_iter};
use sidekicks_store::data_folder::removal::RemovalRoot;
use sidekicks_store::data_folder::transfer::{stage_evidence, verify_settled_snapshot};

type Failure = Box<dyn Error + Send + Sync>;

const CHANGED: &str = "Session ownership has changed. Choose a more recent backup";
const PENDING: &str = "Finish the session transfer on this computer before restoring";
const INCOMPLETE: &str = "Choose a backup made after the session transfers finished";

/// An outbound move changes ownership before activation. A confirmed hand-back
/// keeps its revision with a local owner. Later moves can supersede either receipt.
pub(in crate::database_file) const OWNER_CONFLICT: &str = "
    EXISTS (SELECT 1 FROM session_owners o
            LEFT JOIN session_transfers t ON t.id=o.transfer_id
            WHERE t.id IS NULL OR o.revision<>t.revision OR o.session_id<>t.destination_session_id
               OR NOT ((t.incoming=1 AND t.phase='complete' AND o.machine_id IS NULL)
                    OR (t.incoming=0 AND t.mode='move' AND
                       ((t.phase IN ('opening','complete') AND o.machine_id IS t.machine_id)
                         OR (t.phase='failed' AND o.machine_id IS NULL)))))
    OR EXISTS (SELECT 1 FROM session_transfers t
               LEFT JOIN session_owners o ON o.session_id=t.destination_session_id
               WHERE ((t.incoming=1 AND t.phase='complete')
                   OR (t.incoming=0 AND t.mode='move' AND t.phase IN ('opening','complete')))
                 AND (o.session_id IS NULL OR o.revision<t.revision
                      OR (o.revision=t.revision AND o.transfer_id<>t.id)))";

/// Check the latest receipt for each session and the ownership it requires.
pub(super) fn check_owners(db: &Connection) -> Result<(), Failure> {
    if db.query_row(&format!("SELECT {OWNER_CONFLICT}"), [], |row| {
        row.get::<_, bool>(0)
    })? {
        return Err("Session ownership records are incomplete".into());
    }
    Ok(())
}

/// Reconcile the staged database with this installation under the original data lock.
pub(super) fn prepare(
    root: &RemovalRoot,
    live: Option<&Connection>,
    staged: &Path,
) -> io::Result<()> {
    let mut db = Connection::open_with_flags(
        staged,
        OpenFlags::SQLITE_OPEN_READ_WRITE
            | OpenFlags::SQLITE_OPEN_NOFOLLOW
            | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(io::Error::other)?;
    db.execute_batch("PRAGMA trusted_schema=OFF; PRAGMA foreign_keys=ON;")
        .map_err(io::Error::other)?;
    let transaction = db.transaction().map_err(io::Error::other)?;
    reconcile(live, &transaction).map_err(io::Error::other)?;
    check_owners(&transaction).map_err(io::Error::other)?;
    let stage = staged.parent().ok_or(io::ErrorKind::InvalidInput)?;
    stage_evidence(root, live, &transaction, stage).map_err(io::Error::other)?;
    transaction.commit().map_err(io::Error::other)?;
    db.close().map_err(|(_, error)| io::Error::other(error))
}

fn reconcile(live: Option<&Connection>, staged: &Connection) -> Result<(), Failure> {
    if let Some(local) = live {
        check_owners(local)?;
        let unfinished: bool = local.query_row(
            "SELECT EXISTS(SELECT 1 FROM session_transfers
                           WHERE phase NOT IN ('complete','canceled','failed')
                              OR (storage IS NOT NULL AND COALESCE(json_extract(storage,'$.retired'),0)=0))
                 OR EXISTS(SELECT 1 FROM session_transfer_blocks)",
            [], |row| row.get(0),
        )?;
        if unfinished {
            return Err(PENDING.into());
        }
        if local.query_row(
            "SELECT EXISTS(SELECT 1 FROM session_transfers)",
            [],
            |row| row.get(0),
        )? {
            if machine(local)? == machine(staged)? {
                if !same_owners(local, staged)? {
                    return Err(CHANGED.into());
                }
                return keep_local_receipts(local, staged);
            }
            // A foreign backup can replace an unrelated canceled Copy. Never
            // transplant this installation's ownership or unfinished cleanup.
            let owns: bool =
                local.query_row("SELECT EXISTS(SELECT 1 FROM session_owners)", [], |row| {
                    row.get(0)
                })?;
            if owns {
                return Err(
                    "This computer has session ownership records from a different installation"
                        .into(),
                );
            }
            let cleanup: bool = local.query_row(
                "SELECT EXISTS(SELECT 1 FROM session_transfers WHERE discard_pending=1)",
                [],
                |row| row.get(0),
            )?;
            if cleanup {
                return Err(PENDING.into());
            }
        }
    }
    if pending(staged)? {
        return Err(INCOMPLETE.into());
    }
    // There is no local cleanup to resume. A backup must never direct a
    // removal on disk or send a pending discard to a different computer.
    staged.execute_batch("DELETE FROM session_transfer_blocks;
        UPDATE session_transfers SET storage=NULL, retry=0, lost_generation=NULL, discard_pending=0
         WHERE storage IS NOT NULL OR retry<>0 OR lost_generation IS NOT NULL OR discard_pending<>0;")?;
    Ok(())
}

/// A published copy must be usable without this installation's transfer folders.
/// Check the completed SQLite snapshot, even when a transfer has since finished.
pub fn verify_backup_snapshot(data: &Path, db: &Connection) -> Result<(), Failure> {
    super::verify_restore_database(db)?;
    if pending(db)? {
        return Err("A session transfer is in progress. Back up again when it finishes".into());
    }
    verify_settled_snapshot(&RemovalRoot::open(data)?, db)
}

fn pending(db: &Connection) -> rusqlite::Result<bool> {
    db.query_row(
        "SELECT EXISTS(SELECT 1 FROM session_transfers
                       WHERE phase NOT IN ('complete','canceled','failed'))",
        [],
        |row| row.get(0),
    )
}

fn machine(db: &Connection) -> rusqlite::Result<Option<String>> {
    db.query_row(
        "SELECT machine_id FROM local_machine WHERE singleton=1",
        [],
        |row| row.get(0),
    )
    .optional()
}

fn values(row: &Row<'_>) -> rusqlite::Result<Vec<Value>> {
    (0..row.as_ref().column_count())
        .map(|index| row.get(index))
        .collect()
}

fn same_owners(local: &Connection, staged: &Connection) -> rusqlite::Result<bool> {
    let sql = "SELECT session_id, machine_id, revision, transfer_id FROM session_owners ORDER BY session_id";
    let mut owners = local.prepare(sql)?;
    let mut backup = staged.prepare(sql)?;
    let mut left = owners.query_map([], values)?;
    let mut right = backup.query_map([], values)?;
    loop {
        match (left.next().transpose()?, right.next().transpose()?) {
            (None, None) => return Ok(true),
            (Some(a), Some(b)) if a == b => (),
            _ => return Ok(false),
        }
    }
}

fn keep_local_receipts(local: &Connection, staged: &Connection) -> Result<(), Failure> {
    // A snapshot taken during a transfer is usable once the same operation
    // settled here, provided its owner still agrees. Never requeue that job.
    let mut saved = staged.prepare(
        "SELECT id, incoming, mode, session_id, destination_session_id, machine_id,
                revision, request_digest, phase FROM session_transfers",
    )?;
    let mut settled = local.prepare(
        "SELECT EXISTS(SELECT 1 FROM session_transfers WHERE id=?1 AND incoming=?2 AND mode=?3
            AND session_id=?4 AND destination_session_id=?5 AND machine_id=?6 AND revision=?7
            AND request_digest=?8 AND (?9 NOT IN ('complete','canceled','failed') OR phase=?9))",
    )?;
    for row in saved.query_map([], values)? {
        if !settled.query_row(params_from_iter(row?), |row| row.get::<_, bool>(0))? {
            return Err(CHANGED.into());
        }
    }
    staged.execute_batch(
        "PRAGMA defer_foreign_keys=ON;
        DELETE FROM session_transfer_blocks;
        DELETE FROM session_transfers;",
    )?;
    const COLUMNS: &str = "accepted,id,session_id,destination_session_id,machine_id,incoming,
        revision,mode,phase,pin,request_digest,inventory_digest,plan,verified,total,retry,
        reason,storage,lost_generation,discard_pending";
    let mut receipts = local.prepare(&format!("SELECT {COLUMNS} FROM session_transfers"))?;
    let mut keep = staged.prepare(&format!(
        "INSERT INTO session_transfers({COLUMNS}) VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?)"
    ))?;
    for row in receipts.query_map([], values)? {
        keep.execute(params_from_iter(row?))?;
    }
    Ok(())
}
