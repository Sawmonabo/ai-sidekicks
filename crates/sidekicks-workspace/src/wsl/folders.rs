//! Translation uses the running distribution's mount table and the service account's login.

use std::io;
use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;

use sidekicks_contracts::free_form_string::FILE_PATH_MAX_LEN;
use sidekicks_platforms::{BaseEnvironmentSource, Spawner, base_environment_source};
use sidekicks_std::child_run::run_child_to_end;
use tokio::process::Command;

/// Return the parent of the guest data folder for worktree storage. Fail if unavailable.
pub(crate) fn home(spawner: &Spawner) -> io::Result<PathBuf> {
    sidekicks_platforms::wsl::guest_folders(spawner)?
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
        move || {
            let mut command = Command::new("/usr/bin/wslpath");
            command
                .arg("-w")
                .arg(path)
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            Ok(command)
        },
        None,
        Duration::from_secs(10),
        FILE_PATH_MAX_LEN * 4 + 2,
        None,
    )
    .await
    .map_err(io::Error::other)?;
    if !result.status.success() {
        return Err(io::Error::other("WSL could not translate the folder path"));
    }
    let path = String::from_utf8(result.stdout).map_err(io::Error::other)?;
    Ok(path.strip_suffix('\n').unwrap_or(&path).to_owned())
}
