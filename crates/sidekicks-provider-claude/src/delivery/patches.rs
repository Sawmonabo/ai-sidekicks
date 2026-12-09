//! The patch a Claude Code file-changing call made, with the lines it added and removed, read from
//! the call's own result: `gitDiff` where Claude Code sends one; a created file's whole text; a
//! notebook cell's edit, diffed from its old source to its new; else the `structuredPatch` hunks,
//! counted line by line. A result with no patch reads as absent, and one whose patch cannot be read
//! keeps the patch's text as sent.

use std::fmt::Display;

use diffy::Line;
use serde_json::{Map, Value};
use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::transcript::content::{
    TranscriptPatchAbsentReason, TranscriptPatchUnreadableReason,
};
use sidekicks_provider::driver::unified_diff::{count_unified_diff, mark_every_line};
use sidekicks_provider::record_readers::{read_count, read_non_empty_string};
use sidekicks_store::transcript::whole_patch::WholePatchFile;

use crate::delivery::file_tool_writes::is_failed_notebook_edit;

// A patch with the lines it adds and removes.
type CountedPatch = (String, u64, u64);

/// The patch one file-changing call's result carries, read in this order: `gitDiff`, a created
/// file's `content`, a notebook cell's sources, then `structuredPatch`, which reads `Absent` when
/// missing or empty and `Unreadable` when malformed. `None` for a result that names no file, or a
/// path the wire refuses (a NUL, past the cap). `tool_use_result` is untrusted provider output.
pub(crate) fn read_claude_patch_file(tool_use_result: &Value) -> Option<WholePatchFile> {
    let result = tool_use_result.as_object()?;
    let path = read_non_empty_string(result, "filePath")
        .or_else(|| read_non_empty_string(result, "notebook_path"))?;
    let path = FilesystemPath::new(path.to_owned()).ok()?;
    let patch = read_git_diff(result)
        .or_else(|| read_created_file(result))
        .or_else(|| read_notebook_cell_edit(result));
    if let Some((patch, additions, deletions)) = patch {
        return Some(WholePatchFile::Read {
            path,
            old_path: None,
            patch,
            additions,
            deletions,
        });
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
    Some(match read_structured_patch(hunks) {
        Some((patch, additions, deletions)) => WholePatchFile::Read {
            path,
            old_path: None,
            patch,
            additions,
            deletions,
        },
        None => WholePatchFile::Unreadable {
            path,
            old_path: None,
            unavailable: TranscriptPatchUnreadableReason::Value,
            raw_patch: hunks.to_string(),
        },
    })
}

// The counts of `patch` from the provider's own report where it sends both, else its lines.
fn count_patch(patch: String, reported: Option<(u64, u64)>) -> CountedPatch {
    let (additions, deletions) = reported.unwrap_or_else(|| {
        let counts = count_unified_diff(&patch);
        (counts.additions, counts.deletions)
    });
    (patch, additions, deletions)
}

fn read_git_diff(result: &Map<String, Value>) -> Option<CountedPatch> {
    let git_diff = result.get("gitDiff")?.as_object()?;
    let patch = git_diff.get("patch")?.as_str()?;
    let reported = read_count(git_diff, "additions").zip(read_count(git_diff, "deletions"));
    Some(count_patch(patch.to_owned(), reported))
}

// Claude Code sends a created file with no hunks and its whole text in `content`.
fn read_created_file(result: &Map<String, Value>) -> Option<CountedPatch> {
    if result.get("type")?.as_str()? != "create" {
        return None;
    }
    let (patch, additions) = mark_every_line(result.get("content")?.as_str()?, '+');
    Some((patch, additions, 0))
}

// A notebook edit's one cell, from its old source to its new: an inserted cell from nothing, a
// deleted one to nothing. A failed edit, which changed nothing, reads no patch.
fn read_notebook_cell_edit(result: &Map<String, Value>) -> Option<CountedPatch> {
    if is_failed_notebook_edit(result) {
        return None;
    }
    let old_source = || result.get("old_source")?.as_str();
    let new_source = result.get("new_source")?.as_str()?;
    let (old_source, new_source) = match result.get("edit_mode")?.as_str()? {
        "replace" => (old_source()?, new_source),
        "insert" => ("", new_source),
        "delete" => (old_source()?, ""),
        _ => return None,
    };
    let cell_patch = diffy::create_patch(old_source, new_source);
    let mut text: Vec<String> = Vec::new();
    for hunk in cell_patch.hunks() {
        let (old_range, new_range) = (hunk.old_range(), hunk.new_range());
        text.push(write_hunk_header(
            old_range.start(),
            old_range.len(),
            new_range.start(),
            new_range.len(),
        ));
        for line in hunk.lines() {
            let (mark, line) = match line {
                Line::Context(line) => (' ', *line),
                Line::Delete(line) => ('-', *line),
                Line::Insert(line) => ('+', *line),
            };
            text.push(format!("{mark}{}", line.strip_suffix('\n').unwrap_or(line)));
        }
    }
    Some(count_patch(text.join("\n"), None))
}

// A unified hunk header, both ranges written with their lengths.
fn write_hunk_header(
    old_start: impl Display,
    old_lines: impl Display,
    new_start: impl Display,
    new_lines: impl Display,
) -> String {
    format!("@@ -{old_start},{old_lines} +{new_start},{new_lines} @@")
}

// Each hunk as its unified header and lines, counted as any unified diff is; `None` when the
// hunks are malformed.
fn read_structured_patch(hunks: &Value) -> Option<CountedPatch> {
    let mut text: Vec<String> = Vec::new();
    for hunk in hunks.as_array()? {
        let hunk = hunk.as_object()?;
        let lines = hunk.get("lines")?.as_array()?;
        text.push(write_hunk_header(
            read_count(hunk, "oldStart")?,
            read_count(hunk, "oldLines")?,
            read_count(hunk, "newStart")?,
            read_count(hunk, "newLines")?,
        ));
        for line in lines {
            text.push(line.as_str()?.to_owned());
        }
    }
    Some(count_patch(text.join("\n"), None))
}
