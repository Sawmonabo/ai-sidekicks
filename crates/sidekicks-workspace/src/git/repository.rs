//! Repository details for providers that run against a remote checkout.

use std::io;
use std::path::{Path, PathBuf};

use sidekicks_contracts::place::Place;

use crate::clone::destination::repository_key_of;
use crate::git::GIT_ENTRY_NAME;
use crate::git::process::{GitError, GitRunner};
use crate::git::worktree::reads::{
    read_current_branch, read_record_named_by, read_remote_default_branch, read_tree_git_folder,
};

/// Reads the repository's own remotes without starting Git or loading the user's global
/// configuration or resolving SSH aliases. Fails when a configuration cannot be read.
pub async fn has_github_remote(
    git: &GitRunner,
    place: Option<&Place>,
    root: &Path,
    allow_start: bool,
) -> io::Result<bool> {
    if let Some(Place::Wsl(place)) = place {
        let request = crate::wsl::Request(crate::wsl::Work::GithubRemote(root.into()));
        if !allow_start {
            return sidekicks_platforms::wsl::request_if_running(git.spawner(), place, &request)
                .await?
                .ok_or_else(|| io::ErrorKind::NotConnected.into());
        }
        return sidekicks_platforms::wsl::request(git.spawner(), place, &request).await;
    }
    let entry = root.join(GIT_ENTRY_NAME);
    let folder = read_record_named_by(&entry).await?.unwrap_or(entry);
    let config = match tokio::fs::read_to_string(folder.join("commondir")).await {
        Ok(common) => folder
            .join(common.trim_end_matches(['\r', '\n']))
            .join("config"),
        Err(error) if error.kind() == io::ErrorKind::NotFound => folder.join("config"),
        Err(error) => return Err(error),
    };
    if !tokio::fs::try_exists(&config).await? {
        return Ok(false);
    }
    tokio::task::spawn_blocking(move || {
        let local = gix_config::File::from_path_no_includes(config, gix_config::Source::Local)
            .map_err(|error| io::Error::other(error.to_string()))?;
        for section in local.sections_by_name("remote").into_iter().flatten() {
            for address in section.values("url") {
                let key = repository_key_of(&String::from_utf8_lossy(&address))?;
                if key.starts_with("github.com/") {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    })
    .await?
}

/// The checkout's Git folder and current branch, falling back to the remote's default for a
/// detached checkout. Fails if Git cannot read the repository.
pub async fn read_remote_source(
    git: &GitRunner,
    place: Option<&Place>,
    folder: &Path,
) -> Result<(PathBuf, Option<String>), GitError> {
    let git_folder = read_tree_git_folder(git, place, folder).await?;
    let branch = match read_current_branch(git, place, folder).await? {
        Some(branch) => Some(branch),
        None => read_remote_default_branch(git, place, folder).await?,
    };
    Ok((git_folder, branch))
}
