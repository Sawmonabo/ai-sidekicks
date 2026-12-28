//! Translation uses the running distribution's mount table and the service account's login.

use std::io;
use std::path::PathBuf;
use std::time::Duration;

use sidekicks_contracts::free_form_string::FILE_PATH_MAX_LEN;
use sidekicks_platforms::{BaseEnvironmentSource, Spawner, base_environment_source, wsl};
use sidekicks_std::child_run::run_child_to_end;

/// Return the parent of the guest data folder for worktree storage. Fail if unavailable.
pub(crate) fn home(spawner: &Spawner) -> io::Result<PathBuf> {
    wsl::guest_folders(spawner)?
        .data
        .parent()
        .map(PathBuf::from)
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                "no home folder in this distribution",
            )
        })
}

pub(super) async fn login_name() -> io::Result<String> {
    let source = tokio::task::spawn_blocking(base_environment_source).await??;
    match source {
        BaseEnvironmentSource::LoginShell { account_name, .. } => Ok(account_name),
        BaseEnvironmentSource::AccountEnvironment(_) => {
            Err(io::Error::other("no distribution login"))
        }
    }
}

pub(super) async fn windows_path(spawner: &Spawner, path: PathBuf) -> io::Result<String> {
    let result = run_child_to_end(
        spawner,
        move || Ok(wsl::guest_folder_command(&path)),
        None,
        Duration::from_secs(10),
        FILE_PATH_MAX_LEN * 4 + 2,
        None,
    )
    .await
    .map_err(io::Error::other)?;
    wsl::translated_guest_folder(result)
}
