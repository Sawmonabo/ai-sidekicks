//! Local repository facts for hosted reviews and providers that use a remote checkout.

use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sidekicks_contracts::git::hosting::ChangeRequestIdentity;
use sidekicks_contracts::git::links::ChangeRequestProject;
use sidekicks_contracts::git::shared::HostingAddress;
use sidekicks_contracts::place::Place;
use sidekicks_contracts::repo::mount::{RepoMountId, VcsType};
use sidekicks_store::database::connection::read_pool::{DatabaseReadPool, ReadLength};

use crate::clone::destination::repository_key_of;
use crate::git::GIT_ENTRY_NAME;
use crate::git::diff::checkout_head;
use crate::git::process::hosting::preferred_remote;
use crate::git::process::{GitError, GitRunner};
use crate::git::turn_snapshot::source::CheckoutIdentity;
use crate::git::worktree::reads::{
    read_current_branch, read_record_named_by, read_remote_default_branch, read_tree_git_folder,
};
use crate::project::records::{AttachedProjectRoot, read_roots_on};
use crate::service::{checkout::verify_checkout_path, read_attached_mount};

/// Only the comparison result crosses the distribution boundary, never a remote URL.
#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct RequestRepositories {
    target: String,
    source: Option<String>,
}

/// The first configured URL of a remote is the one Git fetches from.
#[derive(Default, Serialize, Deserialize)]
pub(crate) struct RemoteMatch {
    github: bool,
    source: bool,
    target: bool,
}

/// Reads the repository's own remotes without starting Git or loading the user's global
/// configuration or resolving SSH aliases. Fails when a configuration cannot be read.
pub async fn has_github_remote(
    git: &GitRunner,
    place: Option<&Place>,
    root: &Path,
    allow_start: bool,
) -> io::Result<bool> {
    let runner = if allow_start {
        git.clone()
    } else {
        git.clone().running_guests_only()
    };
    Ok(match_remotes(&runner, place, root, None).await?.github)
}

/// Compare attached folders without accessing the network. A missing folder or stopped
/// distribution cannot supply a destination. Session creation rechecks the remote and commit.
pub async fn request_project(
    git: &GitRunner,
    project: AttachedProjectRoot,
    target: &str,
    source: Option<&str>,
) -> Option<ChangeRequestProject> {
    let git = &git.clone().running_guests_only();
    let place = project.place.as_ref();
    let root = &project.canonical_root;
    let repositories = RequestRepositories {
        target: target.to_owned(),
        source: source.map(str::to_owned),
    };
    let matched = match match_remotes(git, place, root, Some(repositories)).await {
        Ok(found) if found.source || found.target => found,
        Ok(_) => return None,
        Err(error) => {
            tracing::debug!(
                error = &error as &(dyn std::error::Error + 'static),
                "project unavailable"
            );
            return None;
        }
    };
    let head = if matched.target {
        match checkout_head(git, place, root).await {
            Ok(head) => head,
            Err(error) => {
                tracing::debug!(
                    error = &error as &(dyn std::error::Error + 'static),
                    "checkout unavailable"
                );
                None
            }
        }
    } else {
        None
    };
    Some(ChangeRequestProject {
        repo_mount_id: project.repo_mount_id,
        is_target: matched.target,
        is_source: matched.source,
        checkout_head: head,
    })
}

/// Reads local remote facts on the owning filesystem or fails on a configuration error.
pub(crate) async fn match_remotes(
    git: &GitRunner,
    place: Option<&Place>,
    root: &Path,
    request: Option<RequestRepositories>,
) -> io::Result<RemoteMatch> {
    if let Some(Place::Wsl(place)) = place {
        let query = crate::wsl::Request(crate::wsl::Work::MatchRemotes(root.into(), request));
        return git.guest_read(place, &query).await;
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
        return Ok(RemoteMatch::default());
    }
    tokio::task::spawn_blocking(move || {
        let local = gix_config::File::from_path_no_includes(config, gix_config::Source::Local)
            .map_err(|error| io::Error::other(error.to_string()))?;
        let mut matched = RemoteMatch::default();
        let mut remotes = BTreeMap::new();
        for section in local.sections_by_name("remote").into_iter().flatten() {
            for address in section.values("url") {
                let key = repository_key_of(&String::from_utf8_lossy(&address))?;
                if request.is_none() && key.starts_with("github.com/") {
                    matched.github = true;
                    return Ok(matched);
                }
                if request.is_some()
                    && let Some(name) = section.header().subsection_name()
                {
                    remotes.entry(name.to_string()).or_insert(key);
                }
            }
        }
        if let Some(request) = request {
            matched.target = remotes
                .values()
                .any(|key| key.eq_ignore_ascii_case(&request.target));
            let names = remotes.keys().cloned().collect::<Vec<_>>().join("\n");
            matched.source = preferred_remote(&names)
                .and_then(|remote| remotes.get(&remote))
                .zip(request.source)
                .is_some_and(|(key, source)| key.eq_ignore_ascii_case(&source));
        }
        Ok(matched)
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

/// A different attached repository supplying an authorized request's immutable objects.
/// The original session still owns the review, the hosting account and every write.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RequestSource {
    /// The request whose repository was matched.
    pub url: HostingAddress,
    /// The other checkout, always in the same execution environment.
    pub root: PathBuf,
    /// The mount registered for this checkout.
    pub mount: RepoMountId,
    /// Disk identity checked again before serving more of the comparison.
    pub identity: CheckoutIdentity,
}

impl RequestSource {
    /// Prefer the session repository. Otherwise find a matching attachment using the same
    /// remote evidence as the project picker. No network calls or checkout switches.
    pub async fn resolve(
        git: &GitRunner,
        reads: &DatabaseReadPool,
        place: Option<&Place>,
        checkout: &Path,
        url: &HostingAddress,
    ) -> io::Result<Option<Self>> {
        let request = ChangeRequestIdentity::from_url(url).ok_or_else(stale_source)?;
        let target = request.repository().ok_or_else(stale_source)?;
        let repositories = RequestRepositories {
            target: target.to_owned(),
            source: None,
        };
        if match_remotes(git, place, checkout, Some(repositories.clone()))
            .await?
            .target
        {
            return Ok(None);
        }
        let roots = reads
            .read(ReadLength::Short, |reader| {
                read_roots_on(reader, None).map_err(crate::service::WorkspaceServiceError::from)
            })
            .await
            .map_err(io::Error::other)?;
        for candidate in roots {
            if candidate.place.as_ref() != place || candidate.vcs_type != VcsType::Git {
                continue;
            }
            let root = candidate.canonical_root;
            if !match_remotes(git, place, &root, Some(repositories.clone()))
                .await
                .is_ok_and(|matched| matched.target)
            {
                continue;
            }
            let id = candidate.repo_mount_id;
            let mount = reads
                .read(ReadLength::Short, move |reader| {
                    read_attached_mount(reader, id)
                })
                .await
                .map_err(io::Error::other)?
                .ok_or_else(stale_source)?;
            if mount.canonical_root != root
                || mount.place.as_ref() != place
                || mount.managed_session_id.is_some()
                || mount.vcs_type != VcsType::Git
            {
                return Err(stale_source());
            }
            let common = mount
                .common_folder_anchor
                .as_deref()
                .ok_or_else(stale_source)?;
            verify_checkout_path(git, place, &root, &root, Some(common))
                .await
                .map_err(io::Error::other)?;
            let identity = CheckoutIdentity::sample(git, place, &root, &root, Some(common)).await?;
            return Ok(Some(Self {
                url: request.url.clone(),
                mount: id,
                root,
                identity,
            }));
        }
        // The session may already contain both verified objects, even on a fork.
        // A fetch still requires a matching remote.
        Ok(None)
    }
}

fn stale_source() -> io::Error {
    io::Error::other("The request’s repository changed · Reload the review")
}
