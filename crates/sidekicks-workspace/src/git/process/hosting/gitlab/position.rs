//! GitLab needs both line numbers on unchanged lines. Read the pinned comparison once,
//! retaining only noted paths and matching both ends of a rename.

use std::collections::BTreeMap;
use std::path::Path;

use serde_json::{Value, json};
use sha1::{Digest as _, Sha1};
use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::git::hosting::ReviewNoteFailure;
use sidekicks_contracts::review_note::{ReviewNote, ReviewNoteComparison, ReviewNoteSide};

use super::{DiffRefs, GitHosting, HEAD_CHANGED, MergeRequest, review::failure};
use crate::git::diff::catalog::stream_patches;
use crate::git::diff::{DiffError, Patch, PatchPosition};

const OUTSIDE: &str = "This file is outside the merge request diff.";

/// Pairs each note with its host position. A stale head or unreadable file fails only its notes.
pub(super) async fn prepare<'a>(
    host: &GitHosting<'_>,
    root: &Path,
    request: &MergeRequest,
    notes: &'a [ReviewNote],
    failures: &mut Vec<ReviewNoteFailure>,
) -> Vec<(&'a ReviewNote, Value)> {
    let mut requested = BTreeMap::<_, Vec<_>>::new();
    for note in notes {
        let ReviewNoteComparison::Committed(comparison) = &note.comparison else {
            continue;
        };
        if comparison.head_commit_id != request.sha {
            failures.push(failure(note.note_id, HEAD_CHANGED));
            continue;
        }
        requested.entry(note.path.as_str()).or_default().push(note);
    }
    if requested.is_empty() {
        return Vec::new();
    }

    let files = async {
        let refs = request
            .diff_refs
            .as_ref()
            .filter(|refs| refs.head_sha == request.sha)
            .ok_or_else(|| "GitLab is still preparing the diff.".to_owned())?;
        let files = stream_patches(
            host.git,
            host.place,
            root,
            refs.base_sha.as_str(),
            refs.head_sha.as_str(),
        )
        .await
        .map_err(|error| error.to_string())?
        .noted_files(|path| requested.contains_key(path))
        .await
        .map_err(|error| error.to_string())?;
        Ok::<_, String>((refs, files))
    }
    .await;
    let (refs, files) = match files {
        Ok(selected) => selected,
        Err(reason) => {
            for note in requested.into_values().flatten() {
                failures.push(failure(note.note_id, &reason));
            }
            return Vec::new();
        }
    };

    let mut prepared = Vec::with_capacity(notes.len());
    for file in files {
        let Some(notes) = requested.remove(file.path.as_str()) else {
            continue;
        };
        for note in notes {
            if file.old_path.as_deref() != note.old_path.as_ref().map(FilesystemPath::as_str) {
                failures.push(failure(note.note_id, OUTSIDE));
                continue;
            }
            match position(&file.patch, refs, note).await {
                Ok(Some(value)) => prepared.push((note, value)),
                Ok(None) => failures.push(failure(note.note_id, OUTSIDE)),
                Err(error) => failures.push(failure(note.note_id, &error.to_string())),
            }
        }
    }
    for note in requested.into_values().flatten() {
        failures.push(failure(note.note_id, OUTSIDE));
    }
    prepared
}

async fn position(
    patch: &Patch,
    refs: &DiffRefs,
    note: &ReviewNote,
) -> Result<Option<Value>, DiffError> {
    let Some(end) = patch.locate(note.side, note.line).await? else {
        return Ok(None);
    };
    let mut position = json!({
        "position_type": "text",
        "base_sha": refs.base_sha,
        "start_sha": refs.target_at_start,
        "head_sha": refs.head_sha,
        "new_path": note.path,
        "old_path": note.old_path.as_ref().unwrap_or(&note.path),
    });
    write_lines(&end, &mut position);
    if let Some(first) = note.start_line.filter(|line| *line < note.line) {
        let Some(start) = patch.locate(note.side, first).await? else {
            return Ok(None);
        };
        let hash = base16ct::lower::encode_string(&Sha1::digest(note.path.as_str().as_bytes()));
        position["line_range"] = json!({
            "start": range_end(&start, &hash),
            "end": range_end(&end, &hash),
        });
    }
    Ok(Some(position))
}

fn write_lines(line: &PatchPosition, position: &mut Value) {
    if line.change != Some(ReviewNoteSide::Added) {
        position["old_line"] = json!(line.old);
    }
    if line.change != Some(ReviewNoteSide::Removed) {
        position["new_line"] = json!(line.new);
    }
}

fn range_end(line: &PatchPosition, hash: &str) -> Value {
    // The line code uses both cursors even on a line present on only one side.
    let mut end = json!({"line_code": format!("{hash}_{}_{}", line.old, line.new)});
    write_lines(line, &mut end);
    if let Some(side) = line.change {
        end["type"] = json!(match side {
            ReviewNoteSide::Added => "new",
            ReviewNoteSide::Removed => "old",
        });
    }
    end
}
