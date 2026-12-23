//! Editor offers are checked on the disk that owns the session, both when Review reads the
//! comparison and when the desktop redeems the file token.

use std::io;
use std::path::Path;

use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::place::Place;
use sidekicks_platforms::{RegularFileOpen, open_regular_file, real_path};
use sidekicks_std::file::bounded_read::read_within_ceiling;
use sidekicks_std::missing_entry::is_missing_entry;

use super::FilePatch;
use crate::git::GIT_ENTRY_NAME;
use crate::git::process::GitRunner;
use crate::wsl::{self, Request, Work};

// A batch of wire paths fits a distribution frame even with every character JSON-escaped.
const BATCH_SIZE: usize = 256;

/// Offers present regular files from a comparison of this checkout. Fails if its disk cannot
/// be checked. Callers comparing commits must also check the displayed tip and blobs.
pub async fn offer_paths(
    git: &GitRunner,
    place: Option<&Place>,
    root: &Path,
    files: &mut [FilePatch],
) -> Result<(), super::DiffError> {
    for batch in files.chunks_mut(BATCH_SIZE) {
        let mut paths = Vec::new();
        for file in batch.iter_mut().filter(|file| file.regular) {
            let path = wsl::join(place, root, &file.path);
            // The absolute path may exceed the wire limit even when the relative one fits.
            if let Some(path) = path
                .to_str()
                .and_then(|text| FilesystemPath::new(text.to_owned()).ok())
            {
                paths.push(path.clone());
                file.open_path = Some(path);
            }
        }
        if paths.is_empty() {
            continue;
        }
        let checks = check_files(git, place, root, paths).await?;
        for (file, allowed) in batch
            .iter_mut()
            .filter(|file| file.open_path.is_some())
            .zip(checks)
        {
            if !allowed {
                file.open_path = None;
            }
        }
    }
    Ok(())
}

/// Checks one batch in order, refusing an incomplete answer from the distribution.
pub(crate) async fn check_files(
    git: &GitRunner,
    place: Option<&Place>,
    root: &Path,
    paths: Vec<FilesystemPath>,
) -> io::Result<Vec<bool>> {
    let Some(distribution) = wsl::distribution_place(place) else {
        return local_files(root, paths).await;
    };
    let count = paths.len();
    let request = Request(Work::ReviewFiles(root.to_owned(), paths));
    let checks: Vec<bool> =
        sidekicks_platforms::wsl::request(git.spawner(), distribution, &request).await?;
    if checks.len() != count {
        return Err(io::Error::other("Incomplete Review file checks"));
    }
    Ok(checks)
}

/// Checks paths under the recorded checkout, without following links or crossing a nested
/// repository. Fails on a disk error other than a missing or inaccessible file.
pub(crate) async fn local_files(root: &Path, paths: Vec<FilesystemPath>) -> io::Result<Vec<bool>> {
    read_within_ceiling(root, move |root| {
        if real_path(root)? != root {
            return Ok(vec![false; paths.len()]);
        }
        paths
            .iter()
            .map(
                |path| match is_checkout_file(root, Path::new(path.as_str())) {
                    Err(error)
                        if is_missing_entry(&error)
                            || error.kind() == io::ErrorKind::PermissionDenied =>
                    {
                        Ok(false)
                    }
                    result => result,
                },
            )
            .collect()
    })
    .await
}

fn is_checkout_file(root: &Path, path: &Path) -> io::Result<bool> {
    let Ok(relative) = path.strip_prefix(root) else {
        return Ok(false);
    };
    if !crate::git::is_checkout_path(relative) {
        return Ok(false);
    }
    if !matches!(
        open_regular_file(root, relative)?,
        RegularFileOpen::Opened(_)
    ) || real_path(path)? != path
    {
        return Ok(false);
    }
    for parent in path
        .ancestors()
        .skip(1)
        .take_while(|&parent| parent != root)
    {
        match std::fs::symlink_metadata(parent.join(GIT_ENTRY_NAME)) {
            Ok(_) => return Ok(false),
            Err(error) if is_missing_entry(&error) => {}
            Err(error) => return Err(error),
        }
    }
    Ok(true)
}
