//! The files a Claude Code process reads its settings document and its project's tool servers
//! from, each named on its command line by path alone, so their values are never on a command
//! line: written private to the daemon's user in the driver's private files folder before the
//! process starts, removed once the process is reaped or its start failed, and swept at the
//! daemon's start where a stopped daemon left one.

use std::error::Error;
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};

use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_platforms::{create_new_file, create_private_folder};
use sidekicks_provider::pricing::receiver::bearers::TelemetryBearer;
use sidekicks_std::file::remove_tree_awaited;

/// The data folder's folder of the processes' private files.
pub(crate) const CLAUDE_PRIVATE_FILES_FOLDER: [&str; 2] = ["claude", "private"];

/// Read and write for the daemon's user alone.
const PRIVATE_FILE_MODE: u32 = 0o600;

/// One process's private file, removed on a blocking thread when this drops, the telemetry token
/// it carries refused with it: the process holds it until its reap, and a start that fails drops
/// it at once.
pub(crate) struct ClaudePrivateFile {
    path: PathBuf,
    bearer: Option<TelemetryBearer>,
}

impl ClaudePrivateFile {
    /// Writes `document` to a new file of its own in `folder`, made private first, readable and
    /// writable by the daemon's user alone, keeping `bearer`, the guard of a token the document
    /// carries, until the file is dropped. Fails with the system's error from the folder, the
    /// file's make or its write; a file made before its write failed is removed, its token refused.
    pub(crate) async fn write(
        folder: &Path,
        document: Vec<u8>,
        bearer: Option<TelemetryBearer>,
    ) -> io::Result<Self> {
        let name = format!("{}.json", mint_uuid_v7());
        let folder = folder.to_path_buf();
        tokio::task::spawn_blocking(move || {
            create_private_folder(&folder)?;
            let path = folder.join(name);
            let mut file = create_new_file(&path, PRIVATE_FILE_MODE)?;
            let written = Self { path, bearer };
            file.write_all(&document)?;
            Ok(written)
        })
        .await
        .map_err(io::Error::other)?
    }

    /// The file's path, the one thing the command line carries.
    pub(crate) fn path(&self) -> &Path {
        &self.path
    }
}

/// The folder in `data_folder` that holds every process's private files, which the session's
/// agent is denied.
pub(crate) fn compose_claude_private_files_folder(data_folder: &Path) -> PathBuf {
    CLAUDE_PRIVATE_FILES_FOLDER
        .iter()
        .fold(data_folder.to_path_buf(), |folder, name| folder.join(name))
}

impl Drop for ClaudePrivateFile {
    fn drop(&mut self) {
        let path = std::mem::take(&mut self.path);
        // The token goes with its process, before the file's removal is even begun.
        drop(self.bearer.take());
        let remove = move || log_unremoved(std::fs::remove_file(&path));
        match tokio::runtime::Handle::try_current() {
            Ok(runtime) => drop(runtime.spawn_blocking(remove)),
            // Dropped off the runtime, where a blocking removal holds no task up.
            Err(_outside_runtime) => remove(),
        }
    }
}

/// Removes every private file in `data_folder`'s private files folder, which a stopped daemon's
/// processes left; a missing folder has none. Fails as the removal fails.
pub(crate) async fn remove_left_claude_private_files(data_folder: &Path) -> io::Result<()> {
    remove_tree_awaited(&compose_claude_private_files_folder(data_folder)).await
}

// Logs a removal that failed, leaving the file to the next start's sweep; the path stays out of
// the log, since it names the person's home.
fn log_unremoved(removed: io::Result<()>) {
    match removed {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => tracing::warn!(
            error = &error as &(dyn Error + 'static),
            "a Claude Code process's private file could not be removed"
        ),
    }
}
