//! File counts and whole patches. Git names both ends in its NUL-delimited raw records and
//! prints patches in that order. Paths need no unquoting and a patch remains usable as bytes.

use std::io;
use std::path::Path;

use sidekicks_contracts::canonical_json::digest_canonical_json;
use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::git::local::summary::{GitDiffPath, GitDiffSummaryResponse};
use sidekicks_contracts::git::local::{DiffFile, DiffFileStep, DiffFileUnreadableReason};
use sidekicks_contracts::place::Place;
use sidekicks_contracts::release_manifest::Sha256Hex;
use sidekicks_contracts::repo::git_reads::{GitObjectId, ProjectFileGap, ProjectFileSide};
use sidekicks_contracts::wire::integer::{SafeInt, canonical_index};
use sidekicks_contracts::wire::text::TextError;

use super::index_objects::is_zero_object;
use super::process::{GitCall, GitError, GitRead, GitRunner, background_read, strip_line_end};
use super::turn_snapshot::capture::INDEX_COPY_GUARDS;
use super::turn_snapshot::refs::USE_REPLACE_REFS_PIN;

pub mod branch;
mod capture;
pub mod catalog;
pub mod document;
pub mod editor;
mod layout;
pub mod working;

pub use capture::Patch;
pub use layout::PatchPosition;

macro_rules! pinned_arguments {
    ($($arg:literal),+) => {
        &[USE_REPLACE_REFS_PIN[0], USE_REPLACE_REFS_PIN[1], $($arg,)+]
    };
}

// The same path and content rules apply to statistics and patches.
macro_rules! diff_options {
    ($($format:literal),+) => {
        pinned_arguments![
            "diff",
            $($format,)+
            "--no-color",
            "--no-ext-diff",
            "--no-textconv",
            "--find-renames",
            "--submodule=short",
            "--diff-filter=ADMRT",
            "-z",
            "--end-of-options"
        ]
    };
}

/// The same patch headers and paths for checkout and stored trees.
pub(crate) const OPTIONS: &[&str] = diff_options!(
    "--raw",
    "--patch",
    "--binary",
    "--no-abbrev",
    "--full-index",
    "--src-prefix=a/",
    "--dst-prefix=b/"
);

const SUMMARY_OPTIONS: &[&str] = diff_options!("--numstat");
const NAME_STATUS_OPTIONS: &[&str] =
    pinned_arguments!("diff", "--no-renames", "--name-status", "-z");

/// Why a whole comparison could not be read.
#[derive(Debug, thiserror::Error)]
pub enum DiffError {
    /// Git could not read the two sides.
    #[error(transparent)]
    Git(#[from] GitError),
    /// Git returned an incomplete file list, patch or line count.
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

struct Summary {
    files: u64,
    additions: u64,
    deletions: u64,
    paths: Option<Vec<GitDiffPath>>,
    next: StatField,
}

// A rename has an empty path followed by two separate NUL-terminated names.
enum StatField {
    Counts,
    Source(u64, u64),
    Destination(u64, u64),
}

/// One path's change, with Git's own patch including binary contents.
pub struct FilePatch {
    /// The destination, or the deleted path.
    pub path: String,
    /// The source of a rename.
    pub old_path: Option<String>,
    /// The unified diff, with both headers.
    pub patch: Patch,
    /// Whether Git identified binary data.
    pub binary: bool,
    status: u8,
    regular: bool,
    open_file: Option<editor::CheckedOffer>,
    mode_changed: bool,
    old_blob_id: Option<GitObjectId>,
    new_blob_id: Option<GitObjectId>,
    unreadable: Option<DiffFileUnreadableReason>,
}

impl FilePatch {
    /// Stable file identity across subscriptions, including binary patches and paths Git
    /// could not read. Fail if the file facts cannot be canonicalized.
    pub fn content_digest(&self, newest_turn: Option<SafeInt<1>>) -> Result<Sha256Hex, DiffError> {
        digest_canonical_json(&serde_json::json!([
            self.path,
            self.old_path,
            self.status,
            self.regular,
            self.mode_changed,
            self.binary,
            self.unreadable,
            self.old_blob_id,
            self.new_blob_id,
            self.patch.digest,
            newest_turn,
        ]))
        .map_err(|error| DiffError::Read(io::Error::other(error)))
    }

    /// Only an actual deletion matches a note with an absent post-image.
    pub fn matches_working_blob(&self, blob: Option<&GitObjectId>) -> bool {
        match blob {
            None => self.status == b'D' && self.new_blob_id.is_none(),
            Some(id) => self.status != b'D' && self.new_blob_id.as_ref() == Some(id),
        }
    }

    fn has_context(&self) -> bool {
        self.regular && !self.binary && !self.is_unreadable() && matches!(self.status, b'M' | b'R')
    }

    /// Select exactly the compared post-image for Review and for quoting a note.
    pub fn gap_side(&self, commit: Option<&GitObjectId>) -> Option<ProjectFileSide> {
        if !self.has_context() {
            return None;
        }
        if let Some(commit_id) = commit {
            Some(ProjectFileSide::Committed {
                commit_id: commit_id.clone(),
            })
        } else {
            self.open_file
                .as_ref()
                .map(|(_, entry)| ProjectFileSide::WorkingTree {
                    entry: entry.clone(),
                })
        }
    }

    /// Whether the comparison could only identify the path, without reading its contents.
    pub fn is_unreadable(&self) -> bool {
        self.unreadable.is_some()
    }

    /// Attach attribution and issue a context read only for a text change with a regular
    /// post-image. A malformed path or a failure to bind the read fails the comparison.
    pub fn into_file(
        self,
        newest_turn: Option<SafeInt<1>>,
        step: Option<DiffFileStep>,
        offer_gap: impl FnOnce(
            &FilesystemPath,
            &GitObjectId,
        ) -> Result<Option<ProjectFileGap>, DiffError>,
    ) -> Result<(catalog::SelectedFile, Option<Patch>), DiffError> {
        let has_context = self.has_context();
        let path = FilesystemPath::new(self.path)?;
        let patch = (!self.binary && self.unreadable.is_none()).then_some(self.patch);
        let (added, removed) = patch.as_ref().map_or((0, 0), Patch::line_counts);
        // Unchanged lines are common to both sides. Use the destination even for a rename
        // so their numbering and the file in the working folder always agree.
        let gap = if has_context
            && (added != 0 || removed != 0)
            && let Some(blob) = &self.new_blob_id
        {
            offer_gap(&path, blob)?
        } else {
            None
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
                    patch_bytes: patch.as_ref().map(|patch| SafeInt::from_usize(patch.len())),
                    patch_digest: patch.as_ref().and_then(|patch| patch.digest.clone()),
                    gap,
                    old_blob_id: self.old_blob_id,
                    new_blob_id: self.new_blob_id,
                    newest_turn,
                    step,
                }
            };
        }
        let file = match self.status {
            b'A' => entry!(Added, None),
            b'D' => entry!(Deleted, None),
            b'R' => entry!(
                Renamed,
                FilesystemPath::new(self.old_path.ok_or(DiffError::Incomplete)?)?
            ),
            _ => entry!(Modified, None),
        };
        Ok((
            catalog::SelectedFile {
                file,
                offer: self.open_file.map(|(offer, _)| offer),
            },
            patch,
        ))
    }
}

// Resolve history and read blobs under the same replacement policy as the patches.
fn pinned_read(root: &Path, arguments: &[&str]) -> GitCall {
    let mut call = background_read(root, &USE_REPLACE_REFS_PIN);
    call.extend(arguments.iter().map(std::ffi::OsString::from));
    GitCall::read(call)
}

/// Compare selected NUL-delimited stage entries on this disk without their flags or cached
/// stats. Return Git's raw name-status pairs, failing if Git could have skipped a path.
pub(in crate::git) async fn compare_index_entries(
    git: &GitRunner,
    root: &Path,
    entries: Vec<u8>,
) -> Result<Vec<u8>, GitError> {
    let scratch = working::Scratch::create().await.map_err(GitError::Read)?;
    let command = |args: &[&str]| {
        let mut options = INDEX_COPY_GUARDS.to_vec();
        options.extend([
            "-c",
            "core.ignoreStat=false",
            "-c",
            "core.sparseCheckout=false",
        ]);
        options.extend_from_slice(args);
        pinned_read(root, &options).with_environment("GIT_ALLOW_PROTOCOL", "")
    };
    let run = async |call| {
        let (output, ()) =
            working::run_comparison(git, None, Some(&scratch), call, ((), GitRead::Buffered))
                .await?;
        // Git can report a failed stat on stderr and still exit successfully.
        if !output.stderr.is_empty() {
            return Err(GitError::Read(std::io::Error::other(output.stderr)));
        }
        Ok(output.stdout)
    };
    run(command(&["update-index", "-z", "--index-info"]).with_input(entries)).await?;
    // Refresh hashes with Git's own clean filters. Unmatched entries stay dirty.
    run(command(&["update-index", "-q", "--refresh"])).await?;
    run(command(&[
        "diff-files",
        "--no-renames",
        "--ignore-submodules=none",
        "--name-status",
        "-z",
    ]))
    .await
}

async fn one_id(
    git: &GitRunner,
    place: Option<&Place>,
    root: &Path,
    args: &[&str],
) -> Result<GitObjectId, DiffError> {
    let answer = git.run(place, pinned_read(root, args)).await?;
    GitObjectId::new(std::str::from_utf8(&strip_line_end(answer.stdout))?.to_owned())
        .ok_or(DiffError::Incomplete)
}

/// Read the checkout's current commit under the same replacement policy as
/// the diff. Only an unresolved HEAD returns no commit. Other failures propagate.
pub async fn checkout_head(
    git: &GitRunner,
    place: Option<&Place>,
    root: &Path,
) -> Result<Option<GitObjectId>, DiffError> {
    match one_id(
        git,
        place,
        root,
        &["rev-parse", "--verify", "--quiet", "HEAD^{commit}"],
    )
    .await
    {
        Ok(commit) => Ok(Some(commit)),
        Err(DiffError::Git(error)) if error.exit_code() == Some(1) => Ok(None),
        Err(error) => Err(error),
    }
}

/// Whether this exact commit remains available locally. The caller must first
/// establish which comparison it may read. Other Git errors propagate.
pub async fn has_commit(
    git: &GitRunner,
    place: Option<&Place>,
    root: &Path,
    id: &GitObjectId,
) -> Result<bool, DiffError> {
    let name = format!("{}^{{commit}}", id.as_str());
    let arguments = [
        "rev-parse",
        "--verify",
        "--quiet",
        "--end-of-options",
        &name,
    ];
    let call = pinned_read(root, &arguments).with_environment("GIT_NO_LAZY_FETCH", "1");
    match git.run(place, call).await {
        Ok(output) => Ok(strip_line_end(output.stdout) == id.as_str().as_bytes()),
        Err(error) if error.exit_code() == Some(1) => Ok(false),
        Err(error) => Err(error.into()),
    }
}

fn blob(text: &str) -> Result<Option<GitObjectId>, DiffError> {
    let id = GitObjectId::new(text.to_owned()).ok_or(DiffError::Incomplete)?;
    Ok((!is_zero_object(&id)).then_some(id))
}

impl Summary {
    fn new(include_paths: bool) -> Self {
        Self {
            files: 0,
            additions: 0,
            deletions: 0,
            paths: include_paths.then(Vec::new),
            next: StatField::Counts,
        }
    }

    // Drain even after a bad field. Git's exit decides whether to retry without unreadable paths.
    fn consume(state: &mut Result<Self, DiffError>, bytes: Option<&[u8]>) {
        if let Ok(summary) = state
            && let Err(error) = summary.push(bytes)
        {
            *state = Err(error);
        }
    }

    fn push(&mut self, bytes: Option<&[u8]>) -> Result<(), DiffError> {
        let record = std::str::from_utf8(bytes.ok_or(DiffError::Incomplete)?)?;
        // Only the path inside the counts field may be empty. Whitespace is path data.
        if record.is_empty() {
            return Err(DiffError::Incomplete);
        }
        let (added, deleted, path) = match self.next {
            StatField::Counts => {
                let (added, rest) = record.split_once('\t').ok_or(DiffError::Incomplete)?;
                let (deleted, path) = rest.split_once('\t').ok_or(DiffError::Incomplete)?;
                let (added, deleted) = if (added, deleted) == ("-", "-") {
                    (0, 0)
                } else {
                    (
                        canonical_index(added).ok_or(DiffError::Incomplete)?,
                        canonical_index(deleted).ok_or(DiffError::Incomplete)?,
                    )
                };
                if path.is_empty() {
                    self.next = StatField::Source(added, deleted);
                    return Ok(());
                }
                (added, deleted, path)
            }
            StatField::Source(added, deleted) => {
                self.next = StatField::Destination(added, deleted);
                return Ok(());
            }
            StatField::Destination(added, deleted) => {
                self.next = StatField::Counts;
                (added, deleted, record)
            }
        };
        self.add(path, added, deleted)
    }

    fn add(&mut self, path: &str, added: u64, deleted: u64) -> Result<(), DiffError> {
        self.files = self.files.checked_add(1).ok_or(DiffError::Incomplete)?;
        self.additions = self
            .additions
            .checked_add(added)
            .ok_or(DiffError::Incomplete)?;
        self.deletions = self
            .deletions
            .checked_add(deleted)
            .ok_or(DiffError::Incomplete)?;
        if let Some(paths) = &mut self.paths {
            paths.push(GitDiffPath {
                path: FilesystemPath::new(path.to_owned())?,
                additions: SafeInt::new(added).ok_or(DiffError::Incomplete)?,
                deletions: SafeInt::new(deleted).ok_or(DiffError::Incomplete)?,
            });
        }
        Ok(())
    }

    fn finish(self) -> Result<GitDiffSummaryResponse, DiffError> {
        if !matches!(self.next, StatField::Counts) {
            return Err(DiffError::Incomplete);
        }
        let files = SafeInt::new(self.files).ok_or(DiffError::Incomplete)?;
        Ok(GitDiffSummaryResponse {
            checkout: None,
            paths: self.paths,
            additions: SafeInt::new(self.additions).ok_or(DiffError::Incomplete)?,
            deletions: SafeInt::new(self.deletions).ok_or(DiffError::Incomplete)?,
            files,
        })
    }
}

/// Reads two Git revisions in one call. Dropping the future stops the read.
pub async fn read_patches(
    git: &GitRunner,
    place: Option<&Place>,
    folder: &Path,
    from: &str,
    to: &str,
) -> Result<Vec<FilePatch>, DiffError> {
    catalog::stream_patches(git, place, folder, from, to)
        .await?
        .collect()
        .await
}
