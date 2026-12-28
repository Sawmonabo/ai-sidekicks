//! git's reads of what a tree holds uncommitted: the paths `git status` lists there and whether it
//! lists any. Each runs in the background with no optional lock, so it never rewrites the index
//! under a run working in the same tree, and a path git prints is read back as the path it names.

use std::path::{Path, PathBuf};

use sidekicks_contracts::place::Place;
use sidekicks_platforms::path_from_program_output;

use crate::git::process::{GitCall, GitError, GitRunner};
use crate::git::worktree::reads::malformed;

/// Whether [`read_uncommitted_paths`] lists the files git ignores.
#[derive(Clone, Copy)]
pub(crate) enum IgnoredFiles {
    /// Skip both ignored and untracked names.
    TrackedOnly,
    /// Leave out ignored names.
    LeftOut,
    /// Listed too, a folder git ignores whole named once.
    Listed,
}

/// A single porcelain entry. A rename's source and destination share the same change.
#[derive(Clone, Copy)]
pub(in crate::git) enum Change {
    Tracked { index: u8, working: u8 },
    Unmerged,
    Untracked,
    Ignored,
}

impl IgnoredFiles {
    /// Read each name separately, including both ends of a rename.
    pub(in crate::git) const fn status(self) -> [&'static str; 5] {
        [
            "status",
            "--porcelain=v2",
            "-z",
            match self {
                Self::TrackedOnly => "--untracked-files=no",
                Self::LeftOut | Self::Listed => "--untracked-files=all",
            },
            match self {
                Self::TrackedOnly | Self::LeftOut => "--ignored=no",
                Self::Listed => "--ignored=matching",
            },
        ]
    }
}

/// Lists the paths `git status` reports in `folder`, relative to it: changed, staged, unmerged and
/// untracked files, each untracked file named on its own, a rename or a copy by both its paths, and
/// the ignored ones as `ignored` says. Fails as [`GitRunner::run`] does, with `PathText` for a path
/// this system cannot name and `Read` for an entry git printed that does not parse.
pub(crate) async fn read_uncommitted_paths(
    git: &GitRunner,
    place: Option<&Place>,
    folder: &Path,
    ignored: IgnoredFiles,
) -> Result<Vec<PathBuf>, GitError> {
    let mut paths = Vec::new();
    visit_changes(git, place, folder, ignored, |path, _, _| {
        paths.push(path_from_program_output(path.to_vec()).map_err(GitError::PathText)?);
        Ok(())
    })
    .await?;
    Ok(paths)
}

/// Counts each changed file once even when a rename carries both its names.
pub(crate) async fn count_changes(
    git: &GitRunner,
    place: Option<&Place>,
    folder: &Path,
) -> Result<usize, GitError> {
    let mut count = 0;
    visit_changes(
        git,
        place,
        folder,
        IgnoredFiles::LeftOut,
        |_, original, _| {
            if !original {
                count += 1;
            }
            Ok(())
        },
    )
    .await?;
    Ok(count)
}

/// Visit the live index without refreshing it. Fail if a path could have been skipped.
pub(in crate::git) async fn visit_changes(
    git: &GitRunner,
    place: Option<&Place>,
    folder: &Path,
    ignored: IgnoredFiles,
    visit: impl FnMut(&[u8], bool, Change) -> Result<(), GitError>,
) -> Result<(), GitError> {
    let output = git
        .run(place, GitCall::live_index_read(folder, &ignored.status()))
        .await?;
    changes(&output.stdout, visit)
}

/// Parse a complete status listing. The last field may contain spaces or newlines.
pub(in crate::git) fn changes<'a>(
    listing: &'a [u8],
    mut visit: impl FnMut(&'a [u8], bool, Change) -> Result<(), GitError>,
) -> Result<(), GitError> {
    if !listing.is_empty() && !listing.ends_with(&[0]) {
        return Err(malformed("git printed a partial status listing"));
    }
    let mut fields =
        crate::git::turn_snapshot::capture::split_nul_terminated_listing_bytes(listing);
    while let Some(field) = fields.next() {
        let (path, change) = match field {
            [kind @ (b'1' | b'2'), b' ', index, working, b' ', ..] => {
                let change = Change::Tracked {
                    index: *index,
                    working: *working,
                };
                if *kind == b'2' {
                    let original = fields.next().ok_or_else(|| {
                        malformed("git listed a rename without its original path")
                    })?;
                    visit(original, true, change)?;
                    (last_part(field, 10)?, change)
                } else {
                    (last_part(field, 9)?, change)
                }
            }
            [b'u', b' ', ..] => (last_part(field, 11)?, Change::Unmerged),
            [b'?', b' ', path @ ..] => (path, Change::Untracked),
            [b'!', b' ', path @ ..] => (path, Change::Ignored),
            [b'#', b' ', ..] => continue,
            _ => return Err(malformed("git printed an incomplete status entry")),
        };
        if path.is_empty() {
            return Err(malformed("git omitted a status path"));
        }
        visit(path, false, change)?;
    }
    Ok(())
}

/// Whether `git status` lists anything in `folder`: a changed, staged or unmerged file, or an
/// untracked one, a new folder counted once; ignored files are not. Fails as [`GitRunner::run`]
/// does.
pub(crate) async fn has_uncommitted_work(
    git: &GitRunner,
    place: Option<&Place>,
    folder: &Path,
) -> Result<bool, GitError> {
    let output = git
        .run(
            place,
            GitCall::live_index_read(
                folder,
                &["status", "--porcelain=v2", "-z", "--untracked-files=normal"],
            ),
        )
        .await?;
    Ok(!output.stdout.is_empty())
}

// The last of `part_count` space-separated parts of a status entry, the path.
fn last_part(entry: &[u8], part_count: usize) -> Result<&[u8], GitError> {
    entry
        .splitn(part_count, |byte| *byte == b' ')
        .nth(part_count - 1)
        .ok_or_else(|| malformed("git listed a status entry with fewer parts than its kind has"))
}
