//! Codex discovers both open and closed descendants. Only open edges are
//! resumed. Materializing a rollout alone would create an open edge by default.

use std::io;
use std::path::{Path, PathBuf};

use rusqlite::{Connection, OptionalExtension as _, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sidekicks_provider::driver::import::transfer::{NativeStage, PreparedHistory};

use super::{Proof, Thread, invalid};
use crate::service::sqlite;

const DATABASE: &str = "state_5.sqlite";

// Codex retains the creator in the thread index when a revert loses the
// original header fields. These are immutable, even for shared history.
#[derive(Default, PartialEq, Eq)]
pub(super) struct Creator {
    user: Option<String>,
    account: Option<String>,
}

impl Creator {
    pub(super) fn restore(&self, meta: &mut Value) -> io::Result<()> {
        for (key, stored) in [
            ("creator_user_id", &self.user),
            ("creator_account_id", &self.account),
        ] {
            if let Some(value) = stored {
                if !meta[key].is_null() && meta[key] != value.as_str() {
                    return Err(invalid());
                }
                meta[key] = Value::String(value.clone());
            }
        }
        Ok(())
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Status {
    Open,
    Closed,
}

impl Status {
    fn stored(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Closed => "closed",
        }
    }
}

pub(super) fn archived(path: &Path) -> bool {
    path.parent()
        .is_some_and(|parent| parent.ends_with("archived_sessions"))
}

fn edge(db: &Connection, id: &str) -> io::Result<Option<(String, Status)>> {
    db.query_row(
        "SELECT parent_thread_id, status FROM thread_spawn_edges WHERE child_thread_id = ?",
        [id],
        |row| {
            let status = match row.get_ref(1)?.as_str()? {
                "open" => Status::Open,
                "closed" => Status::Closed,
                _ => return Err(rusqlite::Error::InvalidQuery),
            };
            Ok((row.get(0)?, status))
        },
    )
    .optional()
    .map_err(io::Error::other)
}

fn archive_time(db: &Connection, id: &str) -> io::Result<Option<i64>> {
    let (archived, time): (i64, Option<i64>) = db
        .query_row(
            "SELECT archived, archived_at FROM threads
         WHERE id = ? AND attached_thread_parent_id IS NULL",
            [id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .map_err(io::Error::other)?;
    if archived != i64::from(time.is_some()) {
        return Err(invalid());
    }
    Ok(time)
}

pub(super) fn read(
    root: &NativeStage,
    home: &Path,
    files: &mut [(Thread, PathBuf)],
) -> io::Result<()> {
    let standalone = files.len() == 1 && !archived(&files[0].1);
    if standalone
        && matches!(
            sidekicks_platforms::entry_identity(&home.join(DATABASE)),
            Err(error) if error.kind() == io::ErrorKind::NotFound
        )
    {
        return Ok(());
    }
    sqlite::access(home, Path::new(DATABASE), false, |db| {
        let transaction = db.transaction().map_err(io::Error::other)?;
        for (thread, path) in files {
            root.check_cancel()?;
            let id = thread.id.to_string();
            thread.creator = transaction
                .query_row(
                    "SELECT creator_user_id, creator_account_id FROM threads
                 WHERE id = ? AND attached_thread_parent_id IS NULL",
                    [&id],
                    |row| {
                        Ok(Creator {
                            user: row.get(0)?,
                            account: row.get(1)?,
                        })
                    },
                )
                .optional()
                .map_err(io::Error::other)?
                .unwrap_or_default();
            if standalone {
                continue;
            }
            let time = archive_time(&transaction, &id)?;
            if time.is_some() != archived(path) {
                return Err(invalid());
            }
            thread.archived_at = time;
            if let Some(parent) = thread.parent {
                let (stored, status) = edge(&transaction, &id)?.ok_or_else(invalid)?;
                if stored != parent.to_string() {
                    return Err(invalid());
                }
                thread.status = Some(status);
            }
        }
        transaction.commit().map_err(io::Error::other)
    })
}

fn needed(prepared: &PreparedHistory) -> io::Result<bool> {
    let proof = prepared.replay.get(&prepared.native).ok_or_else(invalid)?;
    Ok(prepared.replay.len() > 1 || serde_json::from_str::<Proof>(proof)?.archived_at.is_some())
}

// The native graph store can record an edge before either thread row exists.
// Seed it before thread/read does read-repair. Its ON CONFLICT DO NOTHING
// then preserves the captured lifecycle even if activation needs to retry.
pub(super) fn publish(
    root: &NativeStage,
    home: &Path,
    prepared: &PreparedHistory,
    activate: bool,
) -> io::Result<()> {
    if !needed(prepared)? {
        return Ok(());
    }
    sqlite::access(home, Path::new(DATABASE), true, |db| {
        let transaction = db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(io::Error::other)?;
        for (id, raw) in &prepared.replay {
            root.check_cancel()?;
            let proof: Proof = serde_json::from_str(raw)?;
            if let Some(time) = proof.archived_at {
                jiff::Timestamp::from_second(time).map_err(io::Error::other)?;
            }
            if !activate {
                let present: bool = transaction
                    .query_row(
                        "SELECT EXISTS(SELECT 1 FROM threads WHERE id = ?)",
                        [id],
                        |row| row.get(0),
                    )
                    .map_err(io::Error::other)?;
                if present {
                    return Err(io::ErrorKind::AlreadyExists.into());
                }
            }
            let prior = edge(&transaction, id)?;
            if id == &prepared.native {
                if proof.parent.is_some() || proof.status.is_some() || prior.is_some() {
                    return Err(invalid());
                }
                continue;
            }
            let parent = proof.parent.ok_or_else(invalid)?;
            let status = proof.status.ok_or_else(invalid)?;
            if !prepared.replay.contains_key(&parent) {
                return Err(invalid());
            }
            match prior {
                Some((stored, current)) if activate && stored == parent && current == status => {}
                // If Codex repaired an interrupted publication, its new edge
                // defaults to open. Check the rollout and replay before closing it.
                Some((stored, Status::Open))
                    if activate && stored == parent && status == Status::Closed => {}
                Some(_) => return Err(io::ErrorKind::AlreadyExists.into()),
                None => {
                    transaction.execute(
                        "INSERT INTO thread_spawn_edges (parent_thread_id, child_thread_id, status)
                         VALUES (?, ?, ?)",
                        params![parent, id, status.stored()],
                    ).map_err(io::Error::other)?;
                }
            }
            if !activate && edge(&transaction, id)? != Some((parent, status)) {
                return Err(invalid());
            }
        }
        if activate {
            transaction.commit()
        } else {
            transaction.rollback()
        }
        .map_err(io::Error::other)
    })
}

// After native projection, the selected path and archive bit must agree. The
// repair uses file modification time, so restore the original archive clock.
pub(super) fn verify(home: &Path, prepared: &PreparedHistory) -> io::Result<()> {
    if !needed(prepared)? {
        return Ok(());
    }
    sqlite::access(home, Path::new(DATABASE), true, |db| {
        let transaction = db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(io::Error::other)?;
        for (id, raw) in &prepared.replay {
            let proof: Proof = serde_json::from_str(raw)?;
            if let (Some(parent), Some(Status::Closed)) = (&proof.parent, proof.status) {
                transaction
                    .execute(
                        "UPDATE thread_spawn_edges SET status = 'closed'
                     WHERE child_thread_id = ? AND parent_thread_id = ? AND status = 'open'",
                        params![id, parent],
                    )
                    .map_err(io::Error::other)?;
            }
            if edge(&transaction, id)? != proof.parent.zip(proof.status) {
                return Err(invalid());
            }
            let archived = archive_time(&transaction, id)?;
            if archived.is_some() != proof.archived_at.is_some() {
                return Err(invalid());
            }
            if let Some(expected) = proof.archived_at
                && archived != Some(expected)
            {
                transaction
                    .execute(
                        "UPDATE threads SET archived_at = ? WHERE id = ? AND archived = 1",
                        params![expected, id],
                    )
                    .map_err(io::Error::other)?;
                if archive_time(&transaction, id)? != Some(expected) {
                    return Err(invalid());
                }
            }
        }
        transaction.commit().map_err(io::Error::other)
    })
}
