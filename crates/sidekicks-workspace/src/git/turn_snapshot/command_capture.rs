//! A command's two captures: one before the command runs and one after it ends, each staged into
//! the checkout's kept index and committed into the owner's capture folder, the after-capture
//! answering what changed between the two trees and the before-capture's blobs read back as the
//! changed files' before-images.
//!
//! - Each capture lists the tracked and untracked files under the tree's own `.gitignore` rules,
//!   plus the ignored files outside an ignored folder; an ignored folder is named, never staged.
//! - A file over the size bound is never hashed. At the after-capture it is also removed from the
//!   kept index, so a tracked file that grew past the bound reads as deleted, not as unchanged.
//! - `--no-empty-directory` (it drops a folder holding only ignored files from the ignored listing)
//!   and `--exclude-standard` (the person's own excludes are no project declaration) are never
//!   passed to the listings.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use jiff::Timestamp;
use sha2::{Digest as _, Sha256};
use sidekicks_contracts::place::Place;
use sidekicks_contracts::release_manifest::Sha256Hex;
use sidekicks_contracts::repo::git_reads::GitObjectId;
use sidekicks_platforms::path_from_program_output;
use sidekicks_std::keyed_lock::KeyedLock;

use crate::git::index_objects::{is_zero_object, read_git_mode};
use crate::git::process::{GitCall, GitError, GitRunner};
use crate::git::turn_snapshot::capture::{
    COMMAND_CAPTURE_SUBJECT, CheckoutCaptureInput, EXCLUDE_PER_DIRECTORY_GITIGNORE,
    GitFloorReports, LargeFile, SparseListingPartition, UnreadPath, join_nul_terminated_listing,
    split_nul_terminated_listing_bytes,
};
use crate::git::turn_snapshot::capture_folder::{CaptureFolder, plain_capture_folder};
use crate::git::turn_snapshot::capture_steps::{
    CaptureStepError, DiffTreeReadError, SnapshotCheckout, at,
};
use crate::git::turn_snapshot::diagnostics::{CaptureDiagnostic, CaptureStep, CommandCapturePhase};
use crate::git::turn_snapshot::held_checkout::{CaptureStartFailure, hold_checkout};
use crate::git::turn_snapshot::kept_index::{KeptIndex, open_kept_index};
use crate::git::turn_snapshot::repack::{CapturePacking, CapturedCommit};
use crate::git::turn_snapshot::source::CheckoutSource;
use crate::git::{GITLINK_MODE, is_checkout_path};

pub mod before_images;
pub mod evidence;

use self::evidence::FileEvidence;

/// One capture of a command's checkout, committed into the owner's capture folder.
#[derive(serde::Serialize, serde::Deserialize, Debug)]
pub struct CommandCapture {
    /// The tree of the checkout's project state.
    pub tree: GitObjectId,
    /// The observed worktree sizes, permissions and conversion checks.
    pub evidence: FileEvidence,
    /// The repository's HEAD the capture stood on, both its kept index's base and its commit's
    /// parent; `None` in a repository with no commit yet.
    pub head: Option<GitObjectId>,
    /// The listed files over the size bound, left out of the tree.
    pub large_files: Vec<LargeFile>,
    /// The listed paths whose size could not be read, left out of the tree.
    pub unread_paths: Vec<UnreadPath>,
    /// The ignored folders, each as git listed it with its trailing slash, named and not staged.
    pub ignored_folders: Vec<PathBuf>,
    /// The untracked embedded repositories not recorded as gitlinks, read as UTF-8 with any other
    /// byte replaced.
    pub skipped_embedded_repositories: Vec<String>,
    /// The capture's commit and its base, for packing what the capture borrows.
    pub objects: CapturedCommit,
    /// The checked checkout. A later capture must use this same proof.
    pub source: CheckoutSource,
    /// The repository's common directory, or the capture store itself for a plain folder.
    pub common_folder: PathBuf,
}

impl CommandCapture {
    /// Compare the entire checkout, including permissions and original bytes hidden by Git
    /// conversions. The evidence is bounded and sorted on the checkout's own filesystem.
    pub fn comparison_digest(&self) -> Option<Sha256Hex> {
        if !self.evidence.is_complete()
            || !self.large_files.is_empty()
            || !self.unread_paths.is_empty()
            || !self.ignored_folders.is_empty()
            || !self.skipped_embedded_repositories.is_empty()
        {
            return None;
        }
        let bytes = serde_json::to_vec(&(&self.tree, &self.head, &self.evidence)).ok()?;
        let digest = base16ct::lower::encode_string(&Sha256::digest(bytes));
        Some(Sha256Hex::new(digest).expect("a lowercase SHA-256 digest"))
    }

    /// Names tracked by shadows instead of regular file blobs.
    pub fn shadow_paths(&self) -> Vec<PathBuf> {
        self.large_files
            .iter()
            .map(|file| file.path.clone())
            .chain(self.unread_paths.iter().map(|path| path.path.clone()))
            .collect()
    }
}

/// The capture taken after a command, with what changed since the one taken before it.
#[derive(Debug)]
pub struct CommandCaptureAfter {
    /// The after-capture.
    pub capture: CommandCapture,
    /// Changed entries in Git's path order, including worktree changes hidden by Git's
    /// mode or content conversions.
    pub changes: Vec<TreeChange>,
}

/// One side of a changed path: its entry in a tree.
#[derive(serde::Serialize, serde::Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct TreeEntry {
    /// The entry's git mode, the number its six octal digits write (`0o100644` for a file).
    pub mode: u32,
    /// The entry's object.
    pub object: GitObjectId,
}

impl TreeEntry {
    /// A file whose original blob and permissions may be restored.
    pub fn is_regular_file(&self) -> bool {
        matches!(self.mode, 0o100_644 | 0o100_755)
    }

    /// Whether this entry names a submodule commit in a separate repository.
    pub fn is_gitlink(&self) -> bool {
        self.mode == u32::from_str_radix(GITLINK_MODE, 8).expect("git's gitlink mode is octal")
    }
}

/// How one path differs between a command's two capture trees.
#[derive(serde::Serialize, serde::Deserialize, Clone, Debug, PartialEq, Eq)]
pub enum TreeChange {
    /// The path is only in the after tree.
    Added {
        /// The path within the checkout.
        path: PathBuf,
        /// Its entry after the command.
        after: TreeEntry,
    },
    /// The path is only in the before tree.
    Deleted {
        /// The path within the checkout.
        path: PathBuf,
        /// Its entry before the command.
        before: TreeEntry,
    },
    /// The path's content or mode changed, its kind did not.
    Modified {
        /// The path within the checkout.
        path: PathBuf,
        /// Its entry before the command.
        before: TreeEntry,
        /// Its entry after the command.
        after: TreeEntry,
    },
    /// The path's kind changed: a file, a link or a gitlink became another.
    TypeChanged {
        /// The path within the checkout.
        path: PathBuf,
        /// Its entry before the command.
        before: TreeEntry,
        /// Its entry after the command.
        after: TreeEntry,
    },
}

impl TreeChange {
    /// The checkout-relative name shared by both sides of this change.
    pub fn path(&self) -> &Path {
        match self {
            Self::Added { path, .. }
            | Self::Deleted { path, .. }
            | Self::Modified { path, .. }
            | Self::TypeChanged { path, .. } => path,
        }
    }
}

/// Takes a command's two captures. Keeps nothing between calls; the old gits it meets go in the
/// daemon run's shared record.
pub struct CommandCaptureService {
    /// The daemon's git.
    pub(super) git: GitRunner,
    /// The run setup gate's lock, keyed by each checkout's canonical folder, held while a capture
    /// stages into the checkout's kept index.
    pub(super) checkout_lock: Arc<KeyedLock<PathBuf>>,
    /// The capture folders' packing, through which each capture folder opens, which learns each
    /// capture folder a capture makes and which every capture's borrowed objects go through.
    pub(super) packing: Arc<CapturePacking>,
    /// The daemon run's record of the old gits already reported.
    pub(super) floor_reports: Arc<GitFloorReports>,
}

impl CommandCaptureService {
    /// A service running `git`, holding a checkout in `checkout_lock`, the run setup gate's, while
    /// it captures it, opening its capture folder through `packing` and recording each one it makes
    /// there, and reporting an old git once through `floor_reports`, the daemon run's.
    pub fn new(
        git: GitRunner,
        checkout_lock: Arc<KeyedLock<PathBuf>>,
        packing: Arc<CapturePacking>,
        floor_reports: Arc<GitFloorReports>,
    ) -> Self {
        Self {
            git,
            checkout_lock,
            packing,
            floor_reports,
        }
    }

    /// Captures the checkout before a command runs, running git for the project at `place`. Fails
    /// with the step that failed, the failure logged; a git too old fails with `GitFloor`, reported
    /// once per place and feature.
    pub async fn capture_before(
        &self,
        place: Option<&Place>,
        input: &CheckoutCaptureInput,
    ) -> Result<CommandCapture, CaptureStep> {
        let (capture, _) = self.capture(place, input, None, Vec::new()).await?;
        Ok(capture)
    }

    /// Captures the checkout after a command ended and reads what changed since `before_tree`, the
    /// before-capture's tree, including permission changes Git cannot represent. Recheck
    /// `shadows` for omitted files deleted since. Fails as
    /// [`capture_before`](Self::capture_before) does, or with `DiffTrees` when the change listing
    /// fails or does not read.
    pub async fn capture_after(
        &self,
        place: Option<&Place>,
        input: &CheckoutCaptureInput,
        before_tree: &GitObjectId,
        before_files: &FileEvidence,
        shadows: Vec<PathBuf>,
    ) -> Result<CommandCaptureAfter, CaptureStep> {
        let (capture, changes) = self
            .capture(place, input, Some((before_tree, before_files)), shadows)
            .await?;
        Ok(CommandCaptureAfter { capture, changes })
    }

    // One capture and, at the after-capture (`before` given), the changes since the before
    // tree, read once the checkout is released; each failure logged once with its phase.
    pub(super) async fn capture(
        &self,
        place: Option<&Place>,
        input: &CheckoutCaptureInput,
        before: Option<(&GitObjectId, &FileEvidence)>,
        shadows: Vec<PathBuf>,
    ) -> Result<(CommandCapture, Vec<TreeChange>), CaptureStep> {
        let phase = if before.is_some() {
            CommandCapturePhase::After
        } else {
            CommandCapturePhase::Before
        };
        if let Some(distribution) = crate::wsl::distribution_place(place) {
            let response: Result<(CommandCapture, Vec<TreeChange>), CaptureStep> = self
                .request_capture(
                    distribution,
                    input,
                    super::distribution::Capture::Command(
                        before.map(|(tree, files)| (tree.clone(), Box::new(files.clone()))),
                        shadows,
                    ),
                )
                .await
                .unwrap_or_else(|failure| {
                    Err(report_failure(
                        phase,
                        CaptureStep::OpenCaptureFolder,
                        CaptureStepError::CheckoutUnresolved(failure),
                    ))
                });
            let (mut capture, changes) = response?;
            if !input.source.accepts(&capture.source, before.is_none()) {
                return Err(report_failure(
                    phase,
                    CaptureStep::VerifyCheckoutRoot,
                    CaptureStepError::CheckoutMismatch,
                ));
            }
            if input.source.is_plain() {
                // Windows groups plain-folder windows with their owner's local capture store.
                capture.common_folder = plain_capture_folder(&input.owner_folder, input.lineage_id);
            }
            return Ok((capture, changes));
        }
        let mut bound = input.clone();
        bound
            .source
            .bind_command(&self.git, place, before.is_none())
            .await
            .map_err(|failure| report_failure(phase, CaptureStep::VerifyCheckoutRoot, failure))?;
        let input = &bound;
        let started = hold_checkout(
            &self.git,
            place,
            &self.checkout_lock,
            &self.packing,
            &self.floor_reports,
            input,
        )
        .await;
        let held = match started {
            Ok(held) => held,
            Err(CaptureStartFailure::BelowFloor) => return Err(CaptureStep::GitFloor),
            Err(CaptureStartFailure::Failed(step, failure)) => {
                return Err(report_failure(phase, step, failure));
            }
        };
        let checkout = held.checkout(&self.git, place);
        let captured = capture_checkout(
            &checkout,
            held.is_sparse_root,
            input.captured_at,
            phase == CommandCapturePhase::After,
            COMMAND_CAPTURE_SUBJECT,
        )
        .await;
        let mut captured =
            captured.map_err(|(step, failure)| report_failure(phase, step, failure))?;
        captured
            .evidence
            .check_absences(checkout.root, shadows)
            .await
            .map_err(|error| {
                report_failure(
                    phase,
                    CaptureStep::ReadPathSizes,
                    CaptureStepError::PathSizes(error),
                )
            })?;

        held.recheck(&self.git, place, input)
            .await
            .map_err(|failure| report_failure(phase, CaptureStep::VerifyCheckoutRoot, failure))?;
        drop(held.hold);

        let changes = match before {
            Some(before) => SnapshotCheckout {
                git: &self.git,
                place,
                root: &held.root,
                capture_folder: &held.capture_folder,
            }
            .file_changes(before, (&captured.tree, &captured.evidence))
            .await
            .map_err(|failure| report_failure(phase, CaptureStep::DiffTrees, failure))?,
            None => Vec::new(),
        };
        let objects = CapturedCommit::new(
            held.capture_folder,
            captured.commit,
            captured.tree.clone(),
            captured.head.clone(),
        );
        let capture = CommandCapture {
            tree: captured.tree,
            evidence: captured.evidence,
            head: captured.head,
            large_files: captured.large_files,
            unread_paths: captured.unread_paths,
            ignored_folders: captured.ignored_folders,
            skipped_embedded_repositories: captured.skipped_embedded_repositories,
            objects,
            source: bound.source,
            common_folder: held.common_folder,
        };
        Ok((capture, changes))
    }
}

/// A failed step and why.
type StepFailure = (CaptureStep, CaptureStepError);

/// What one capture's steps produced, before its commit is handed over for packing.
pub(super) struct CheckoutCapture {
    /// The capture's tree.
    pub(super) tree: GitObjectId,
    /// The regular files as the listing found them.
    pub(super) evidence: FileEvidence,
    /// The HEAD the kept index was opened at.
    pub(super) head: Option<GitObjectId>,
    /// The capture's commit.
    pub(super) commit: GitObjectId,
    /// The listed files over the size bound.
    large_files: Vec<LargeFile>,
    /// The listed paths whose size could not be read.
    unread_paths: Vec<UnreadPath>,
    /// The ignored folders, as git listed them.
    ignored_folders: Vec<PathBuf>,
    /// The embedded repositories not recorded.
    pub(super) skipped_embedded_repositories: Vec<String>,
}

/// The ignored listing read: the ignored files staged with the first listing, and the folders git
/// listed whole.
#[derive(Debug, PartialEq, Eq)]
struct IgnoredListing<'listing> {
    /// The ignored files outside every ignored folder, which the capture stages.
    staged_entries: Vec<&'listing [u8]>,
    /// The ignored folders, each with its trailing slash, which the capture names and never
    /// stages.
    folders: Vec<&'listing [u8]>,
}

/// Records a command or plain-folder snapshot through its kept index. A before-capture
/// keeps large paths in the index for the command's after-capture.
pub(super) async fn capture_checkout(
    checkout: &SnapshotCheckout<'_>,
    is_sparse_root: bool,
    captured_at: Timestamp,
    remove_large: bool,
    subject: &str,
) -> Result<CheckoutCapture, StepFailure> {
    use CaptureStep as Step;

    let kept = open_kept_index(checkout)
        .await
        .map_err(at(Step::OpenKeptIndex))?;
    // `-c` lists the kept paths again so `--add --remove` re-stats each one; `-o` adds untracked
    // files under the tree's own `.gitignore` rules only, and the second listing the ignored ones.
    let (listing, ignored_listing) = if checkout.capture_folder.is_plain() {
        let listing =
            list_on_kept_index(checkout, &kept, &["ls-files", "-co", "-z"], Step::ListPaths)
                .await?;
        (listing, Vec::new())
    } else {
        tokio::try_join!(
            list_on_kept_index(
                checkout,
                &kept,
                &["ls-files", "-co", EXCLUDE_PER_DIRECTORY_GITIGNORE, "-z"],
                Step::ListPaths,
            ),
            ignored_on_index(checkout, kept.path()),
        )?
    };
    let ignored = read_ignored_listing(&ignored_listing);
    let ignored_folders = ignored
        .folders
        .iter()
        .map(|folder| path_from_program_output(folder.to_vec()))
        .collect::<Result<Vec<_>, _>>()
        .map_err(|failure| CaptureStepError::from(GitError::PathText(failure)))
        .map_err(at(Step::ListIgnoredPaths))?;
    let full_listing = join_nul_terminated_listing(
        split_nul_terminated_listing_bytes(&listing).chain(ignored.staged_entries),
    );

    // Every entry is in the cone unless the root is sparse, where git's own matcher decides; an
    // out-of-cone entry keeps its kept-index entry, and the tree is checked for it after.
    let partition = if is_sparse_root {
        checkout
            .partition_listing_by_cone(&full_listing)
            .await
            .map_err(at(Step::CheckSparseRules))?
    } else {
        SparseListingPartition {
            in_cone_listing: full_listing.as_slice().into(),
            out_of_cone_entries: Vec::new(),
        }
    };
    let mut sizes = checkout
        .partition_listing_by_size(&partition.in_cone_listing)
        .await
        .map_err(at(Step::ReadPathSizes))?;
    sizes
        .verify_filters(checkout, kept.path())
        .await
        .map_err(at(Step::ReadPathSizes))?;
    sizes.protect_omitted(
        ignored
            .folders
            .iter()
            .chain(&partition.out_of_cone_entries)
            .copied(),
    );
    checkout
        .stage_listing(kept.path(), &sizes.staged_listing)
        .await
        .map_err(at(Step::StagePaths))?;
    let skipped = checkout
        .normalize_embedded_repositories(kept.path(), &sizes.staged_listing)
        .await
        .map_err(at(Step::NormalizeEmbeddedRepositories))?;
    if remove_large && !sizes.large_entries.is_empty() {
        remove_large_paths(checkout, &kept, &sizes.large_entries)
            .await
            .map_err(at(Step::RemoveLargePaths))?;
    }
    let tree = checkout
        .write_snapshot_tree(kept.path())
        .await
        .map_err(at(Step::WriteTree))?;
    let sparse_boundary_paths = if is_sparse_root {
        Some(
            checkout
                .derive_sparse_boundary_paths(&tree, &partition.out_of_cone_entries)
                .await
                .map_err(at(Step::WriteTree))?,
        )
    } else {
        None
    };
    let commit = checkout
        .commit_snapshot_tree(
            &tree,
            kept.head(),
            subject,
            &skipped,
            sparse_boundary_paths.as_deref(),
            &sizes.left_out_entries,
            &sizes.evidence,
            captured_at,
        )
        .await
        .map_err(at(Step::CommitTree))?;
    let skipped_embedded_repositories = skipped
        .iter()
        .map(|path| String::from_utf8_lossy(path).into_owned())
        .collect();
    Ok(CheckoutCapture {
        tree,
        head: kept.head().cloned(),
        commit,
        large_files: sizes.large_files,
        evidence: sizes.evidence,
        unread_paths: sizes.unread_paths,
        ignored_folders,
        skipped_embedded_repositories,
    })
}

/// Ignored paths for a command or turn, under the checkout's own rules.
pub(super) async fn ignored_on_index(
    checkout: &SnapshotCheckout<'_>,
    index: &Path,
) -> Result<Vec<u8>, StepFailure> {
    let arguments = checkout.on_index_copy(&[
        "ls-files",
        "-o",
        "-i",
        "--directory",
        EXCLUDE_PER_DIRECTORY_GITIGNORE,
        "-z",
    ]);
    let call = GitCall::read(arguments).with_environment("GIT_INDEX_FILE", index);
    let output = checkout
        .git
        .run(checkout.place, call)
        .await
        .map_err(at(CaptureStep::ListIgnoredPaths))?;
    Ok(output.stdout)
}

// The `-z` listing `arguments` print on the kept index, failing as `step`.
async fn list_on_kept_index(
    checkout: &SnapshotCheckout<'_>,
    kept: &KeptIndex,
    arguments: &[&str],
    step: CaptureStep,
) -> Result<Vec<u8>, StepFailure> {
    let call = GitCall::read(checkout.on_index_copy(arguments))
        .with_environment("GIT_INDEX_FILE", kept.path());
    let output = checkout
        .git
        .run(checkout.place, call)
        .await
        .map_err(at(step))?;
    Ok(output.stdout)
}

// Removes the large entries from the kept index, so a tracked file now past the bound leaves the
// tree; an entry the index does not hold is no failure.
async fn remove_large_paths(
    checkout: &SnapshotCheckout<'_>,
    kept: &KeptIndex,
    large_entries: &[Vec<u8>],
) -> Result<(), CaptureStepError> {
    let arguments = checkout.on_index_copy(&["update-index", "--force-remove", "-z", "--stdin"]);
    let call = checkout
        .writing_capture_objects(GitCall::read(arguments))
        .with_environment("GIT_INDEX_FILE", kept.path())
        .with_input(join_nul_terminated_listing(large_entries));
    checkout.git.run(checkout.place, call).await?;
    Ok(())
}

/// What changed from `before_tree` to `after_tree`, two trees or the commits holding them, read in
/// the checkout at `root` with the capture folder attached, renames off so each path reads on its
/// own. Fails as git does, or when its listing is no `diff-tree` record.
pub(crate) async fn read_tree_changes(
    git: &GitRunner,
    place: Option<&Place>,
    root: &Path,
    capture_folder: &CaptureFolder,
    before_tree: &GitObjectId,
    after_tree: &GitObjectId,
) -> Result<Vec<TreeChange>, CaptureStepError> {
    let checkout = SnapshotCheckout {
        git,
        place,
        root,
        capture_folder,
    };
    let output = checkout
        .tree_output(&[
            "diff-tree",
            "-r",
            "-z",
            "--no-renames",
            before_tree.as_str(),
            after_tree.as_str(),
        ])
        .await?;
    Ok(read_diff_tree_records(&output)?)
}

// Splits git's ignored listing: an entry ending in `/` is an ignored folder only when no other
// entry sits under it (a folder holding only ignored files is listed beside them and dropped),
// and every other entry is staged. Sorted first, so the listing's order does not matter.
fn read_ignored_listing(listing: &[u8]) -> IgnoredListing<'_> {
    let mut entries: Vec<&[u8]> = split_nul_terminated_listing_bytes(listing).collect();
    entries.sort_unstable();
    entries.dedup();
    let mut read = IgnoredListing {
        staged_entries: Vec::new(),
        folders: Vec::new(),
    };
    for (position, &entry) in entries.iter().enumerate() {
        if !entry.ends_with(b"/") {
            read.staged_entries.push(entry);
            continue;
        }
        // In byte order every entry under a folder follows it directly, so the next one decides.
        let has_entry_under = entries
            .get(position + 1)
            .is_some_and(|next| next.starts_with(entry));
        if !has_entry_under {
            read.folders.push(entry);
        }
    }
    read
}

/// One raw diff record. Only an index can contain an unmerged path.
pub(crate) enum RawChange<'a> {
    /// A change with the entries named by its two sides.
    Tree(TreeChange),
    /// The path whose entries must be read from the index's conflict stages.
    Unmerged(&'a [u8]),
}

// A comparison of two trees has no unmerged entries.
fn read_diff_tree_records(output: &[u8]) -> Result<Vec<TreeChange>, DiffTreeReadError> {
    let mut changes = Vec::new();
    let mut rest = output;
    while !rest.is_empty() {
        let RawChange::Tree(change) = read_raw_change(&mut rest, None)? else {
            return Err(DiffTreeReadError::UnreadLetter("U".to_owned()));
        };
        changes.push(change);
    }
    Ok(changes)
}

// The bytes before the first NUL and those after it, or `None` when there is no NUL.
fn split_at_nul(bytes: &[u8]) -> Option<(&[u8], &[u8])> {
    let end = bytes.iter().position(|&byte| byte == 0)?;
    Some((&bytes[..end], &bytes[end + 1..]))
}

/// Reads one NUL-terminated raw change from `diff-tree` or cached `diff-index`, with renames
/// disabled. Refuses partial records, inconsistent sides and ids of a different width from the
/// supplied base commit. Unmerged paths retain their bytes for comparison with `ls-files`.
pub(crate) fn read_raw_change<'a>(
    rest: &mut &'a [u8],
    base: Option<&GitObjectId>,
) -> Result<RawChange<'a>, DiffTreeReadError> {
    let (header, after_header) = split_at_nul(rest).ok_or(DiffTreeReadError::UnterminatedHeader)?;
    let (path, after_path) = split_at_nul(after_header).ok_or(DiffTreeReadError::MissingPath)?;
    if path.is_empty() {
        return Err(DiffTreeReadError::MissingPath);
    }
    *rest = after_path;
    let fields: Vec<&[u8]> = header
        .strip_prefix(b":")
        .ok_or(DiffTreeReadError::MalformedHeader)?
        .splitn(6, |&byte| byte == b' ')
        .collect();
    let [before_mode, after_mode, before_object, after_object, letter] = fields.as_slice() else {
        return Err(DiffTreeReadError::MalformedHeader);
    };
    if before_object.len() != after_object.len()
        || base.is_some_and(|id| id.as_str().len() != before_object.len())
    {
        return Err(DiffTreeReadError::MixedObjectIdLengths);
    }
    let before = read_diff_tree_side(before_mode, before_object)?;
    let after = read_diff_tree_side(after_mode, after_object)?;
    let relative = path_from_program_output(path.to_vec()).map_err(DiffTreeReadError::PathText)?;
    if !is_checkout_path(&relative) {
        return Err(DiffTreeReadError::OutsideCheckout);
    }
    if *letter == b"U" && after.is_none() {
        return Ok(RawChange::Unmerged(path));
    }
    let path = relative;
    match (*letter, before, after) {
        (b"A", None, Some(after)) => Ok(TreeChange::Added { path, after }),
        (b"D", Some(before), None) => Ok(TreeChange::Deleted { path, before }),
        (b"M", Some(before), Some(after)) => Ok(TreeChange::Modified {
            path,
            before,
            after,
        }),
        (b"T", Some(before), Some(after)) => Ok(TreeChange::TypeChanged {
            path,
            before,
            after,
        }),
        (b"A" | b"D" | b"M" | b"T" | b"U", _, _) => Err(DiffTreeReadError::SidesDisagree {
            letter: String::from_utf8_lossy(letter).into_owned(),
        }),
        (unread, _, _) => Err(DiffTreeReadError::UnreadLetter(
            String::from_utf8_lossy(unread).into_owned(),
        )),
    }
    .map(RawChange::Tree)
}

// One side of a record: `None` for the absent side (mode `000000` and the zero id), never an entry
// on the zero id.
fn read_diff_tree_side(mode: &[u8], object: &[u8]) -> Result<Option<TreeEntry>, DiffTreeReadError> {
    let mode = read_git_mode(mode).ok_or(DiffTreeReadError::MalformedMode)?;
    let object = std::str::from_utf8(object)
        .ok()
        .and_then(|text| GitObjectId::new(text.to_owned()))
        .ok_or(DiffTreeReadError::MalformedObjectId)?;
    match (mode, is_zero_object(&object)) {
        (0, true) => Ok(None),
        (0, false) | (_, true) => Err(DiffTreeReadError::HalfSide),
        (_, false) => Ok(Some(TreeEntry { mode, object })),
    }
}

// Logs the capture's failure at `failed_step` once, with its phase, and answers the step; the
// person's checkout path stays out of the log.
fn report_failure(
    phase: CommandCapturePhase,
    failed_step: CaptureStep,
    failure: CaptureStepError,
) -> CaptureStep {
    CaptureDiagnostic::CommandCaptureFailed {
        phase,
        failed_step,
        detail: Box::new(failure),
    }
    .warn();
    failed_step
}

#[cfg(test)]
mod tests;
