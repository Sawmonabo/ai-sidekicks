//! Unified diffs as a transcript patch row shows them: the lines a diff adds and removes, and a
//! whole file's text written as a diff that adds or removes every line.

/// The added and removed lines of a unified diff.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct UnifiedDiffCounts {
    /// Lines added inside the hunks.
    pub(crate) additions: u64,
    /// Lines removed inside the hunks.
    pub(crate) deletions: u64,
}

/// Counts the added and removed lines inside a unified diff's hunks only, so a removed line whose
/// own text starts with `--` reads `---` and is still a removal.
pub(crate) fn count_unified_diff(diff: &str) -> UnifiedDiffCounts {
    let mut counts = UnifiedDiffCounts {
        additions: 0,
        deletions: 0,
    };
    let mut is_in_hunk = false;
    for line in diff.split('\n') {
        if line.starts_with("@@") {
            is_in_hunk = true;
        } else if is_in_hunk && line.starts_with('+') {
            counts.additions += 1;
        } else if is_in_hunk && line.starts_with('-') {
            counts.deletions += 1;
        }
    }
    counts
}

/// A whole file's text as patch lines, each with `mark` (`+` for a file added, `-` for one
/// removed), and how many there are. A file that ends in a newline has no line after it, and an
/// empty file has none at all.
pub(crate) fn mark_every_line(text: &str, mark: char) -> (String, u64) {
    let mut patch = String::with_capacity(text.len());
    let mut count: u64 = 0;
    for line in text.split_terminator('\n') {
        if count > 0 {
            patch.push('\n');
        }
        patch.push(mark);
        patch.push_str(line);
        count += 1;
    }
    (patch, count)
}
