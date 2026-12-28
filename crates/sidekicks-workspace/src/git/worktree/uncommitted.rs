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
    /// Left out.
    LeftOut,
    /// Listed too, a folder git ignores whole named once.
    Listed,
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

/// Visit status paths and their original porcelain fields without decoding file names.
/// Fails for an incomplete status read or if the visitor refuses an entry.
pub(crate) async fn visit_changes(
    git: &GitRunner,
    place: Option<&Place>,
    folder: &Path,
    ignored: IgnoredFiles,
    mut visit: impl FnMut(&[u8], bool, &[u8]) -> Result<(), GitError>,
) -> Result<(), GitError> {
    let ignored = match ignored {
        IgnoredFiles::LeftOut => "--ignored=no",
        IgnoredFiles::Listed => "--ignored=matching",
    };
    let output = git
        .run(
            place,
            GitCall::live_index_read(
                folder,
                &[
                    "status",
                    "--porcelain=v2",
                    "-z",
                    "--untracked-files=all",
                    ignored,
                ],
            ),
        )
        .await?;
    let mut fields = output.stdout.split(|byte| *byte == 0);
    while let Some(field) = fields.next() {
        // `1` ordinary, `2` renamed or copied (its original path follows in the next field),
        // `u` unmerged, `?` untracked, `!` ignored; the path is the last of a fixed count of
        // space-separated parts, so a path holding a space stays whole.
        let path = match field.first() {
            Some(b'1') => last_part(field, 9)?,
            Some(b'2') => {
                let original = fields
                    .next()
                    .ok_or_else(|| malformed("git listed a rename without its original path"))?;
                visit(original, true, field)?;
                last_part(field, 10)?
            }
            Some(b'u') => last_part(field, 11)?,
            Some(b'?' | b'!') => field.get(2..).ok_or_else(|| {
                malformed("git listed an untracked or ignored file without its path")
            })?,
            Some(_) | None => continue,
        };
        visit(path, false, field)?;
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
