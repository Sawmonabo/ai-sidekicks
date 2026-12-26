//! Join Git's NUL-delimited records to the following patch sections by their shared order.
//! Keep byte offsets into the selected stream, even for binary data and very long lines.

use std::ops::Range;

use tokio::io::{AsyncBufRead, AsyncBufReadExt as _, AsyncReadExt as _};

use super::{DiffError, FilePatch, blob};
use crate::git::process::{GIT_OUTPUT_MAX_BYTES, GitError, GitSpool, GitStorage};

// The longest prefix inspected is "index " followed by two full SHA-256 IDs and a mode.
const HEADER_PREFIX: usize = 160;

/// One file's complete patch. A file Git could not read has no selected bytes.
#[derive(Default)]
pub struct Patch {
    selected: Option<GitStorage>,
    range: Range<usize>,
    /// Added hunk lines across this file's sections.
    pub(super) added: usize,
    /// Removed hunk lines across this file's sections.
    pub(super) removed: usize,
}

impl Patch {
    /// Whether there are no bytes for this path.
    pub fn is_empty(&self) -> bool {
        self.range.is_empty()
    }

    /// Fail before a whole-buffer operation starts if the selection exceeds its budget.
    pub fn require_buffered(&self) -> Result<(), DiffError> {
        if self
            .selected
            .as_ref()
            .is_some_and(|selection| selection.len() > GIT_OUTPUT_MAX_BYTES)
        {
            return Err(GitError::OutputTooLarge {
                bound: GIT_OUTPUT_MAX_BYTES,
            }
            .into());
        }
        Ok(())
    }

    /// Materialize a patch for a whole-buffer consumer. Enforce the Git buffer limit
    /// on the comparison, including when the consumer collects all its files.
    /// Return a read error if the selected bytes cannot be recovered.
    pub async fn bytes(&self) -> Result<Vec<u8>, DiffError> {
        let Some(selection) = &self.selected else {
            return Ok(Vec::new());
        };
        self.require_buffered()?;
        Ok(selection.bytes(self.range.clone()).await?)
    }
}

/// Parse one finished selection. Reject missing records, missing sections and extra bytes.
pub(super) async fn files(spool: GitSpool) -> Result<Vec<FilePatch>, DiffError> {
    let selected = spool.finish().await?;
    let length = selected.len();
    if length == 0 {
        return Ok(Vec::new());
    }
    let mut reader = Reader {
        input: selected.clone().reader(),
        position: 0,
        length,
    };
    let mut files = Vec::new();
    while reader.input.fill_buf().await?.starts_with(b":") {
        let header = reader.field().await?;
        let header = header.strip_prefix(':').ok_or(DiffError::Incomplete)?;
        let mut parts = header.split(' ');
        let mut next = || parts.next().ok_or(DiffError::Incomplete);
        let old_mode = next()?;
        let new_mode = next()?;
        let old_blob_id = blob(next()?)?;
        let new_blob_id = blob(next()?)?;
        let status = next()?.bytes().next().ok_or(DiffError::Incomplete)?;
        if !matches!(status, b'A' | b'D' | b'M' | b'R' | b'T') || parts.next().is_some() {
            return Err(DiffError::Incomplete);
        }
        let old_path = if status == b'R' {
            Some(reader.path().await?)
        } else {
            None
        };
        let path = reader.path().await?;
        files.push(FilePatch {
            path,
            old_path,
            patch: Patch::default(),
            binary: false,
            status,
            regular: matches!(new_mode, "100644" | "100755"),
            open_file: None,
            mode_changed: !matches!(status, b'A' | b'D') && old_mode != new_mode,
            old_blob_id,
            new_blob_id,
            unreadable: None,
        });
    }
    // Git can separate the raw listing from its first patch with one extra NUL.
    if reader.input.fill_buf().await?.starts_with(b"\0") {
        reader.input.consume(1);
        reader.position += 1;
    }
    let mut start = reader.position;
    let mut prefix = Vec::with_capacity(HEADER_PREFIX);
    reader.line(&mut prefix).await?;
    for file in &mut files {
        file.patch.range.start = start;
        // A type change is a removal and an addition under a single raw record.
        for _ in 0..if file.status == b'T' { 2 } else { 1 } {
            if !prefix.starts_with(b"diff --git ") {
                return Err(DiffError::Incomplete);
            }
            let mut header = true;
            loop {
                start = reader.position;
                reader.line(&mut prefix).await?;
                // Hunk lines have a prefix and Git's binary encoding contains no spaces.
                if start == length || prefix.starts_with(b"diff --git ") {
                    break;
                }
                if header {
                    header = read_header(file, &prefix)?;
                } else if !file.binary {
                    file.patch.added += usize::from(prefix.starts_with(b"+"));
                    file.patch.removed += usize::from(prefix.starts_with(b"-"));
                }
            }
        }
        file.patch.range.end = start;
    }
    if start != length || files.is_empty() {
        return Err(DiffError::Incomplete);
    }
    for file in &mut files {
        file.patch.selected = Some(selected.clone());
    }
    Ok(files)
}

fn read_header(file: &mut FilePatch, line: &[u8]) -> Result<bool, DiffError> {
    if line.starts_with(b"@@ ") {
        return Ok(false);
    }
    if line == b"GIT binary patch" || line.starts_with(b"Binary files ") {
        file.binary = true;
        return Ok(false);
    }
    // An unstaged change has a zero ID in --raw. --full-index names the actual blob.
    if let Some(ids) = line.strip_prefix(b"index ") {
        let ids = std::str::from_utf8(ids)?
            .split(' ')
            .next()
            .ok_or(DiffError::Incomplete)?;
        let (old, new) = ids.split_once("..").ok_or(DiffError::Incomplete)?;
        file.old_blob_id = file.old_blob_id.take().or(blob(old)?);
        file.new_blob_id = blob(new)?.or(file.new_blob_id.take());
    }
    Ok(true)
}

struct Reader<R> {
    input: R,
    position: usize,
    length: usize,
}

impl<R: AsyncBufRead + Unpin> Reader<R> {
    async fn path(&mut self) -> Result<String, DiffError> {
        let path = self.field().await?;
        if path.is_empty() {
            return Err(DiffError::Incomplete);
        }
        Ok(path)
    }

    // Bound the complete raw catalog independently of the following patch contents.
    async fn field(&mut self) -> Result<String, DiffError> {
        let mut field = Vec::new();
        let remaining = GIT_OUTPUT_MAX_BYTES - self.position;
        let mut bounded = (&mut self.input).take(remaining as u64);
        self.position += bounded.read_until(0, &mut field).await?;
        if field.pop() != Some(0) {
            if self.position == GIT_OUTPUT_MAX_BYTES {
                return Err(GitError::OutputTooLarge {
                    bound: GIT_OUTPUT_MAX_BYTES,
                }
                .into());
            }
            return Err(DiffError::Incomplete);
        }
        String::from_utf8(field).map_err(|error| DiffError::Encoding(error.utf8_error()))
    }

    // Advance over the complete line while retaining only enough to classify it.
    async fn line(&mut self, prefix: &mut Vec<u8>) -> Result<(), DiffError> {
        prefix.clear();
        loop {
            let block = self.input.fill_buf().await?;
            if block.is_empty() {
                return if self.position == self.length {
                    Ok(())
                } else {
                    Err(DiffError::Incomplete)
                };
            }
            let newline = memchr::memchr(b'\n', block);
            let length = newline.unwrap_or(block.len());
            prefix.extend_from_slice(&block[..length.min(HEADER_PREFIX - prefix.len())]);
            let consumed = length + usize::from(newline.is_some());
            self.input.consume(consumed);
            self.position += consumed;
            if newline.is_some() {
                return Ok(());
            }
        }
    }
}
