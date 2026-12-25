//! A reply uses the session's working directory. Review uses the checkout's spelling of a
//! path, even when the session started in a subdirectory. Resolve both on the owning disk.

use std::io::{self, BufRead, BufReader, Read as _};
use std::path::{Path, PathBuf};

use sidekicks_contracts::canonical_json::digest_canonical_json;
use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::git::local::DiffFileUnreadableReason;
use sidekicks_contracts::place::Place;
use sidekicks_contracts::release_manifest::Sha256Hex;
use sidekicks_contracts::repo::git_reads::{
    ProjectFileLineRange, ProjectFileReadRequest, ProjectFileReadResponse, ProjectFileSide,
    ReviewCheckout,
};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::transcript::path::{
    TranscriptFile, TranscriptPath, TranscriptPathResolveRequest, TranscriptPathResolveResponse,
};
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_platforms::wsl::{self, WslStream};
use sidekicks_platforms::{PathRules, entry_identity, real_path};
use sidekicks_std::file::bounded_read::read_within_ceiling;
use sidekicks_std::missing_entry::is_missing_entry;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

use super::DiffError;
use super::editor::open_checkout_file;
use crate::git::is_checkout_path;
use crate::git::process::{GitCall, GitRunner, background_read, strip_line_end};
use crate::working_folder::WorkingFolderRepository;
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
) -> io::Result<Option<TranscriptPathResolveResponse>> {
    let root = repository.checkout();
    let checked = if let Some(distribution) = distribution_place(place) {
        let work = Request(Work::ReplyPaths(root.to_owned(), folder, request));
        wsl::request(git.spawner(), distribution, &work).await?
    } else {
        local_paths(root, folder, request).await?
    };
    let Some((disk, paths)) = checked else {
        return Ok(None);
    };
    let version = digest_canonical_json(&serde_json::json!([
        session_id,
        place,
        repository.workspace_id,
        repository.workspace_updated_at,
        repository.repo_mount_id,
        repository.lineage_id,
        repository.is_project,
        repository.vcs_type,
        disk,
    ]))
    .map_err(io::Error::other)?;
    let checkout = ReviewCheckout {
        workspace_id: repository.workspace_id,
        version,
    };
    Ok(Some(TranscriptPathResolveResponse { checkout, paths }))
}

/// Check a batch on this disk. A disk failure leaves no partial set of links.
pub(crate) async fn local_paths(
    root: &Path,
    folder: PathBuf,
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
        let paths = request
            .paths
            .into_vec()
            .into_iter()
            .map(|path| {
                let target = TranscriptPath {
                    path,
                    file: None,
                    change_candidate: None,
                };
                resolve_one(
                    root,
                    &folder,
                    target,
                    request.literal.is_some(),
                    request.offer.is_some(),
                )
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
        let created = entry
            .metadata
            .created()
            .and_then(|time| {
                time.duration_since(std::time::UNIX_EPOCH)
                    .map_err(io::Error::other)
            })
            .ok();
        Ok((text, entry.identity.to_string(), created))
    };
    let directory = (folder != root).then(|| key(folder)).transpose()?;
    digest_canonical_json(&serde_json::json!([key(root)?, directory])).map_err(io::Error::other)
}

fn resolve_one(
    root: &Path,
    folder: &Path,
    mut target: TranscriptPath,
    literal: bool,
    offer: bool,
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
    let Ok(relative) = joined.strip_prefix(root) else {
        return Ok(target);
    };
    if !is_checkout_path(relative) {
        return Ok(target);
    }
    target.file = checked_file(root, &joined, line, column, offer)?;
    if literal && !offer {
        // Keep only the supplied name in checkout coordinates. A missing file, a link
        // outside the checkout and a denied read all give the same lexical answer.
        target.change_candidate = checkout_name(relative)
            .filter(|name| target.file.as_ref().is_none_or(|file| &file.path != name));
    }
    Ok(target)
}

fn checked_file(
    root: &Path,
    joined: &Path,
    line: Option<SafeInt<1>>,
    column: Option<SafeInt<1>>,
    offer: bool,
) -> io::Result<Option<TranscriptFile>> {
    let path = match real_path(joined) {
        Ok(path) => path,
        Err(error) if unavailable(&error) => return Ok(None),
        Err(error) => return Err(error),
    };
    match open_checkout_file(root, &path) {
        Ok(None) => return Ok(None),
        Ok(Some(_)) => {}
        Err(error) if unavailable(&error) => return Ok(None),
        Err(error) => return Err(error),
    }
    let relative = path
        .strip_prefix(root)
        .expect("the checked file is in the checkout");
    let Some(relative) = checkout_name(relative) else {
        return Ok(None);
    };
    let open_path = if offer {
        path.to_str()
            .and_then(|name| FilesystemPath::new(name.to_owned()).ok())
    } else {
        None
    };
    Ok(Some(TranscriptFile {
        path: relative,
        line,
        column,
        open_path,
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
        let open_path = absolute
            .to_str()
            .and_then(|path| FilesystemPath::new(path.to_owned()).ok());
        // Keep only the requested lines. A whole file never needs a second copy of its bytes.
        Ok((
            extract_lines(path, open_path, BufReader::new(file), lines)?,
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
    open_path: Option<FilesystemPath>,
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
            _ => return Ok(ProjectFileReadResponse::Binary { open_path }),
        };
        if total >= start && total - start < count {
            lines.push(line);
        }
        total += 1;
    }
    Ok(ProjectFileReadResponse::Lines {
        path,
        open_path,
        first_line,
        lines,
        total_lines: SafeInt::new(total).expect("line count fits memory"),
    })
}
