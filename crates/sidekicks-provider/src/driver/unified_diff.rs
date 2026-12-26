//! Unified diffs as a transcript patch row shows them: the lines a diff adds and removes, and a
//! whole file's text written as a diff that adds or removes every line.

use diffy::{Line, Patch};
use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::git::hosting::DiffSide;
use sidekicks_contracts::transcript::content::TranscriptPatchUnreadableReason;
use sidekicks_contracts::wire::integer::MAX_SAFE_INTEGER;
use sidekicks_store::transcript::whole_patch::WholePatchFile;

/// The added and removed lines of a unified diff.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UnifiedDiffCounts {
    /// Lines added inside the hunks.
    pub additions: u64,
    /// Lines removed inside the hunks.
    pub deletions: u64,
}

/// Keep the provider's counts on a valid patch. A malformed patch keeps its original
/// provider text, including anything the driver removed to produce the unified diff.
pub fn read_unified_diff(
    path: FilesystemPath,
    old_path: Option<FilesystemPath>,
    patch: &str,
    reported: Option<UnifiedDiffCounts>,
    raw_patch: impl FnOnce() -> String,
) -> WholePatchFile {
    let Some(actual) = count_unified_diff(patch) else {
        return WholePatchFile::Unreadable {
            path,
            old_path,
            unavailable: TranscriptPatchUnreadableReason::Value,
            raw_patch: raw_patch(),
        };
    };
    let counts = reported.unwrap_or(actual);
    WholePatchFile::Read {
        path,
        old_path,
        patch: patch.to_owned(),
        additions: counts.additions,
        deletions: counts.deletions,
    }
}

// diffy checks hunk lengths and ordering, but permits arbitrary preambles and trailing
// text. Check the unconsumed lines too, so a signed line cannot silently disappear.
fn count_unified_diff(diff: &str) -> Option<UnifiedDiffCounts> {
    let mut counts = UnifiedDiffCounts {
        additions: 0,
        deletions: 0,
    };
    if diff.is_empty() {
        return Some(counts);
    }
    let mut lines = diff.lines().peekable();
    let mut header_change = false;
    let mut file_headers = false;
    while let Some(line) = lines.next_if(|line| !line.starts_with("@@")) {
        if let Some(old) = line.strip_prefix("--- ") {
            let new = lines.next()?.strip_prefix("+++ ")?;
            if file_headers || old.is_empty() || new.is_empty() {
                return None;
            }
            file_headers = true;
            header_change |= old == "/dev/null" || new == "/dev/null";
        } else if line.starts_with(['+', '-', '\\']) {
            return None;
        } else {
            header_change |= line.starts_with("new file mode ")
                || line.starts_with("deleted file mode ")
                || line.starts_with("new mode ")
                || line.starts_with("rename to ")
                || line.starts_with("copy to ")
                || line.starts_with("Binary files ")
                || line == "GIT binary patch";
        }
    }
    // An empty file can end at the second header without a terminating LF.
    if lines.peek().is_none() {
        return header_change.then_some(counts);
    }
    let patch = Patch::from_str(diff).ok()?;
    for hunk in patch.hunks() {
        lines.next()?.strip_prefix("@@ ")?;
        if hunk.lines().is_empty() {
            return None;
        }
        for range in [hunk.old_range(), hunk.new_range()] {
            if (range.start() == 0 && !range.is_empty())
                || range.end() as u64 > MAX_SAFE_INTEGER - u64::from(range.is_empty())
            {
                return None;
            }
        }
        for line in hunk.lines() {
            lines.next()?;
            match line {
                Line::Insert(_) => counts.additions += 1,
                Line::Delete(_) => counts.deletions += 1,
                Line::Context(_) => {}
            }
            let _ = lines.next_if_eq(&"\\ No newline at end of file");
        }
    }
    if patch.hunks().is_empty() || lines.any(|line| !line.is_empty()) {
        return None;
    }
    Some(counts)
}

/// An addition or deletion sent as the whole text of the only side that exists.
/// The headers distinguish an empty file from a missing patch even without a hunk.
pub fn whole_file_patch(path: FilesystemPath, side: DiffSide, text: &str) -> WholePatchFile {
    let count = text.lines().count();
    let (mut patch, mark, additions, deletions) = match side {
        DiffSide::New => (
            format!("--- /dev/null\n+++ {}\n", patch_path('b', &path)),
            '+',
            count,
            0,
        ),
        DiffSide::Old => (
            format!("--- {}\n+++ /dev/null\n", patch_path('a', &path)),
            '-',
            0,
            count,
        ),
    };
    if count > 0 {
        let header = match side {
            DiffSide::New => format!("@@ -0,0 +1,{count} @@\n"),
            DiffSide::Old => format!("@@ -1,{count} +0,0 @@\n"),
        };
        patch.reserve(header.len() + text.len() + count);
        patch.push_str(&header);
        for line in text.split_inclusive('\n') {
            patch.push(mark);
            patch.push_str(line);
        }
        if !text.ends_with('\n') {
            patch.push_str("\n\\ No newline at end of file\n");
        }
    }
    WholePatchFile::Read {
        path,
        old_path: None,
        patch,
        additions: additions as u64,
        deletions: deletions as u64,
    }
}

// A path is display text. Even a newline in it must stay within one file header.
fn patch_path(prefix: char, path: &FilesystemPath) -> String {
    let name = format!("{prefix}/{}", path.as_str());
    if name.contains(['\t', '\r', '\n', '"', '\\']) || name.ends_with(' ') {
        serde_json::to_string(&name).expect("a file name serializes as a string")
    } else {
        name
    }
}
