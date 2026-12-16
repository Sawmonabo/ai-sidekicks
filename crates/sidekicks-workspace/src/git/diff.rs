//! Whole file patches. Git names both ends in its NUL-delimited raw records and prints the
//! patches in that order. Paths need no unquoting and a patch remains usable as bytes.

use std::path::Path;

use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::git::local::{DiffFile, DiffFileStep, DiffFileUnreadableReason};
use sidekicks_contracts::repo::git_reads::GitObjectId;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::wire::text::TextError;

use super::process::{GitCall, GitError, GitRunner, background_read};

pub mod branch;
pub mod working;

/// Why a whole comparison could not be read.
#[derive(Debug, thiserror::Error)]
pub enum DiffError {
    /// Git could not read the two sides.
    #[error(transparent)]
    Git(#[from] GitError),
    /// Git's raw file list and patches disagree.
    #[error("Git returned an incomplete comparison")]
    Incomplete,
    /// The selected commit is no longer on this branch.
    #[error("The commit is outside this comparison")]
    OutsideBranch,
    /// Git's file names cannot be represented as text.
    #[error(transparent)]
    Encoding(#[from] std::str::Utf8Error),
    /// A path cannot be represented on the wire.
    #[error(transparent)]
    Path(#[from] TextError),
    /// The checkout or a private index could not be read.
    #[error(transparent)]
    Read(#[from] std::io::Error),
}

/// One path's change, with Git's own patch including binary contents.
#[derive(serde::Serialize, serde::Deserialize)]
pub struct FilePatch {
    /// The destination, or the deleted path.
    pub path: String,
    /// The source of a rename.
    pub old_path: Option<String>,
    /// The unified diff, with both headers.
    #[serde(skip)]
    pub patch: Vec<u8>,
    /// Whether Git identified binary data.
    pub binary: bool,
    status: u8,
    mode_changed: bool,
    old_blob_id: Option<GitObjectId>,
    new_blob_id: Option<GitObjectId>,
    unreadable: Option<DiffFileUnreadableReason>,
}

impl FilePatch {
    /// Whether the comparison could only identify the path, without reading its contents.
    pub fn is_unreadable(&self) -> bool {
        self.unreadable.is_some()
    }

    /// The file for Review with its optional attribution. Binary data has no text preview.
    pub fn into_file(
        self,
        newest_turn: Option<SafeInt<1>>,
        step: Option<DiffFileStep>,
    ) -> Result<DiffFile, DiffError> {
        let path = FilesystemPath::new(self.path)?;
        let mut added = 0;
        let mut removed = 0;
        let patch = if self.binary || self.unreadable.is_some() {
            None
        } else {
            let mut hunk = false;
            for line in self.patch.split(|&byte| byte == b'\n') {
                if line.starts_with(b"diff --git ") {
                    hunk = false;
                } else if line.starts_with(b"@@ ") {
                    hunk = true;
                } else if hunk {
                    added += usize::from(line.starts_with(b"+"));
                    removed += usize::from(line.starts_with(b"-"));
                }
            }
            Some(
                String::from_utf8(self.patch)
                    .unwrap_or_else(|error| String::from_utf8_lossy(error.as_bytes()).into_owned()),
            )
        };
        macro_rules! entry {
            ($kind:ident, $old:expr) => {
                DiffFile::$kind {
                    path,
                    old_path: $old,
                    mode_changed: self.mode_changed.then_some(true),
                    binary: self.binary.then_some(true),
                    unreadable: self.unreadable,
                    additions: SafeInt::from_usize(added),
                    deletions: SafeInt::from_usize(removed),
                    patch,
                    old_blob_id: self.old_blob_id,
                    new_blob_id: self.new_blob_id,
                    newest_turn,
                    step,
                }
            };
        }
        Ok(match self.status {
            b'A' => entry!(Added, None),
            b'D' => entry!(Deleted, None),
            b'R' => entry!(
                Renamed,
                FilesystemPath::new(self.old_path.ok_or(DiffError::Incomplete)?)?
            ),
            _ => entry!(Modified, None),
        })
    }
}

fn blob(text: &str) -> Result<Option<GitObjectId>, DiffError> {
    let id = GitObjectId::new(text.to_owned()).ok_or(DiffError::Incomplete)?;
    Ok((!text.bytes().all(|byte| byte == b'0')).then_some(id))
}

fn field<'a>(remaining: &mut &'a [u8]) -> Result<&'a str, DiffError> {
    let end = memchr::memchr(0, remaining).ok_or(DiffError::Incomplete)?;
    let value = std::str::from_utf8(&remaining[..end])?;
    *remaining = &remaining[end + 1..];
    Ok(value)
}

fn take_patch<'a>(remaining: &mut &'a [u8]) -> Result<&'a [u8], DiffError> {
    if !remaining.starts_with(b"diff --git ") {
        return Err(DiffError::Incomplete);
    }
    // Every hunk line has a prefix, and Git's binary encoding contains no spaces.
    let end =
        memchr::memmem::find(remaining, b"\ndiff --git ").map_or(remaining.len(), |at| at + 1);
    let (patch, rest) = remaining.split_at(end);
    *remaining = rest;
    Ok(patch)
}

/// Joins Git’s raw records and patches by their shared order.
pub(crate) fn files(mut remaining: &[u8]) -> Result<Vec<FilePatch>, DiffError> {
    let mut files = Vec::new();
    while remaining.starts_with(b":") {
        let header = field(&mut remaining)?;
        let mut parts = header[1..].split(' ');
        let mut next = || parts.next().ok_or(DiffError::Incomplete);
        let old_mode = next()?;
        let new_mode = next()?;
        let old_blob_id = blob(next()?)?;
        let new_blob_id = blob(next()?)?;
        let status = next()?.bytes().next().ok_or(DiffError::Incomplete)?;
        let old_path = (status == b'R')
            .then(|| field(&mut remaining).map(str::to_owned))
            .transpose()?;
        let path = field(&mut remaining)?.to_owned();
        files.push(FilePatch {
            path,
            old_path,
            patch: Vec::new(),
            binary: false,
            status,
            mode_changed: !matches!(status, b'A' | b'D') && old_mode != new_mode,
            old_blob_id,
            new_blob_id,
            unreadable: None,
        });
    }
    remaining = remaining.strip_prefix(b"\0").unwrap_or(remaining);
    for file in &mut files {
        // A change of type is a removal and an addition under a single raw record.
        for _ in 0..if file.status == b'T' { 2 } else { 1 } {
            let patch = take_patch(&mut remaining)?;
            for line in patch.split(|&byte| byte == b'\n') {
                if line.starts_with(b"@@ ") {
                    break;
                }
                if line == b"GIT binary patch" || line.starts_with(b"Binary files ") {
                    file.binary = true;
                    break;
                }
                // An unstaged change has a zero id in --raw. --full-index names the actual blob.
                if let Some(ids) = line.strip_prefix(b"index ") {
                    let ids = std::str::from_utf8(ids)?
                        .split(' ')
                        .next()
                        .ok_or(DiffError::Incomplete)?;
                    let (old, new) = ids.split_once("..").ok_or(DiffError::Incomplete)?;
                    file.old_blob_id = file.old_blob_id.take().or(blob(old)?);
                    file.new_blob_id = blob(new)?.or(file.new_blob_id.take());
                }
            }
            file.patch.extend_from_slice(patch);
        }
    }
    if !remaining.is_empty() {
        return Err(DiffError::Incomplete);
    }
    Ok(files)
}

/// The same patch headers and paths for checkout and stored trees.
pub(crate) const OPTIONS: &[&str] = &[
    "diff",
    "--raw",
    "--patch",
    "--no-color",
    "--binary",
    "--no-abbrev",
    "--full-index",
    "--no-ext-diff",
    "--no-textconv",
    "--find-renames",
    "--src-prefix=a/",
    "--dst-prefix=b/",
    "--submodule=short",
    "--diff-filter=ADMRT",
    "-z",
    "--end-of-options",
];

/// Reads two Git revisions in one call. Dropping the future stops the read.
pub async fn read_patches(
    git: &GitRunner,
    place: Option<&sidekicks_contracts::place::Place>,
    folder: &Path,
    from: &str,
    to: &str,
) -> Result<Vec<FilePatch>, DiffError> {
    let mut arguments = background_read(folder, OPTIONS);
    arguments.extend([from, to, "--"].map(std::ffi::OsString::from));
    let output = git.run(place, GitCall::read(arguments)).await?;
    files(&output.stdout)
}
