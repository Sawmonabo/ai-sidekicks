//! Coordinate with Codex's own rollout writers, including independent CLI processes.
//! The shared coordination lock protects acquisition from Codex's stale-lock sweep.
//! Leave empty markers for that sweep, never unlink a lock another writer may open.

use std::fs::File;
use std::io;
use std::path::Path;

use sidekicks_platforms::HeldFolder;
use uuid::Uuid;

pub(super) fn acquire(
    home: &Path,
    threads: impl IntoIterator<Item = Uuid>,
) -> io::Result<Vec<File>> {
    let path = home.join("thread-writer-locks");
    let folder = match HeldFolder::open_stored(home, &path) {
        Ok(folder) => folder,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            HeldFolder::open_stored(home, home)?
                .create_held_private_child(home, "thread-writer-locks".as_ref())?
        }
        Err(error) => return Err(error),
    };
    let open = |name: &Path| -> io::Result<File> {
        match folder.open_isolated_file(&path, name)? {
            Some((file, _)) => Ok(file),
            None => folder
                .create_empty_child(&path, name)
                .map_err(io::Error::other),
        }
    };
    let coordination = open(Path::new(".coordination.lock"))?;
    coordination.try_lock_shared()?;
    let mut locks = Vec::new();
    for thread in threads {
        let file = open(Path::new(&format!("{thread}.lock")))?;
        file.try_lock()?;
        locks.push(file);
    }
    folder.require_named_entry(&path)?;
    Ok(locks)
}
