//! A reply uses the session's working directory. Review uses the checkout's spelling of a
//! path, even when the session started in a subdirectory. Resolve both on the owning disk.

use std::collections::HashMap;
use std::io::{self, BufRead, BufReader, Read as _};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sidekicks_contracts::canonical_json::digest_canonical_json;
use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::git::local::DiffFileUnreadableReason;
use sidekicks_contracts::name_fold::fold_name;
use sidekicks_contracts::place::Place;
use sidekicks_contracts::release_manifest::Sha256Hex;
use sidekicks_contracts::repo::git_reads::{
    ProjectFileLineRange, ProjectFileReadRequest, ProjectFileReadResponse, ProjectFileSide,
    ReviewCheckout, ReviewFileOffer, ReviewFileOrigin,
};
use sidekicks_contracts::repo::mount::VcsType;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::transcript::path::{
    SavedPathAction, SavedPathPresence, TRANSCRIPT_PATH_BATCH, TranscriptFile, TranscriptPath,
    TranscriptPathResolveRequest,
};
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_platforms::wsl::{self, WslStream};
use sidekicks_platforms::{PathRules, entry_identity, real_path};
use sidekicks_std::file::bounded_read::read_within_ceiling;
use sidekicks_std::missing_entry::is_missing_entry;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use unicode_normalization::UnicodeNormalization as _;

use super::DiffError;
use super::editor::{
    CheckoutEntry, checkout_entry, creation_time, file_entry, file_offer, open_checkout_file,
};
use crate::git::is_checkout_path;
use crate::git::process::{GitCall, GitRunner, background_read, strip_line_end};
use crate::managed::ManagedFile;
use crate::working_folder::{SessionWorkingFolder, WorkingFolderRepository};
use crate::wsl::{Request, Work, distribution_place};

/// Resolves candidate links on the session's own disk, or rechecks just the checkout for a
/// subsequent read. A checkout that disappeared or changed during the check returns `None` so
/// the caller cannot retry against a replacement. Other disk and distribution failures propagate.
pub async fn resolve_paths(
    git: &GitRunner,
    session_id: SessionId,
    place: Option<&Place>,
    repository: &WorkingFolderRepository,
    folder: PathBuf,
    request: Option<TranscriptPathResolveRequest>,
) -> io::Result<Option<(ReviewCheckout, Vec<TranscriptPath>)>> {
    let root = repository.checkout();
    let is_managed = !repository.is_project();
    let checked = if let Some(distribution) = distribution_place(place) {
        let passive = matches!(
            request,
            Some(TranscriptPathResolveRequest::Paths { literal: None, .. })
                | Some(TranscriptPathResolveRequest::Artifact {
                    action: SavedPathAction::Offer | SavedPathAction::Presence,
                    ..
                })
        );
        let work = Request(Work::ReplyPaths(
            root.to_owned(),
            folder,
            is_managed,
            request,
        ));
        if passive {
            // Rendering prose or a saved version never needs to start a distribution.
            wsl::request_if_running(git.spawner(), distribution, &work)
                .await?
                .flatten()
        } else {
            wsl::request(git.spawner(), distribution, &work).await?
        }
    } else {
        local_paths(root, folder, is_managed, request).await?
    };
    let Some((disk, paths)) = checked else {
        return Ok(None);
    };
    let revision = workspace_revision(session_id, place, repository)?;
    let checkout = ReviewCheckout {
        workspace_id: repository.workspace_id,
        version: checkout_version(&revision, &disk)?,
    };
    Ok(Some((checkout, paths)))
}

// Only the service owns the session records. A distribution can check their digest against the
// expected checkout version using the identities it reads from its own disk.
fn workspace_revision(
    session_id: SessionId,
    place: Option<&Place>,
    repository: &WorkingFolderRepository,
) -> io::Result<Sha256Hex> {
    digest_canonical_json(&serde_json::json!([
        session_id,
        place,
        repository.workspace_id,
        repository.workspace_updated_at,
        repository.repo_mount_id,
        repository.lineage_id,
        repository.managed_session_id,
        repository.vcs_type,
    ]))
    .map_err(io::Error::other)
}

fn checkout_version(revision: &Sha256Hex, disk: &Sha256Hex) -> io::Result<Sha256Hex> {
    digest_canonical_json(&serde_json::json!([revision, disk])).map_err(io::Error::other)
}

/// The live session's directories and the exact file a native action must still name.
#[derive(Serialize, Deserialize)]
pub(crate) struct ReviewTarget {
    root: PathBuf,
    folder: PathBuf,
    is_managed: bool,
    revision: Sha256Hex,
    expected: ReviewFileOrigin,
}

impl ReviewTarget {
    /// Compare the stored workspace first. Refuse detached and moved workspaces before doing I/O.
    pub(crate) fn new(
        session: SessionId,
        working: &SessionWorkingFolder,
        expected: ReviewFileOrigin,
    ) -> io::Result<Self> {
        let repository = working
            .repository
            .as_ref()
            .filter(|repo| repo.workspace_id == expected.checkout.workspace_id)
            .ok_or_else(stale_target)?;
        if expected.version.commit.is_some()
            && (!repository.is_project() || repository.vcs_type != VcsType::Git)
        {
            return Err(stale_target());
        }
        Ok(Self {
            root: repository.checkout().to_owned(),
            folder: working.working_folder.clone().ok_or_else(stale_target)?,
            is_managed: !repository.is_project(),
            revision: workspace_revision(session, working.place.as_ref(), repository)?,
            expected,
        })
    }

    /// Recheck the checkout and the regular file on this disk before using its path.
    /// Fail on a disk error, a replaced file or a changed workspace.
    pub(crate) async fn verify_entry(&self, path: &FilesystemPath) -> io::Result<()> {
        if !self.root.is_absolute() || !self.folder.is_absolute() {
            return Err(stale_target());
        }
        let folder = self.folder.clone();
        let is_managed = self.is_managed;
        let path = path.clone();
        let (disk, file) = read_within_ceiling(&self.root, move |root| {
            let disk = checkout_identity(root, &folder)?;
            let file =
                open_checkout_file(root, Path::new(path.as_str()))?.ok_or_else(stale_target)?;
            if is_managed && ManagedFile::checked_facts(&file)?.is_none() {
                return Err(stale_target());
            }
            Ok((disk, file_offer(path, &file)?))
        })
        .await?;
        if checkout_version(&self.revision, &disk)? != self.expected.checkout.version
            || file.version.entry != self.expected.version.entry
        {
            return Err(stale_target());
        }
        Ok(())
    }

    /// Verify immediately before returning the native name, propagating disk and Git errors.
    /// Refuse committed files that no longer match the tip and blob after Git's clean filters.
    pub(crate) async fn verify(&self, git: &GitRunner, path: &FilesystemPath) -> io::Result<()> {
        self.verify_entry(path).await?;
        if let Some(commit) = &self.expected.version.commit {
            let relative = Path::new(path.as_str())
                .strip_prefix(&self.root)
                .ok()
                .and_then(checkout_name)
                .ok_or_else(stale_target)?;
            let blobs = super::branch::working_blobs(
                git,
                None,
                &self.root,
                std::iter::once(relative.as_str()),
            )
            .await
            .map_err(io::Error::other)?;
            let head = super::checkout_head(git, None, &self.root)
                .await
                .map_err(io::Error::other)?;
            if head.as_ref() != Some(&commit.head) || blobs.first() != Some(&commit.blob) {
                return Err(stale_target());
            }
            self.verify_entry(path).await?;
        }
        Ok(())
    }
}

fn stale_target() -> io::Error {
    io::Error::new(io::ErrorKind::NotFound, "The reviewed file has changed")
}

/// Check a batch on this disk. A disk failure leaves no partial set of links.
pub(crate) async fn local_paths(
    root: &Path,
    folder: PathBuf,
    is_managed: bool,
    request: Option<TranscriptPathResolveRequest>,
) -> io::Result<Option<(Sha256Hex, Vec<TranscriptPath>)>> {
    read_within_ceiling(root, move |root| {
        let disk = match checkout_identity(root, &folder) {
            Ok(disk) => disk,
            Err(error) if unavailable(&error) => return Ok(None),
            Err(error) => return Err(error),
        };
        let Some(request) = request else {
            return Ok(Some((disk, Vec::new())));
        };
        let (paths, literal, saved) = match request {
            TranscriptPathResolveRequest::Paths { paths, literal, .. } => {
                (paths.into_vec(), literal.is_some(), None)
            }
            TranscriptPathResolveRequest::Artifact { path, action, .. } => {
                (vec![path], true, Some(action))
            }
        };
        let absent = (!literal).then(|| absent_words(&folder, &paths));
        let paths = paths
            .into_iter()
            .enumerate()
            .map(|(index, path)| {
                let target = TranscriptPath {
                    path,
                    file: None,
                    change_candidate: None,
                    presence: None,
                };
                if absent.as_ref().is_some_and(|missing| missing[index]) {
                    Ok(target)
                } else {
                    resolve_one(root, &folder, target, is_managed, literal, saved)
                }
            })
            .collect::<io::Result<_>>();
        match checkout_identity(root, &folder) {
            Ok(after) if after == disk => Ok(Some((disk, paths?))),
            Ok(_) => Ok(None),
            Err(error) if unavailable(&error) => Ok(None),
            Err(error) => Err(error),
        }
    })
    .await
}

// A name without an extension can also be an ordinary word in a paragraph. Rule out
// missing words with one directory listing, retaining only the batch's own candidates.
// A possible match still needs the same containment and file checks as an explicit path.
fn absent_words(folder: &Path, paths: &[FilesystemPath]) -> Vec<bool> {
    let mut absent = vec![false; paths.len()];
    let mut words = HashMap::<String, Vec<usize>>::new();
    let key = |name: &str| {
        let native = PathRules::NATIVE.environment_name_key(name);
        fold_name(&native.nfd().collect::<String>())
    };
    for (index, path) in paths.iter().enumerate() {
        let name = path.as_str();
        if name
            .chars()
            .all(|c| c.is_alphanumeric() || matches!(c, '_' | '-'))
        {
            words.entry(key(name)).or_default().push(index);
        }
    }
    if words.len() < 2 {
        return absent;
    }
    let Ok(entries) = std::fs::read_dir(folder) else {
        return absent;
    };
    // An incomplete or very large directory falls back to checking the names directly.
    let limit = words.len().saturating_mul(TRANSCRIPT_PATH_BATCH);
    for (index, entry) in entries.enumerate() {
        if index >= limit || words.is_empty() {
            return absent;
        }
        let Ok(entry) = entry else { return absent };
        if let Some(name) = entry.file_name().to_str() {
            words.remove(&key(name));
        }
    }
    for index in words.into_values().flatten() {
        absent[index] = true;
    }
    absent
}

// An id alone can survive a rename or be recycled. Include the resolved names, on the
// filesystem that owns them, and never send those names or file ids to the desktop.
fn checkout_identity(root: &Path, folder: &Path) -> io::Result<Sha256Hex> {
    if !folder.starts_with(root) || real_path(root)? != root || real_path(folder)? != folder {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "The working folder no longer matches its checkout",
        ));
    }
    let key = |path: &Path| -> io::Result<_> {
        let entry = entry_identity(path)?;
        if !entry.is_folder {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "The checkout folder is unavailable",
            ));
        }
        let name: PathBuf = PathRules::NATIVE
            .comparable_components(path)
            .into_iter()
            .collect();
        let text = name.into_os_string().into_string().map_err(|_| {
            io::Error::new(io::ErrorKind::InvalidData, "The folder name is not UTF-8")
        })?;
        let created = creation_time(&entry.metadata);
        Ok((text, entry.identity.to_string(), created))
    };
    let directory = (folder != root).then(|| key(folder)).transpose()?;
    digest_canonical_json(&serde_json::json!([key(root)?, directory])).map_err(io::Error::other)
}

fn resolve_one(
    root: &Path,
    folder: &Path,
    mut target: TranscriptPath,
    is_managed: bool,
    literal: bool,
    saved: Option<SavedPathAction>,
) -> io::Result<TranscriptPath> {
    let candidate = target.path.as_str();
    let (text, line, column) = if literal {
        (candidate, None, None)
    } else {
        let text = candidate.strip_prefix('@').unwrap_or(candidate);
        match coordinate(text) {
            Some((prefix, last)) => match coordinate(prefix) {
                Some((path, first)) => (path, Some(first), Some(last)),
                None => (prefix, Some(last), None),
            },
            None => (text, None, None),
        }
    };
    let joined = folder.join(text);
    let Some(relative) = checkout_relative(root, &joined)? else {
        return Ok(target);
    };
    if !is_checkout_path(relative) {
        return Ok(target);
    }
    if let Some(action) = saved {
        match checkout_entry(root, &joined) {
            Ok(CheckoutEntry::Missing) => target.presence = Some(SavedPathPresence::Deleted),
            Ok(CheckoutEntry::File(file)) => {
                if ManagedFile::checked_facts(&file)?.is_none() {
                    return Ok(target);
                }
                let Some(path) = checkout_name(relative) else {
                    return Ok(target);
                };
                let Some(absolute) = joined
                    .to_str()
                    .and_then(|name| FilesystemPath::new(name.to_owned()).ok())
                else {
                    return Ok(target);
                };
                if action == SavedPathAction::Presence {
                    target.presence = Some(SavedPathPresence::Present {
                        entry: file_entry(&absolute, &file)?,
                    });
                } else {
                    target.file = Some(TranscriptFile {
                        path,
                        line: None,
                        column: None,
                        open_file: Some(file_offer(absolute, &file)?),
                    });
                }
            }
            Ok(CheckoutEntry::Unavailable) => {}
            Err(error) if unavailable(&error) => {}
            Err(error) => return Err(error),
        }
        return Ok(target);
    }
    target.file = checked_file(root, &joined, is_managed, line, column)?;
    if literal {
        // Keep only the supplied name in checkout coordinates. A missing file, a link
        // outside the checkout and a denied read all give the same lexical answer.
        target.change_candidate = checkout_name(relative)
            .filter(|name| target.file.as_ref().is_none_or(|file| &file.path != name));
    }
    Ok(target)
}

// A drive or folder can be printed in another case. Check only a prefix the native
// rules consider equal and verify it names this checkout before resolving a child.
fn checkout_relative<'a>(root: &Path, path: &'a Path) -> io::Result<Option<&'a Path>> {
    if let Ok(relative) = path.strip_prefix(root) {
        return Ok(Some(relative));
    }
    if !PathRules::NATIVE.is_within(root, path) {
        return Ok(None);
    }
    let mut parts = path.components();
    let prefix: PathBuf = parts.by_ref().take(root.components().count()).collect();
    match real_path(&prefix) {
        Ok(resolved) => Ok((resolved == root).then_some(parts.as_path())),
        Err(error) if unavailable(&error) => Ok(None),
        Err(error) => Err(error),
    }
}

fn checked_file(
    root: &Path,
    joined: &Path,
    is_managed: bool,
    line: Option<SafeInt<1>>,
    column: Option<SafeInt<1>>,
) -> io::Result<Option<TranscriptFile>> {
    let path = match real_path(joined) {
        Ok(path) => path,
        Err(error) if unavailable(&error) => return Ok(None),
        Err(error) => return Err(error),
    };
    match open_checkout_file(root, &path) {
        Ok(None) => return Ok(None),
        Ok(Some(file)) => {
            if is_managed && ManagedFile::checked_facts(&file)?.is_none() {
                return Ok(None);
            }
        }
        Err(error) if unavailable(&error) => return Ok(None),
        Err(error) => return Err(error),
    };
    let relative = path
        .strip_prefix(root)
        .expect("the checked file is in the checkout");
    let Some(relative) = checkout_name(relative) else {
        return Ok(None);
    };
    Ok(Some(TranscriptFile {
        path: relative,
        line,
        column,
        open_file: None,
    }))
}

fn checkout_name(relative: &Path) -> Option<FilesystemPath> {
    // A lossy replacement could select another file. Normalize redundant separators and dots
    // only after the path has passed the checkout's component checks.
    relative.to_str()?;
    let name: PathBuf = relative.components().collect();
    FilesystemPath::new(PathRules::NATIVE.posix_form(&name)).ok()
}

fn unavailable(error: &io::Error) -> bool {
    is_missing_entry(error)
        || sidekicks_platforms::is_link_loop(error)
        || matches!(
            error.kind(),
            io::ErrorKind::PermissionDenied | io::ErrorKind::InvalidInput
        )
}

fn coordinate(text: &str) -> Option<(&str, SafeInt<1>)> {
    let (path, digits) = text.rsplit_once(':')?;
    if !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    Some((path, SafeInt::new(digits.parse().ok()?)?))
}

/// Reads a file or gap, using a checked handle for working files and the pinned blob for history.
/// Returns the disk or Git error when the checkout itself could not be read.
pub async fn read_document(
    git: &GitRunner,
    place: Option<&Place>,
    root: &Path,
    request: ProjectFileReadRequest,
) -> Result<ProjectFileReadResponse, DiffError> {
    if let Some(distribution) = distribution_place(place) {
        let work = Request(Work::Document(root.to_owned(), request));
        let mut stream = wsl::open(git.spawner(), distribution, &work).await?;
        let length: usize = stream.read_reply().await?;
        let mut bytes = Vec::new();
        if stream.take(length as u64).read_to_end(&mut bytes).await? != length {
            return Err(DiffError::Incomplete);
        }
        return serde_json::from_slice(&bytes).map_err(|error| io::Error::other(error).into());
    }
    read_local(git, root, request).await
}

/// Streams the whole reply so a file need not fit a distribution control message.
pub(crate) async fn serve(
    git: &GitRunner,
    root: &Path,
    request: ProjectFileReadRequest,
    mut stream: WslStream,
) -> io::Result<()> {
    let reply = read_local(git, root, request)
        .await
        .map_err(io::Error::other)?;
    let bytes = serde_json::to_vec(&reply)?;
    stream.reply(&bytes.len()).await?;
    stream.write_all(&bytes).await
}

async fn read_local(
    git: &GitRunner,
    root: &Path,
    request: ProjectFileReadRequest,
) -> Result<ProjectFileReadResponse, DiffError> {
    let (path, lines, gap) = match request {
        ProjectFileReadRequest::WorkingFile(file) => (file.path, file.lines, None),
        ProjectFileReadRequest::Gap(file) => {
            (file.path, file.lines, Some((file.blob_id, file.side)))
        }
    };
    let relative = Path::new(path.as_str());
    if !is_checkout_path(relative) {
        return Ok(unreadable(DiffFileUnreadableReason::NotRegularFile));
    }
    let absolute = root.join(relative);
    let command = |args: &[&str]| GitCall::read(background_read(root, args));
    if let Some((blob, ProjectFileSide::Committed)) = &gap {
        if !read_within_ceiling(root, |root| Ok(real_path(root)? == root)).await? {
            return Ok(unreadable(DiffFileUnreadableReason::NotRegularFile));
        }
        let result = git
            .run(None, command(&["cat-file", "blob", blob.as_str()]))
            .await?;
        return Ok(extract_lines(path, None, result.stdout.as_slice(), lines)?);
    }

    let is_gap = gap.is_some();
    let read = read_within_ceiling(root, move |root| {
        if real_path(root)? != root {
            return Ok((unreadable(DiffFileUnreadableReason::NotRegularFile), None));
        }
        let Some(mut file) = open_checkout_file(root, &absolute)? else {
            return Ok((
                if gap.is_some() {
                    ProjectFileReadResponse::Stale {}
                } else {
                    unreadable(DiffFileUnreadableReason::NotRegularFile)
                },
                None,
            ));
        };
        if let Some((blob, _)) = gap {
            let mut bytes = Vec::new();
            file.read_to_end(&mut bytes)?;
            let reply = extract_lines(path, None, bytes.as_slice(), lines)?;
            return Ok((reply, Some((blob, bytes))));
        }
        let open_file = absolute
            .to_str()
            .and_then(|path| FilesystemPath::new(path.to_owned()).ok())
            .map(|name| file_offer(name, &file))
            .transpose()?;
        // Keep only the requested lines. A whole file never needs a second copy of its bytes.
        Ok((
            extract_lines(path, open_file, BufReader::new(file), lines)?,
            None,
        ))
    })
    .await;
    let (reply, working_gap) = match read {
        Ok(answer) => answer,
        Err(error) if is_gap && is_missing_entry(&error) => {
            return Ok(ProjectFileReadResponse::Stale {});
        }
        Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {
            return Ok(unreadable(DiffFileUnreadableReason::PermissionDenied));
        }
        Err(error) => return Err(error.into()),
    };
    if let Some((blob, bytes)) = working_gap {
        let call = command(&["hash-object", "--stdin"]).with_input(bytes);
        let result = git.run(None, call).await?;
        if strip_line_end(result.stdout) != blob.as_str().as_bytes() {
            return Ok(ProjectFileReadResponse::Stale {});
        }
    }
    Ok(reply)
}

fn unreadable(reason: DiffFileUnreadableReason) -> ProjectFileReadResponse {
    ProjectFileReadResponse::Unreadable { reason }
}

fn extract_lines(
    path: FilesystemPath,
    open_file: Option<ReviewFileOffer>,
    reader: impl BufRead,
    range: Option<ProjectFileLineRange>,
) -> io::Result<ProjectFileReadResponse> {
    let first_line = range.map_or_else(|| SafeInt::new(1).expect("first line"), |range| range.from);
    let start = first_line.get() - 1;
    let count = range.map_or(u64::MAX, |range| range.count.get());
    let mut total = 0;
    let mut lines = Vec::new();
    for line in reader.lines() {
        let line = match line {
            Ok(line) if !line.contains('\0') => line,
            Err(error) if error.kind() != io::ErrorKind::InvalidData => return Err(error),
            _ => {
                return Ok(ProjectFileReadResponse::Binary {
                    open_file,
                    checkout: None,
                });
            }
        };
        if total >= start && total - start < count {
            lines.push(line);
        }
        total += 1;
    }
    Ok(ProjectFileReadResponse::Lines {
        path,
        open_file,
        checkout: None,
        first_line,
        lines,
        total_lines: SafeInt::new(total).expect("line count fits memory"),
    })
}
