//! The patch of each file a Codex file change touched, with the lines it added and removed,
//! counted from the file's own `diff`: an update's unified diff line by line, an added file's
//! every line added and a deleted file's every line removed, since Codex sends those files whole.
//! A moved file is named by its new path, its old one kept beside it.

use serde_json::{Map, Value, json};
use sidekicks_contracts::canonical_json::digest_canonical_json;
use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::git::hosting::DiffSide;
use sidekicks_contracts::release_manifest::Sha256Hex;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::transcript::content::{
    TranscriptPatchAbsentReason, TranscriptPatchUnreadableReason,
};
use sidekicks_provider::driver::unified_diff::{read_unified_diff, whole_file_patch};
use sidekicks_provider::record_readers::read_non_empty_string;
use sidekicks_store::transcript::whole_patch::WholePatchFile;

/// A file approval names only the item. Bind it to that item's own turn and keep the
/// evidence for a path correction without holding the file contents.
pub(crate) struct CodexFileChange {
    run: RunId,
    thread: String,
    turn: String,
    /// Destinations shown on the card.
    pub(crate) paths: Vec<String>,
    /// Everything about a single change except its editable destination.
    pub(crate) patch: Option<Sha256Hex>,
}

impl CodexFileChange {
    /// Read the change when the item opens.
    pub(crate) fn read(run: RunId, thread: &str, turn: &str, item: &Map<String, Value>) -> Self {
        Self {
            run,
            thread: thread.to_owned(),
            turn: turn.to_owned(),
            paths: read_codex_patch_files(item)
                .iter()
                .map(|file| file.path().as_str().to_owned())
                .collect(),
            patch: single_patch_digest(item),
        }
    }

    /// Do not borrow the change of a different conversation, turn or run with the same item id.
    pub(crate) fn matches(&self, run: RunId, params: &Map<String, Value>) -> bool {
        self.run == run
            && read_non_empty_string(params, "threadId") == Some(self.thread.as_str())
            && read_non_empty_string(params, "turnId") == Some(self.turn.as_str())
    }
}

fn single_patch_digest(item: &Map<String, Value>) -> Option<Sha256Hex> {
    let [change] = item.get("changes")?.as_array()?.as_slice() else {
        return None;
    };
    let change = change.as_object()?;
    let diff = change.get("diff")?.as_str()?;
    let identity = match read_change_kind(change)? {
        CodexPatchChangeKind::Add => json!(["add", diff]),
        CodexPatchChangeKind::Delete => json!(["delete", diff]),
        CodexPatchChangeKind::Update(CodexFileMove::InPlace) => json!(["update", diff]),
        CodexPatchChangeKind::Update(CodexFileMove::To(destination)) => {
            let source = read_non_empty_string(change, "path")?;
            json!([
                "move",
                source,
                strip_codex_move_suffix(diff, destination.as_str())
            ])
        }
        CodexPatchChangeKind::Update(CodexFileMove::Unreadable) => return None,
    };
    digest_canonical_json(&identity).ok()
}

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
            read_unified_diff(named_path, old_path, diff, None, || diff.clone())
        }
        // Codex's app-server appends the move to a moved file's diff; its own terminal app strips
        // that exact line, and so does this read.
        Some(CodexPatchChangeKind::Update(CodexFileMove::To(new_path))) => {
            let patch = strip_codex_move_suffix(diff, new_path.as_str());
            read_unified_diff(named_path, old_path, patch, None, || diff.clone())
        }
        Some(CodexPatchChangeKind::Add) => whole_file_patch(path, DiffSide::New, diff),
        Some(CodexPatchChangeKind::Delete) => whole_file_patch(path, DiffSide::Old, diff),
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
