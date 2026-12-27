//! A plain project's section of the brief, from Review's private session-start comparison.

use std::fmt::Write as _;
use std::path::Path;

use sidekicks_contracts::place::Place;
use sidekicks_workspace::git::diff::DiffError;
use sidekicks_workspace::git::diff::working::{PlainCapture, stream_changes};
use sidekicks_workspace::git::process::{GIT_OUTPUT_MAX_BYTES, GitError, GitRunner};

/// The changed files, with their complete text patches when the comparison fits.
pub(super) struct PlainChanges {
    /// Paths, line counts and files whose contents could not be compared as text.
    pub(super) stat: String,
    /// Omitted as a whole if the comparison exceeds the buffer limit.
    pub(super) patch: Option<String>,
}

/// Compare the verified checkout to its session start on the owning disk.
/// Fail if the original capture or the complete file list is unavailable.
pub(super) async fn read(
    git: &GitRunner,
    place: Option<&Place>,
    root: &Path,
    data: &Path,
    capture: PlainCapture,
) -> Result<PlainChanges, DiffError> {
    let mut files = stream_changes(git, place, root, Some((data, capture)))
        .await?
        .files;
    let mut stat = String::new();
    let mut patch = Some(String::new());
    loop {
        let batch = files.next_batch().await?;
        if batch.is_empty() {
            break;
        }
        for file in batch {
            if let Some(old) = &file.old_path {
                write!(stat, "{old:?} → ").expect("writing to a string");
            }
            let detail = if file.is_unreadable() {
                "unreadable".to_owned()
            } else if file.binary {
                "binary".to_owned()
            } else {
                let (added, removed) = file.patch.line_counts();
                format!("+{added} -{removed}")
            };
            writeln!(stat, "{:?} ({detail})", file.path).expect("writing to a string");
            if stat.len() > GIT_OUTPUT_MAX_BYTES {
                return Err(GitError::OutputTooLarge {
                    bound: GIT_OUTPUT_MAX_BYTES,
                }
                .into());
            }
            if !file.binary
                && !file.is_unreadable()
                && let Some(accumulated) = &mut patch
            {
                match file.patch.bytes().await {
                    Ok(bytes) => {
                        let text = String::from_utf8_lossy(&bytes);
                        if text.len() <= GIT_OUTPUT_MAX_BYTES - accumulated.len() {
                            accumulated.push_str(&text);
                        } else {
                            patch = None;
                        }
                    }
                    Err(DiffError::Git(GitError::OutputTooLarge { .. })) => patch = None,
                    Err(failure) => return Err(failure),
                }
            }
        }
    }
    files.finish().await?;
    Ok(PlainChanges { stat, patch })
}
