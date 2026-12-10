//! The patch of each file a Codex file change touched, with the lines it added and removed,
//! counted from the file's own `diff`: an update's unified diff line by line, an added file's
//! every line added and a deleted file's every line removed, since Codex sends those files whole.
//! A moved file is named by its new path, its old one kept beside it.

use serde_json::{Map, Value};
use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::transcript::content::{
    TranscriptPatchAbsentReason, TranscriptPatchUnreadableReason,
};
use sidekicks_provider::driver::unified_diff::{count_unified_diff, mark_every_line};
use sidekicks_provider::record_readers::read_non_empty_string;
use sidekicks_store::transcript::whole_patch::WholePatchFile;

/// Where a Codex update left its file (`kind.move_path`).
pub(crate) enum CodexFileMove {
    /// Not moved: no `move_path`, or `null`.
    InPlace,
    /// Moved to this path, as sent.
    To(FilesystemPath),
    /// A `move_path` that names no path the wire can carry.
    Unreadable,
}

/// How Codex says a file changed (`PatchChangeKind`).
pub(crate) enum CodexPatchChangeKind {
    /// A new file, its `diff` the whole content.
    Add,
    /// A removed file, its `diff` the content it had.
    Delete,
    /// A changed file, its `diff` a unified diff, perhaps moved.
    Update(CodexFileMove),
}

/// Every file a `fileChange` item's `changes` touched, each with its whole patch and counts, or
/// why there is none; a change that names no file, or one whose path the wire refuses, is skipped.
pub(crate) fn read_codex_patch_files(item: &Map<String, Value>) -> Vec<WholePatchFile> {
    item.get("changes")
        .and_then(Value::as_array)
        .map_or_default(|changes| changes.iter().filter_map(read_codex_patch_file).collect())
}

/// One `FileUpdateChange` as a patch with its counts; `Absent` when it carries no `diff`, and
/// `Unreadable`, with the text as sent, when its `diff`, kind or `move_path` cannot be read.
/// `None` when it names no file the wire can carry.
fn read_codex_patch_file(change: &Value) -> Option<WholePatchFile> {
    let change = change.as_object()?;
    let path = FilesystemPath::new(read_non_empty_string(change, "path")?.to_owned()).ok()?;
    let kind = read_change_kind(change);
    // A move is named by its new path; an unreadable `move_path` leaves the change's own.
    let (named_path, old_path) =
        if let Some(CodexPatchChangeKind::Update(CodexFileMove::To(new_path))) = &kind {
            (new_path.clone(), Some(path.clone()))
        } else {
            (path.clone(), None)
        };
    let diff = match change.get("diff") {
        None | Some(Value::Null) => {
            return Some(WholePatchFile::Absent {
                path: named_path,
                old_path,
                unavailable: TranscriptPatchAbsentReason::Value,
            });
        }
        Some(Value::String(diff)) => diff,
        Some(diff) => {
            return Some(WholePatchFile::Unreadable {
                path: named_path,
                old_path,
                unavailable: TranscriptPatchUnreadableReason::Value,
                raw_patch: diff.to_string(),
            });
        }
    };
    Some(match kind {
        None | Some(CodexPatchChangeKind::Update(CodexFileMove::Unreadable)) => {
            WholePatchFile::Unreadable {
                path,
                old_path: None,
                unavailable: TranscriptPatchUnreadableReason::Value,
                raw_patch: diff.clone(),
            }
        }
        Some(CodexPatchChangeKind::Update(CodexFileMove::InPlace)) => {
            read_unified_diff(named_path, old_path, diff)
        }
        // Codex's app-server appends the move to a moved file's diff; its own terminal app strips
        // that exact line, and so does this read.
        Some(CodexPatchChangeKind::Update(CodexFileMove::To(new_path))) => {
            let diff = strip_codex_move_suffix(diff, new_path.as_str());
            read_unified_diff(named_path, old_path, diff)
        }
        Some(CodexPatchChangeKind::Add) => {
            let (patch, additions) = mark_every_line(diff, '+');
            WholePatchFile::Read {
                path: named_path,
                old_path,
                patch,
                additions,
                deletions: 0,
            }
        }
        Some(CodexPatchChangeKind::Delete) => {
            let (patch, deletions) = mark_every_line(diff, '-');
            WholePatchFile::Read {
                path: named_path,
                old_path,
                patch,
                additions: 0,
                deletions,
            }
        }
    })
}

/// The unified diff of an update Codex moved to `new_path`, without the line naming the move
/// that Codex's app-server appends to it.
pub(crate) fn strip_codex_move_suffix<'diff>(diff: &'diff str, new_path: &str) -> &'diff str {
    diff.strip_suffix(&format!("\n\nMoved to: {new_path}"))
        .unwrap_or(diff)
}

/// How a `FileUpdateChange` changed its file, sent as `{type}` or as the bare word; `None` for a
/// kind not listed here.
pub(crate) fn read_change_kind(change: &Map<String, Value>) -> Option<CodexPatchChangeKind> {
    let kind = change.get("kind")?;
    let (word, move_path) = match kind.as_object() {
        Some(kind) => (kind.get("type")?, kind.get("move_path")),
        None => (kind, None),
    };
    match word.as_str()? {
        "add" => Some(CodexPatchChangeKind::Add),
        "delete" => Some(CodexPatchChangeKind::Delete),
        "update" => Some(CodexPatchChangeKind::Update(match move_path {
            None | Some(Value::Null) => CodexFileMove::InPlace,
            Some(move_path) => move_path
                .as_str()
                .and_then(|move_path| FilesystemPath::new(move_path.to_owned()).ok())
                .map_or(CodexFileMove::Unreadable, CodexFileMove::To),
        })),
        _ => None,
    }
}

fn read_unified_diff(
    path: FilesystemPath,
    old_path: Option<FilesystemPath>,
    patch: &str,
) -> WholePatchFile {
    let counts = count_unified_diff(patch);
    WholePatchFile::Read {
        path,
        old_path,
        patch: patch.to_owned(),
        additions: counts.additions,
        deletions: counts.deletions,
    }
}
