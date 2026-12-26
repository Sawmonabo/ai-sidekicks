//! Editor offers are checked on the disk that owns the session, both when Review reads the
//! comparison and when the desktop redeems the file token.

use std::fs::{File, Metadata};
use std::io;
use std::path::Path;
use std::time::{Duration, UNIX_EPOCH};

use sidekicks_contracts::canonical_json::digest_canonical_json;
use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::place::Place;
use sidekicks_contracts::release_manifest::Sha256Hex;
use sidekicks_contracts::repo::git_reads::{ReviewCheckout, ReviewFileOffer, ReviewFileVersion};
use sidekicks_platforms::{
    FileFacts, RegularFileOpen, entry_identity, file_facts_of, open_file_identity,
    open_regular_file, real_path,
};
use sidekicks_std::file::bounded_read::read_within_ceiling;
use sidekicks_std::missing_entry::is_missing_entry;

use super::FilePatch;
use crate::git::GIT_ENTRY_NAME;
use crate::git::process::GitRunner;
use crate::wsl::{self, Request, Work};

// A batch of wire paths fits a distribution frame even with every character JSON-escaped.
const BATCH_SIZE: usize = 256;

/// An editor token follows edits. The reviewed text stays on its original revision.
pub(crate) type CheckedOffer = (ReviewFileOffer, Sha256Hex);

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
        let mut targets = Vec::new();
        for file in batch.iter_mut().filter(|file| file.regular) {
            let path = wsl::join(place, root, &file.path);
            // The absolute path may exceed the wire limit even when the relative one fits.
            if let Some(path) = path
                .to_str()
                .and_then(|text| FilesystemPath::new(text.to_owned()).ok())
            {
                paths.push(path);
                targets.push(file);
            }
        }
        if paths.is_empty() {
            continue;
        }
        let checks = check_files(git, place, root, paths).await?;
        for (file, offer) in targets.into_iter().zip(checks) {
            file.open_file = offer;
        }
    }
    Ok(())
}

/// Checks one batch in order, refusing an incomplete answer from the distribution.
async fn check_files(
    git: &GitRunner,
    place: Option<&Place>,
    root: &Path,
    paths: Vec<FilesystemPath>,
) -> io::Result<Vec<Option<CheckedOffer>>> {
    let Some(distribution) = wsl::distribution_place(place) else {
        return local_files(root, paths).await;
    };
    let count = paths.len();
    let request = Request(Work::ReviewFiles(root.to_owned(), paths));
    let checks: Vec<Option<CheckedOffer>> =
        sidekicks_platforms::wsl::request(git.spawner(), distribution, &request).await?;
    if checks.len() != count {
        return Err(io::Error::other("Incomplete Review file checks"));
    }
    Ok(checks)
}

/// Checks paths under the recorded checkout, without following links or crossing a nested
/// repository. Fails on a disk error other than a missing or inaccessible file.
pub(crate) async fn local_files(
    root: &Path,
    paths: Vec<FilesystemPath>,
) -> io::Result<Vec<Option<CheckedOffer>>> {
    read_within_ceiling(root, move |root| {
        if real_path(root)? != root {
            return Ok(vec![None; paths.len()]);
        }
        paths
            .into_iter()
            .map(
                |path| match open_checkout_file(root, Path::new(path.as_str())) {
                    Err(error)
                        if is_missing_entry(&error)
                            || error.kind() == io::ErrorKind::PermissionDenied =>
                    {
                        Ok(None)
                    }
                    Ok(Some(file)) => {
                        let revision = file_revision(None, &path, &file, &file_facts_of(&file)?)?;
                        Ok(Some((file_offer(path, &file)?, revision)))
                    }
                    Ok(None) => Ok(None),
                    Err(error) => Err(error),
                },
            )
            .collect()
    })
    .await
}

/// Birth time, when supported, distinguishes a newly allocated entry reusing an inode.
/// An ordinary edit can change size, modification time and content without replacing the file.
pub(super) fn creation_time(metadata: &Metadata) -> Option<Duration> {
    metadata.created().ok()?.duration_since(UNIX_EPOCH).ok()
}

/// A standalone file names its checkout here. A comparison authenticates the
/// checkout separately and identifies the absolute path on its original disk.
pub(super) fn file_revision(
    checkout: Option<&ReviewCheckout>,
    path: &FilesystemPath,
    file: &File,
    facts: &FileFacts,
) -> io::Result<Sha256Hex> {
    digest_canonical_json(&serde_json::json!([
        checkout,
        path,
        facts.identity.to_string(),
        creation_time(&file.metadata()?),
        facts.size.to_string(),
        facts.modified.to_string(),
        facts.changed.to_string(),
    ]))
    .map_err(io::Error::other)
}

/// Bind an editor action to the checked handle and its name.
/// Failure to read or encode its identity prevents a grant.
pub(super) fn file_offer(path: FilesystemPath, file: &File) -> io::Result<ReviewFileOffer> {
    let entry = file_entry(&path, file)?;
    Ok(ReviewFileOffer {
        path,
        version: ReviewFileVersion {
            entry,
            commit: None,
        },
    })
}

/// Identify the same checked entry for a grant and for a passive check. Disk errors propagate.
pub(super) fn file_entry(path: &FilesystemPath, file: &File) -> io::Result<Sha256Hex> {
    let identity = open_file_identity(file)?;
    let created = creation_time(&file.metadata()?);
    digest_canonical_json(&serde_json::json!([path, identity.to_string(), created]))
        .map_err(io::Error::other)
}

/// Keep the checked handle for a reader, rejecting replacements, links and nested repositories.
/// A failure to inspect the file or an ancestor propagates the disk error.
pub(super) fn open_checkout_file(root: &Path, path: &Path) -> io::Result<Option<File>> {
    Ok(match checkout_entry(root, path)? {
        CheckoutEntry::File(file) => Some(file),
        CheckoutEntry::Missing | CheckoutEntry::Unavailable => None,
    })
}

/// Only an absent entry on a readable, permitted path is evidence of deletion.
pub(super) enum CheckoutEntry {
    /// A regular file checked under the checkout.
    File(File),
    /// Neither this name nor a link in its place is present.
    Missing,
    /// Access is inappropriate or the entry changed during the check.
    Unavailable,
}

/// Distinguish absence from an unsafe or changing entry. Unexpected disk errors propagate.
pub(super) fn checkout_entry(root: &Path, path: &Path) -> io::Result<CheckoutEntry> {
    let Ok(relative) = path.strip_prefix(root) else {
        return Ok(CheckoutEntry::Unavailable);
    };
    if !crate::git::is_checkout_path(relative) {
        return Ok(CheckoutEntry::Unavailable);
    }
    let entry = match open_regular_file(root, relative)? {
        RegularFileOpen::Opened(file) if real_path(path)? == path => CheckoutEntry::File(file),
        RegularFileOpen::Gone => CheckoutEntry::Missing,
        RegularFileOpen::Opened(_) | RegularFileOpen::Link | RegularFileOpen::SpecialFile => {
            return Ok(CheckoutEntry::Unavailable);
        }
    };
    for parent in path
        .ancestors()
        .skip(1)
        .take_while(|&parent| parent != root)
    {
        match std::fs::symlink_metadata(parent.join(GIT_ENTRY_NAME)) {
            Ok(_) => return Ok(CheckoutEntry::Unavailable),
            Err(error) if is_missing_entry(&error) => {}
            Err(error) => return Err(error),
        }
    }
    // The name could have been replaced during the ancestor checks. The handle must still
    // name the file the editor would reach.
    match &entry {
        CheckoutEntry::File(file)
            if entry_identity(path)?.identity == open_file_identity(file)? =>
        {
            Ok(entry)
        }
        CheckoutEntry::Missing => match std::fs::symlink_metadata(path) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(entry),
            Ok(_) => Ok(CheckoutEntry::Unavailable),
            Err(error) if is_missing_entry(&error) => Ok(CheckoutEntry::Unavailable),
            Err(error) => Err(error),
        },
        _ => Ok(CheckoutEntry::Unavailable),
    }
}
