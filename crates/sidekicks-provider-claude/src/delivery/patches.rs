//! The patch a Claude Code file-changing call made, with the lines it added and removed, read from
//! the call's own result: `gitDiff` where Claude Code sends one; a created file's whole text; a
//! notebook cell's edit, diffed from its old source to its new; else the `structuredPatch` hunks,
//! counted line by line. A result with no patch reads as absent, and one whose patch cannot be read
//! keeps the patch's text as sent.

use std::collections::HashMap;

use serde_json::value::RawValue;
use serde_json::{Map, Value};
use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::git::hosting::DiffSide;
use sidekicks_contracts::transcript::content::{
    TranscriptPatchAbsentReason, TranscriptPatchUnreadableReason,
};
use sidekicks_provider::driver::unified_diff::{
    UnifiedDiffCounts, read_unified_diff, whole_file_patch,
};
use sidekicks_provider::record_readers::read_count;
use sidekicks_store::transcript::whole_patch::WholePatchFile;

use crate::delivery::file_tool_writes::ClaudeFileTool;

/// The patch one file-changing call's result carries, read in this order: `gitDiff`, a created
/// file's `content`, a notebook cell's sources, then `structuredPatch`, which reads `Absent` when
/// missing or empty and `Unreadable` when malformed. Returns `None` for a staged or failed write
/// and a missing or unrepresentable path.
pub(crate) fn read_claude_patch_file(
    tool: ClaudeFileTool,
    tool_use_result: &Value,
    raw_result: &RawValue,
) -> Option<WholePatchFile> {
    let result = tool_use_result.as_object()?;
    if tool.left_file_unchanged(result) {
        return None;
    }
    let path = tool.result_path(result)?;
    let path = FilesystemPath::new(path.to_owned()).ok()?;
    if let Some(git_diff) = result.get("gitDiff").filter(|diff| !diff.is_null()) {
        let Some(patch_value) = git_diff.get("patch") else {
            return Some(unreadable(
                path,
                raw_change(raw_result, &["gitDiff"], git_diff),
            ));
        };
        let Some(patch) = patch_value.as_str() else {
            let raw = raw_change(raw_result, &["gitDiff", "patch"], patch_value);
            return Some(unreadable(path, raw));
        };
        let git_diff = git_diff.as_object()?;
        let reported = read_count(git_diff, "additions")
            .zip(read_count(git_diff, "deletions"))
            .map(|(additions, deletions)| UnifiedDiffCounts {
                additions,
                deletions,
            });
        return Some(read_unified_diff(path, None, patch, reported, || {
            patch.to_owned()
        }));
    }
    if result.get("type").and_then(Value::as_str) == Some("create")
        && let Some(content) = result.get("content").and_then(Value::as_str)
    {
        return Some(whole_file_patch(path, DiffSide::New, content));
    }
    if let Some(patch) = read_notebook_cell_edit(result) {
        return Some(read_unified_diff(path, None, &patch, None, || {
            patch.clone()
        }));
    }
    let hunks = match result.get("structuredPatch") {
        None | Some(Value::Null) => None,
        Some(Value::Array(hunks)) if hunks.is_empty() => None,
        Some(hunks) => Some(hunks),
    };
    let Some(hunks) = hunks else {
        // Claude Code sends no hunks when nothing changed, the diff timed out or the old text was
        // too large to diff.
        return Some(WholePatchFile::Absent {
            path,
            old_path: None,
            unavailable: TranscriptPatchAbsentReason::Value,
        });
    };
    let raw = || raw_change(raw_result, &["structuredPatch"], hunks);
    Some(match read_structured_patch(hunks) {
        Some(patch) => read_unified_diff(path, None, &patch, None, raw),
        None => unreadable(path, raw()),
    })
}

// Only on failure, recover the original JSON fragment without exposing other tool fields.
fn raw_change(result: &RawValue, keys: &[&str], value: &Value) -> String {
    if let Some(text) = value.as_str() {
        return text.to_owned();
    }
    let raw = keys.iter().try_fold(result, |parent, key| {
        serde_json::from_str::<HashMap<String, &RawValue>>(parent.get())
            .ok()?
            .remove(*key)
    });
    raw.map_or_else(|| value.to_string(), |raw| raw.get().to_owned())
}

fn unreadable(path: FilesystemPath, raw_patch: String) -> WholePatchFile {
    WholePatchFile::Unreadable {
        path,
        old_path: None,
        unavailable: TranscriptPatchUnreadableReason::Value,
        raw_patch,
    }
}

// A notebook edit's one cell, from its old source to its new: an inserted cell from nothing, a
// deleted one to nothing. A failed edit, which changed nothing, reads no patch.
fn read_notebook_cell_edit(result: &Map<String, Value>) -> Option<String> {
    let old_source = || result.get("old_source")?.as_str();
    let new_source = result.get("new_source")?.as_str()?;
    let (old_source, new_source) = match result.get("edit_mode")?.as_str()? {
        "replace" => (old_source()?, new_source),
        "insert" => ("", new_source),
        "delete" => (old_source()?, ""),
        _ => return None,
    };
    // Keep diffy's missing-newline annotations on each side of the cell.
    let patch = diffy::create_patch(old_source, new_source);
    Some(if patch.hunks().is_empty() {
        String::new()
    } else {
        patch.to_string()
    })
}

// Each hunk as its unified header and lines, counted as any unified diff is; `None` when the
// hunks are malformed.
fn read_structured_patch(hunks: &Value) -> Option<String> {
    let mut text: Vec<String> = Vec::new();
    for hunk in hunks.as_array()? {
        let hunk = hunk.as_object()?;
        let lines = hunk.get("lines")?.as_array()?;
        let old_start = read_count(hunk, "oldStart")?;
        let old_lines = read_count(hunk, "oldLines")?;
        let new_start = read_count(hunk, "newStart")?;
        let new_lines = read_count(hunk, "newLines")?;
        text.push(format!(
            "@@ -{old_start},{old_lines} +{new_start},{new_lines} @@"
        ));
        for line in lines {
            let line = line.as_str()?;
            if line.contains('\n') || !(line.is_empty() || line.starts_with([' ', '+', '-', '\\']))
            {
                return None;
            }
            // A final blank context line needs its prefix to survive joining the array.
            text.push(if line.is_empty() { " " } else { line }.to_owned());
        }
    }
    Some(text.join("\n"))
}
