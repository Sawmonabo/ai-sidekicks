//! The one key every folder comparison uses. Folders are compared by their resolved path, because
//! git prints a tree's folder as it was recorded while the daemon's rows keep the path they were
//! given, and on macOS one folder has two spellings (`/var` and `/private/var`); the resolved path
//! is then put in the system's comparable form, which folds case on Windows.

use std::io;
use std::path::{Path, PathBuf};

use crate::git::process::GitRunner;
use crate::wsl::{Request, Work};
use sidekicks_contracts::place::{Place, WslPlace};
use sidekicks_platforms::{DistributionPath, PathRules};
use sidekicks_std::file::real_location::resolve_real_location;

/// The key every folder comparison uses: `folder` resolved, or for a folder that no longer exists
/// its nearest existing parent resolved with the rest kept as written, or `folder` as given when
/// not even its root exists (a drive unplugged), then each part in the system's comparable form.
/// Two folders are the same folder exactly when their keys are equal. Fails with a resolve's
/// failure other than a part that names nothing (a permission refusal).
pub async fn canonical_folder_path(folder: &Path) -> io::Result<PathBuf> {
    let resolved = resolve_real_location(folder).await?;
    Ok(PathRules::NATIVE
        .comparable_components(&resolved)
        .into_iter()
        .collect())
}

// Escape Linux name components before a Windows path operation, including
// an ancestor walk on a path that cannot currently be resolved.
fn distribution_key(place: &WslPlace, linux_path: String) -> PathBuf {
    DistributionPath {
        distro: place.distro.as_str().to_owned(),
        linux_path,
    }
    .windows_path()
}

/// Produce the unresolved path in the same representation as a folder key.
/// Never open the returned Windows spelling of a distribution path.
pub(crate) fn stored_folder_key(place: Option<&Place>, folder: &Path) -> PathBuf {
    match place {
        Some(Place::Wsl(place)) => distribution_key(place, folder.to_string_lossy().into_owned()),
        _ => folder.to_owned(),
    }
}

/// Computes the key of a resolved folder without starting an idle distribution.
/// Fails when the owning filesystem cannot resolve it.
pub async fn listed_folder_key(
    git: &GitRunner,
    place: Option<&Place>,
    folder: &Path,
) -> io::Result<PathBuf> {
    Ok(live_folder_key(git, place, folder)
        .await?
        .unwrap_or_else(|| stored_folder_key(place, folder)))
}

/// Resolves a folder on its owning disk without booting a distribution.
/// Returns no key for an unavailable guest and propagates filesystem failures.
pub async fn live_folder_key(
    git: &GitRunner,
    place: Option<&Place>,
    folder: &Path,
) -> io::Result<Option<PathBuf>> {
    live_folder_key_with_spawner(git.spawner(), place, folder).await
}

/// Resolve the same key for a process owner that must leave a stopped guest alone.
/// Fails on a filesystem error and returns no key when the guest is unavailable.
pub async fn live_folder_key_with_spawner(
    spawner: &sidekicks_platforms::Spawner,
    place: Option<&Place>,
    folder: &Path,
) -> io::Result<Option<PathBuf>> {
    let Some(Place::Wsl(place)) = place else {
        return canonical_folder_path(folder).await.map(Some);
    };
    let path: Option<String> = sidekicks_platforms::wsl::request_if_running(
        spawner,
        place,
        &Request(Work::Key(folder.into())),
    )
    .await?;
    Ok(path.map(|path| distribution_key(place, path)))
}

/// A key for locks and caches shared across places. Never open the Windows form of a Linux key.
pub async fn folder_key(
    git: &GitRunner,
    place: Option<&Place>,
    folder: &Path,
) -> io::Result<PathBuf> {
    let Some(Place::Wsl(place)) = place else {
        return canonical_folder_path(folder).await;
    };
    let linux_path = git
        .guest_read(place, &Request(Work::Key(folder.to_owned())))
        .await?;
    Ok(distribution_key(place, linux_path))
}

/// Computes the same key for process owners without a Git runner.
pub async fn folder_key_with_spawner(
    spawner: &sidekicks_platforms::Spawner,
    place: Option<&Place>,
    folder: &Path,
) -> io::Result<PathBuf> {
    let Some(Place::Wsl(place)) = place else {
        return canonical_folder_path(folder).await;
    };
    let linux_path =
        sidekicks_platforms::wsl::request(spawner, place, &Request(Work::Key(folder.to_owned())))
            .await?;
    Ok(distribution_key(place, linux_path))
}
