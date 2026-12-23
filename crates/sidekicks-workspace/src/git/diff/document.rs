//! A reply uses the session's working directory. Review uses the checkout's spelling of a
//! path, even when the session started in a subdirectory. Resolve both on the owning disk.

use std::io::{self, BufRead, BufReader, Read as _};
use std::path::{Path, PathBuf};

use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::git::local::DiffFileUnreadableReason;
use sidekicks_contracts::place::Place;
use sidekicks_contracts::repo::git_reads::{
    ProjectFileLineRange, ProjectFileReadRequest, ProjectFileReadResponse, ProjectFileSide,
};
use sidekicks_contracts::transcript::path::{
    TranscriptFile, TranscriptPath, TranscriptPathResolveRequest, TranscriptPathResolveResponse,
};
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_platforms::real_path;
use sidekicks_platforms::wsl::{self, WslStream};
use sidekicks_std::file::bounded_read::read_within_ceiling;
use sidekicks_std::missing_entry::is_missing_entry;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

use super::DiffError;
use super::editor::open_checkout_file;
use crate::git::is_checkout_path;
use crate::git::process::{GitCall, GitRunner, background_read, strip_line_end};
use crate::wsl::{Request, Work, distribution_place};

/// Resolves candidate links on the session's own disk. Disk and distribution failures propagate.
pub async fn resolve_paths(
    git: &GitRunner,
    place: Option<&Place>,
    root: &Path,
    folder: PathBuf,
    request: TranscriptPathResolveRequest,
) -> io::Result<TranscriptPathResolveResponse> {
    if let Some(distribution) = distribution_place(place) {
        let work = Request(Work::ReplyPaths(root.to_owned(), folder, request));
        return wsl::request(git.spawner(), distribution, &work).await;
    }
    local_paths(root, folder, request).await
}

/// Check a batch on this disk. A disk failure leaves no partial set of links.
pub(crate) async fn local_paths(
    root: &Path,
    folder: PathBuf,
    request: TranscriptPathResolveRequest,
) -> io::Result<TranscriptPathResolveResponse> {
    read_within_ceiling(root, move |root| {
        let valid = folder.starts_with(root) && real_path(root)? == root;
        let paths = request
            .paths
            .into_vec()
            .into_iter()
            .map(|path| {
                let file = if valid {
                    resolve_one(
                        root,
                        &folder,
                        path.as_str(),
                        request.literal.is_some(),
                        request.offer.is_some(),
                    )?
                } else {
                    None
                };
                Ok(TranscriptPath { path, file })
            })
            .collect::<io::Result<_>>()?;
        Ok(TranscriptPathResolveResponse { paths })
    })
    .await
}

fn resolve_one(
    root: &Path,
    folder: &Path,
    candidate: &str,
    literal: bool,
    offer: bool,
) -> io::Result<Option<TranscriptFile>> {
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
        return Ok(None);
    };
    if !is_checkout_path(relative) {
        return Ok(None);
    }
    let path = match real_path(&joined) {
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
    let Some(path_text) = relative.to_str() else {
        return Ok(None);
    };
    let relative = path_text.replace(std::path::MAIN_SEPARATOR, "/");
    let Ok(relative) = FilesystemPath::new(relative) else {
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
