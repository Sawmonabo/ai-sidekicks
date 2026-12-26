//! GitLab needs both line numbers on unchanged lines. Read the pinned comparison once per
//! noted file, including both paths of a rename, without downloading the merge request's diff.

use std::collections::BTreeMap;

use diffy::{Line, Patch};
use serde_json::{Value, json};
use sha1::{Digest as _, Sha1};
use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::git::hosting::ReviewNoteFailure;
use sidekicks_contracts::review_note::{ReviewNote, ReviewNoteComparison, ReviewNoteSide};
use sidekicks_contracts::wire::integer::SafeInt;

use super::{DiffRefs, GitHosting, HEAD_CHANGED, HostingError, MergeRequest, review::failure};
use crate::git::diff;
use crate::git::process::{GitCall, background_read};

struct Coordinates {
    old: usize,
    new: usize,
    change: Option<ReviewNoteSide>,
}

/// Pairs each note with its host position. A stale head or unreadable file fails only its notes.
pub(super) async fn prepare<'a>(
    host: &GitHosting<'_>,
    request: &MergeRequest,
    notes: &'a [ReviewNote],
    failures: &mut Vec<ReviewNoteFailure>,
) -> Vec<(&'a ReviewNote, Value)> {
    const OUTSIDE: &str = "This file is outside the merge request diff.";
    let mut files: BTreeMap<_, Vec<_>> = BTreeMap::new();
    for note in notes {
        let ReviewNoteComparison::Committed(comparison) = &note.comparison else {
            continue;
        };
        if comparison.head_commit_id != request.sha {
            failures.push(failure(note.note_id, HEAD_CHANGED));
            continue;
        }
        files
            .entry((&note.path, note.old_path.as_ref()))
            .or_default()
            .push(note);
    }

    let mut prepared = Vec::with_capacity(notes.len());
    for ((path, old_path), notes) in files {
        let result = async {
            let refs = request
                .diff_refs
                .as_ref()
                .filter(|refs| refs.head_sha == request.sha)
                .ok_or_else(|| HostingError::Host("GitLab is still preparing the diff.".into()))?;
            let mut options = vec!["--literal-pathspecs"];
            options.extend_from_slice(diff::OPTIONS);
            options.extend([
                refs.base_sha.as_str(),
                refs.head_sha.as_str(),
                "--",
                path.as_str(),
            ]);
            if let Some(old_path) = old_path {
                options.push(old_path.as_str());
            }
            let call = GitCall::read(background_read(host.root, &options));
            let files = diff::files(host.git, host.place, call)
                .await
                .map_err(|error| HostingError::Host(error.to_string()))?;
            let file = files
                .into_iter()
                .find(|file| {
                    file.path == path.as_str()
                        && file.old_path.as_deref() == old_path.map(FilesystemPath::as_str)
                        && !file.binary
                })
                .ok_or_else(|| HostingError::Host(OUTSIDE.into()))?;
            let bytes = file
                .patch
                .bytes()
                .await
                .map_err(|error| HostingError::Host(error.to_string()))?;
            let sections = diff::text_sections(&bytes)
                .map_err(|error| HostingError::Host(error.to_string()))?;
            let (before, after) = match sections.as_slice() {
                [one] => (one, one),
                [deletion, addition] => (deletion, addition),
                _ => return Err(HostingError::Host(OUTSIDE.into())),
            };
            for &note in &notes {
                let patch = match note.side {
                    ReviewNoteSide::Removed => before,
                    ReviewNoteSide::Added => after,
                };
                prepared.push((note, position(patch, refs, note)));
            }
            Ok::<_, HostingError>(())
        }
        .await;
        if let Err(error) = result {
            for note in notes {
                failures.push(failure(note.note_id, &error.to_string()));
            }
        }
    }
    prepared
}

fn position(patch: &Patch<'_, [u8]>, refs: &DiffRefs, note: &ReviewNote) -> Value {
    let mut position = json!({
        "position_type": "text",
        "base_sha": refs.base_sha,
        "start_sha": refs.start_sha,
        "head_sha": refs.head_sha,
        "new_path": note.path,
        "old_path": note.old_path.as_ref().unwrap_or(&note.path),
    });
    let end = Coordinates::at(patch, note.side, note.line);
    end.write_lines(&mut position);
    if let Some(first) = note.start_line.filter(|line| *line < note.line) {
        let start = Coordinates::at(patch, note.side, first);
        let hash = base16ct::lower::encode_string(&Sha1::digest(note.path.as_str().as_bytes()));
        position["line_range"] = json!({
            "start": start.range_end(&hash),
            "end": end.range_end(&hash),
        });
    }
    position
}

impl Coordinates {
    fn at(patch: &Patch<'_, [u8]>, side: ReviewNoteSide, line: SafeInt<1>) -> Self {
        let target = usize::try_from(line.get()).expect("a present line fits in memory");
        let on_side = |old, new| match side {
            ReviewNoteSide::Removed => old,
            ReviewNoteSide::Added => new,
        };
        let (mut old, mut new) = (1, 1);
        for hunk in patch.hunks() {
            let old_range = diff::hunk_lines(hunk.old_range());
            let new_range = diff::hunk_lines(hunk.new_range());
            if target < on_side(old_range.start, new_range.start) {
                break;
            }
            old = old_range.start;
            new = new_range.start;
            for row in hunk.lines() {
                let change = match row {
                    Line::Context(_) => None,
                    Line::Insert(_) => Some(ReviewNoteSide::Added),
                    Line::Delete(_) => Some(ReviewNoteSide::Removed),
                };
                if target == on_side(old, new) && change.is_none_or(|change| change == side) {
                    return Self { old, new, change };
                }
                old += usize::from(change != Some(ReviewNoteSide::Added));
                new += usize::from(change != Some(ReviewNoteSide::Removed));
            }
        }
        // A note in an expanded gap is on unchanged text, offset by the preceding hunk.
        let offset = target - on_side(old, new);
        Self {
            old: old + offset,
            new: new + offset,
            change: None,
        }
    }

    fn write_lines(&self, position: &mut Value) {
        if self.change != Some(ReviewNoteSide::Added) {
            position["old_line"] = json!(self.old);
        }
        if self.change != Some(ReviewNoteSide::Removed) {
            position["new_line"] = json!(self.new);
        }
    }

    fn range_end(&self, hash: &str) -> Value {
        // The line code uses both cursors even on a line present on only one side.
        let mut end = json!({"line_code": format!("{hash}_{}_{}", self.old, self.new)});
        self.write_lines(&mut end);
        if let Some(side) = self.change {
            end["type"] = json!(match side {
                ReviewNoteSide::Added => "new",
                ReviewNoteSide::Removed => "old",
            });
        }
        end
    }
}
