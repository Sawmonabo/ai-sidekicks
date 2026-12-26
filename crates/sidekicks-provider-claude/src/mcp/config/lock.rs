//! Claude Code's lock on the person's config, taken as Claude Code takes it: a folder beside the
//! config, made with `mkdir`, taken over once it is more than 10 seconds old, and tried again on
//! Claude Code's own schedule until the caller's deadline. The lock is never refreshed, so its
//! holder keeps it well under the stale age.

use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use sidekicks_platforms::{HeldFolder, real_path};
use sidekicks_std::retry::jitter::{draw_jitter_sample, scale_to_unit};
use tokio::runtime::Handle;
use tokio::time::Instant;

use super::ConfigFile;

/// Claude Code's age past which a lock folder is stale: removed and taken by the next writer.
pub(crate) const CLAUDE_CONFIG_LOCK_STALE_AGE: Duration = Duration::from_secs(10);

/// Claude Code's waits between tries of a held lock, each spread by one plus a random fraction;
/// the last repeats until the deadline.
pub(crate) const CLAUDE_CONFIG_LOCK_WAITS: [Duration; 6] = [
    Duration::from_millis(200),
    Duration::from_millis(400),
    Duration::from_millis(800),
    Duration::from_millis(1600),
    Duration::from_millis(3200),
    Duration::from_millis(4000),
];

/// Claude Code's lock on its config, held until `release`; one dropped unreleased removes its
/// folder on a blocking thread.
#[derive(Debug)]
pub(crate) struct ClaudeConfigLock {
    folder: Option<(PathBuf, HeldFolder)>,
    acquired: std::time::Instant,
}

/// Why Claude Code's config lock was not taken.
#[derive(Debug, thiserror::Error)]
pub(crate) enum ClaudeConfigLockError {
    /// Another writer held the lock past the deadline.
    #[error("Claude Code's config is locked by another writer")]
    Held,
    /// The lock's folder could not be made, read or removed.
    #[error("Claude Code's config lock could not be taken")]
    Folder(#[source] io::Error),
}

impl ClaudeConfigLock {
    /// Takes the lock on `config_path`, its folder the path as given with `.lock` appended, trying
    /// on Claude Code's schedule. Fails `Held` when the next wait would pass `deadline`, and
    /// `Folder` when a file call fails.
    pub(crate) async fn take(
        file: &ConfigFile,
        deadline: Instant,
    ) -> Result<Self, ClaudeConfigLockError> {
        let mut tries = 0_usize;
        loop {
            let check = file.clone();
            let taken = tokio::task::spawn_blocking(move || try_take(&check))
                .await
                .map_err(|error| ClaudeConfigLockError::Folder(io::Error::other(error)))?
                .map_err(ClaudeConfigLockError::Folder)?;
            if let Some(lock) = taken {
                return Ok(lock);
            }
            let base = CLAUDE_CONFIG_LOCK_WAITS[tries.min(CLAUDE_CONFIG_LOCK_WAITS.len() - 1)];
            let wait = base.mul_f64(1.0 + scale_to_unit(draw_jitter_sample()));
            if Instant::now() + wait > deadline {
                return Err(ClaudeConfigLockError::Held);
            }
            tokio::time::sleep(wait).await;
            tries = tries.saturating_add(1);
        }
    }

    /// A stale or replaced lock no longer protects the pending write. Include time spent
    /// waiting for the blocking thread and for the last content check.
    pub(super) fn held_within(&self, bound: Duration) -> bool {
        self.folder.as_ref().is_some_and(|(folder, held)| {
            folder
                .symlink_metadata()
                .and_then(|metadata| metadata.modified())
                .is_ok_and(|modified| !is_stale(modified))
                && held.require_named_entry(folder).is_ok()
                && self.acquired.elapsed() <= bound
        })
    }

    /// Releases the lock by removing its folder, blocking the calling thread on the removal. Fails
    /// as the removal fails.
    pub(crate) fn release(mut self) -> io::Result<()> {
        let (folder, held) = self
            .folder
            .take()
            .expect("a lock keeps its folder until it is released or dropped");
        release(&folder, &held)
    }
}

impl Drop for ClaudeConfigLock {
    fn drop(&mut self) {
        let Some((folder, held)) = self.folder.take() else {
            return;
        };
        let remove = move || log_unremoved(release(&folder, &held));
        match Handle::try_current() {
            Ok(runtime) => drop(runtime.spawn_blocking(remove)),
            // Dropped off the runtime, where a blocking removal holds no task up.
            Err(_outside_runtime) => remove(),
        }
    }
}

fn compose_lock_folder(config_path: &Path) -> PathBuf {
    let mut folder = config_path.as_os_str().to_owned();
    folder.push(".lock");
    PathBuf::from(folder)
}

fn hold_lock(folder: &Path) -> io::Result<HeldFolder> {
    let held = HeldFolder::open(folder)?;
    held.require_named_entry(folder)?;
    Ok(held)
}

fn release(folder: &Path, held: &HeldFolder) -> io::Result<()> {
    match held.remove_empty(folder) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

// Acquire and create the guard on the same blocking thread. If the caller is canceled
// after mkdir, dropping the thread's result still releases this exact lock.
fn try_take(file: &ConfigFile) -> io::Result<Option<ClaudeConfigLock>> {
    file.verify_now()?;
    // Claude locks the original spelling even when the file itself is a link.
    let named = compose_lock_folder(&file.path);
    let parent = real_path(named.parent().ok_or(io::ErrorKind::InvalidInput)?)?;
    let selected = HeldFolder::open(&parent)?;
    let name = named.file_name().ok_or(io::ErrorKind::InvalidInput)?;
    let folder = parent.join(name);
    let acquire = || -> io::Result<ClaudeConfigLock> {
        file.verify_now()?;
        let acquired = std::time::Instant::now();
        let held = selected.create_held_private_child(&parent, name)?;
        let lock = ClaudeConfigLock {
            folder: Some((named.clone(), held)),
            acquired,
        };
        file.verify_now()?;
        Ok(lock)
    };
    match acquire() {
        Ok(lock) => return Ok(Some(lock)),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error),
    }
    let stale = || -> io::Result<()> {
        let held = hold_lock(&folder)?;
        if is_stale(folder.symlink_metadata()?.modified()?) {
            file.verify_now()?;
            selected.require_named_entry(&parent)?;
            release(&folder, &held)?;
        }
        Ok(())
    };
    if let Err(error) = stale()
        && error.kind() != io::ErrorKind::NotFound
    {
        return Err(error);
    }
    match acquire() {
        Ok(lock) => Ok(Some(lock)),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => Ok(None),
        Err(error) => Err(error),
    }
}

// Read on the wall clock, as Claude Code reads it; a time ahead of now is fresh, since Claude
// Code's precision probe sets its folder's time up to a second ahead.
fn is_stale(modified: SystemTime) -> bool {
    SystemTime::now()
        .duration_since(modified)
        .is_ok_and(|age| age > CLAUDE_CONFIG_LOCK_STALE_AGE)
}

/// Logs a lock folder's removal that failed; the folder's path stays out of the log, since it names
/// the person's home.
pub(super) fn log_unremoved(removed: io::Result<()>) {
    if let Err(error) = removed {
        tracing::warn!(
            error = &error as &(dyn std::error::Error + 'static),
            "Claude Code's config lock could not be removed"
        );
    }
}
