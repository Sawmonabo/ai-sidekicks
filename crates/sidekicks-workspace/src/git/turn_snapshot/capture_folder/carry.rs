//! A move records both capture folder names before it commits. A restart can then finish an
//! interrupted rename even if the old repository itself has become inaccessible.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};
use sidekicks_contracts::release_manifest::Sha256Hex;
use sidekicks_contracts::repo::mount::RepoMountId;
use sidekicks_std::mutex_lock::lock;
use tokio::sync::OwnedMutexGuard;

use super::capture_folder_name;

/// One step of a committed move, kept until every owner has the new name.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CaptureMove {
    /// The old common folder as stored in run contexts and command windows.
    pub(crate) from: PathBuf,
    old_name: Sha256Hex,
    new_name: Sha256Hex,
}

impl CaptureMove {
    /// Resolves both names while the move can still leave the old captures where they are.
    pub(crate) async fn resolve(
        lineage_id: RepoMountId,
        from: &Path,
        to: &Path,
    ) -> io::Result<Self> {
        let name = |digest| Sha256Hex::new(digest).expect("a capture name is a SHA-256 digest");
        Ok(Self {
            from: from.to_owned(),
            old_name: name(capture_folder_name(lineage_id, from).await?),
            new_name: name(capture_folder_name(lineage_id, to).await?),
        })
    }
}

/// A chain of moves in one mount lineage, oldest name first.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CaptureCarry {
    lineage_id: RepoMountId,
    old_names: Vec<String>,
    new_name: String,
    moved_to: PathBuf,
}

impl CaptureCarry {
    /// The rename a move or a restart owes. A move back to an earlier folder keeps that name.
    pub(crate) fn from_moves(
        lineage_id: RepoMountId,
        moves: &[CaptureMove],
        moved_to: PathBuf,
    ) -> Option<Self> {
        let mut carry = Self {
            lineage_id,
            old_names: Vec::new(),
            new_name: moves.last()?.new_name.as_str().to_owned(),
            moved_to,
        };
        for step in moves {
            carry.add_old_name(step.old_name.as_str());
            carry.add_old_name(step.new_name.as_str());
        }
        Some(carry)
    }

    fn add_old_name(&mut self, name: &str) {
        if !self.holds_name(name) {
            self.old_names.push(name.to_owned());
        }
    }

    /// The lineage whose folders and rows move.
    pub(crate) fn lineage_id(&self) -> RepoMountId {
        self.lineage_id
    }

    /// The earlier names in this lineage, oldest first.
    pub(crate) fn old_names(&self) -> &[String] {
        &self.old_names
    }

    /// The name at the new location.
    pub(crate) fn new_name(&self) -> &str {
        &self.new_name
    }

    /// Whether the move changed the common folder's name.
    pub(crate) fn is_rename(&self) -> bool {
        !self.old_names.is_empty()
    }

    /// The common folder that provides objects after the move.
    pub(crate) fn moved_to(&self) -> &Path {
        &self.moved_to
    }

    fn holds_name(&self, name: &str) -> bool {
        self.new_name == name || self.old_names.iter().any(|old_name| old_name == name)
    }

    fn covers(&self, other: &Self) -> bool {
        self.holds_name(&other.new_name) && other.old_names.iter().all(|name| self.holds_name(name))
    }
}

/// The capture folders a move is about to rename or a committed move still owes.
#[derive(Debug, Default)]
pub(crate) struct CaptureCarries {
    pending: Mutex<Vec<HeldCarry>>,
}

// A pending carry of a mount, and while its move's write is out, that write.
#[derive(Debug)]
struct HeldCarry {
    repo_mount_id: RepoMountId,
    carry: CaptureCarry,
    write: Option<MoveWrite>,
}

// A move waiting for its database write. Readers must see the outcome before renaming anything.
#[derive(Debug)]
struct MoveWrite {
    replaced_repo_mount_id: RepoMountId,
    lock: Arc<tokio::sync::Mutex<()>>,
}

// What an opener finds pending for a capture folder name.
pub(super) enum PendingCarry {
    // A carry whose write committed, to carry before opening.
    Written(CaptureCarry),
    // The lock of a move's write still out, to wait on before looking again.
    Awaited(Arc<tokio::sync::Mutex<()>>),
}

impl CaptureCarries {
    /// Registers a committed move that the next start must finish.
    pub(crate) fn expect_record(&self, repo_mount_id: RepoMountId, carry: CaptureCarry) {
        Self::hold_made(&mut lock(&self.pending), repo_mount_id, carry);
    }

    /// Makes openers wait for the outcome of this move, including those reading earlier names
    /// of the mount it replaces.
    pub(crate) fn expect_write(
        &self,
        replaced_repo_mount_id: RepoMountId,
        repo_mount_id: RepoMountId,
        carry: CaptureCarry,
    ) -> CaptureCarryWrite<'_> {
        let write_lock = Arc::new(tokio::sync::Mutex::new(()));
        let hold = Arc::clone(&write_lock)
            .try_lock_owned()
            .expect("a lock no one else holds yet is free");
        lock(&self.pending).push(HeldCarry {
            repo_mount_id,
            carry: carry.clone(),
            write: Some(MoveWrite {
                replaced_repo_mount_id,
                lock: Arc::clone(&write_lock),
            }),
        });
        CaptureCarryWrite {
            carries: self,
            carry,
            replaced_repo_mount_id,
            repo_mount_id,
            write: Some((write_lock, hold)),
        }
    }

    /// Ends every written carry `carry` covers, once the rows name the newest folder.
    pub(crate) fn finish(&self, carry: &CaptureCarry) {
        lock(&self.pending).retain(|held| held.write.is_some() || !carry.covers(&held.carry));
    }

    // Holds the written `carry` of the mount `repo_mount_id` in place of every written carry it
    // covers, unless it renames nothing.
    fn hold_made(pending: &mut Vec<HeldCarry>, repo_mount_id: RepoMountId, carry: CaptureCarry) {
        if !carry.is_rename() {
            return;
        }
        pending.retain(|held| held.write.is_some() || !carry.covers(&held.carry));
        pending.push(HeldCarry {
            repo_mount_id,
            carry,
            write: None,
        });
    }

    // What is pending for the capture folder name `name`, of one lineage: the lock of a move's
    // write still out that it waits on, or else the written carry it is an end of.
    pub(super) fn pending(&self, name: &str) -> Option<PendingCarry> {
        let pending = lock(&self.pending);
        let is_written_on = |replaced_repo_mount_id: RepoMountId| {
            pending.iter().any(|held| {
                held.write.is_none()
                    && held.repo_mount_id == replaced_repo_mount_id
                    && held.carry.holds_name(name)
            })
        };
        let awaited = pending.iter().find_map(|held| {
            let write = held.write.as_ref()?;
            (held.carry.holds_name(name) || is_written_on(write.replaced_repo_mount_id))
                .then(|| Arc::clone(&write.lock))
        });
        if let Some(write_lock) = awaited {
            return Some(PendingCarry::Awaited(write_lock));
        }
        pending
            .iter()
            .find(|held| held.write.is_none() && held.carry.holds_name(name))
            .map(|held| PendingCarry::Written(held.carry.clone()))
    }

    // Takes the move's write `write_lock` names out of the pending carries.
    fn remove_write(pending: &mut Vec<HeldCarry>, write_lock: &Arc<tokio::sync::Mutex<()>>) {
        pending.retain(|held| {
            !held
                .write
                .as_ref()
                .is_some_and(|write| Arc::ptr_eq(&write.lock, write_lock))
        });
    }
}

/// A move's carry held pending while its write is out. [`written`](Self::written) once the write
/// commits; dropped otherwise, which withdraws it. Either way an opener waiting on it looks again
/// only once the pending carries say what the write did.
pub(crate) struct CaptureCarryWrite<'a> {
    /// The pending carries it is held in.
    carries: &'a CaptureCarries,
    /// The move's own carry.
    carry: CaptureCarry,
    /// The mount the move ends.
    replaced_repo_mount_id: RepoMountId,
    /// The mount the move makes.
    repo_mount_id: RepoMountId,
    /// The write's lock and its hold, until the write's end is known.
    write: Option<(Arc<tokio::sync::Mutex<()>>, OwnedMutexGuard<()>)>,
}

impl CaptureCarryWrite<'_> {
    /// Releases waiting openers once the carry covers this move and all earlier unfinished moves.
    pub(crate) fn written(mut self) -> CaptureCarry {
        let write = self.write.take();
        let mut pending = lock(&self.carries.pending);
        if let Some((write_lock, _)) = &write {
            CaptureCarries::remove_write(&mut pending, write_lock);
        }
        let mut chain = self.carry.clone();
        chain.old_names.clear();
        pending.retain(|held| {
            let taken = held.write.is_none() && held.repo_mount_id == self.replaced_repo_mount_id;
            if taken {
                for name in held.carry.old_names() {
                    chain.add_old_name(name);
                }
                chain.add_old_name(held.carry.new_name());
            }
            !taken
        });
        for name in self.carry.old_names() {
            chain.add_old_name(name);
        }
        CaptureCarries::hold_made(&mut pending, self.repo_mount_id, chain.clone());
        drop(pending);
        drop(write);
        chain
    }
}

impl Drop for CaptureCarryWrite<'_> {
    fn drop(&mut self) {
        if let Some((write_lock, hold)) = self.write.take() {
            let mut pending = lock(&self.carries.pending);
            CaptureCarries::remove_write(&mut pending, &write_lock);
            drop(pending);
            drop(hold);
        }
    }
}
