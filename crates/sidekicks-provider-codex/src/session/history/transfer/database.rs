//! Access only native databases already created by the selected Codex installation.

use std::io;
use std::path::Path;
use std::time::Duration;

use rusqlite::{Connection, OpenFlags};
use sidekicks_platforms::{EntryIdentity, HeldFolder, entry_identity, file_facts};

use super::invalid;

// Closing another handle can release SQLite's process-wide locks.
fn regular_file(path: &Path) -> io::Result<EntryIdentity> {
    let entry = entry_identity(path)?;
    if !entry.metadata.is_file() {
        return Err(invalid());
    }
    let facts = file_facts(path)?;
    if entry.identity != facts.identity || facts.link_count != 1 {
        return Err(invalid());
    }
    Ok(entry.identity)
}

pub(super) fn access<T>(
    home: &Path,
    relative: &Path,
    write: bool,
    operation: impl FnOnce(&mut Connection) -> io::Result<T>,
) -> io::Result<T> {
    let path = home.join(relative);
    let directory = path.parent().ok_or_else(invalid)?;
    let folder = HeldFolder::open_stored(home, directory)?;
    let identify = || {
        folder.require_named_entry(directory)?;
        for suffix in ["-journal", "-wal", "-shm"] {
            let mut name = path.as_os_str().to_os_string();
            name.push(suffix);
            match regular_file(Path::new(&name)) {
                Ok(_) => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
        }
        regular_file(&path)
    };
    let identity = identify()?;
    let access = if write {
        OpenFlags::SQLITE_OPEN_READ_WRITE
    } else {
        OpenFlags::SQLITE_OPEN_READ_ONLY
    };
    let mut connection =
        Connection::open_with_flags(&path, access | OpenFlags::SQLITE_OPEN_NOFOLLOW)
            .map_err(io::Error::other)?;
    connection
        .busy_timeout(Duration::from_secs(5))
        .map_err(io::Error::other)?;
    connection.set_prepared_statement_cache_capacity(4);
    connection
        .execute_batch("PRAGMA trusted_schema=OFF; PRAGMA cache_size=-1024;")
        .map_err(io::Error::other)?;
    if identify()? != identity {
        return Err(invalid());
    }
    let result = operation(&mut connection)?;
    drop(connection);
    if identify()? != identity {
        return Err(invalid());
    }
    Ok(result)
}
