//! Join Git's NUL-delimited records to the following patch sections by their shared order.
//! Keep byte offsets into the selected stream, even for binary data and very long lines.

use std::ops::Range;

use sha2::{Digest as _, Sha256};
use sidekicks_contracts::release_manifest::Sha256Hex;
use sidekicks_contracts::review_note::ReviewNoteSide;
use sidekicks_contracts::wire::integer::SafeInt;
use tokio::io::{AsyncBufRead, AsyncBufReadExt as _};

use super::layout::{Layout, LayoutIndex, Line, PatchPosition};
use super::{DiffError, FilePatch, blob};
use crate::git::process::{GIT_OUTPUT_MAX_BYTES, GitError, GitSpool, GitStorage};

const SECTION: &[u8] = b"diff --git ";

/// One file's complete patch. A file Git could not read has no selected bytes.
#[derive(Default)]
pub struct Patch {
    selected: Option<GitStorage>,
    /// Identity of the exact byte range addressed by the layout.
    pub(super) digest: Option<Sha256Hex>,
    range: Range<usize>,
    pub(super) index: Option<LayoutIndex>,
    entries: Range<usize>,
    restart: Option<usize>,
    gaps: bool,
    /// Added hunk lines across this file's sections.
    added: usize,
    /// Removed hunk lines across this file's sections.
    removed: usize,
}

impl Patch {
    pub(super) fn from_span(storage: GitStorage, span: Range<usize>) -> Self {
        Self {
            selected: Some(storage),
            range: span,
            ..Self::default()
        }
    }

    pub(super) fn storage(&self) -> Option<&GitStorage> {
        self.selected.as_ref()
    }

    /// Location of this file in its original comparison.
    pub fn span(&self) -> Range<usize> {
        self.range.clone()
    }

    /// Resolve a note or publication coordinate against the checked comparison.
    /// Only the matching block is read. A missing hunk returns no position.
    pub async fn locate(
        &self,
        side: ReviewNoteSide,
        line: SafeInt<1>,
    ) -> Result<Option<PatchPosition>, DiffError> {
        if self.entries.is_empty() {
            return Ok(None);
        }
        let position = self
            .index
            .as_ref()
            .ok_or(DiffError::Incomplete)?
            .locate(self, self.entries.clone(), self.restart, side, line)
            .await?;
        // Whole additions, removals and type replacements have no omitted
        // unchanged lines. In particular the empty side cannot supply a note.
        Ok(position.filter(|position| self.gaps || position.excerpt.is_some()))
    }

    /// Length of this file's complete patch in the selected Git output.
    pub fn len(&self) -> usize {
        self.range.len()
    }

    /// Read one bounded window without loading the rest of the patch. Refuse offsets
    /// outside this file and report any failure reading the selected storage.
    pub async fn page(&self, offset: usize, length: usize) -> Result<Vec<u8>, DiffError> {
        let selected = self.selected.as_ref().ok_or(DiffError::Incomplete)?;
        if offset >= self.len() || length == 0 {
            return Err(DiffError::Incomplete);
        }
        let start = self.range.start + offset;
        let end = start
            + length
                .min(self.range.end - start)
                .min(sidekicks_contracts::jsonrpc::page::PAGE_MAX_BYTES);
        Ok(selected.bytes(start..end).await?)
    }

    /// Added and removed hunk lines in this file, excluding both patch headers.
    pub fn line_counts(&self) -> (usize, usize) {
        (self.added, self.removed)
    }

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

/// Consume the patch stream once, preserving the lookahead across raw record batches.
pub(super) struct Sections {
    input: Box<dyn AsyncBufRead + Send + Unpin>,
    position: usize,
    selected: GitStorage,
    line: Line,
    digest: Sha256,
    layout: Layout,
    file: usize,
}

impl Sections {
    pub(super) fn new(
        input: Box<dyn AsyncBufRead + Send + Unpin>,
        position: usize,
        selected: GitStorage,
        index: GitSpool,
    ) -> Result<Self, DiffError> {
        Ok(Self {
            layout: Layout::new(index, selected.index_budget())?,
            file: 0,
            input,
            position,
            selected,
            line: Line::default(),
            digest: Sha256::new(),
        })
    }

    pub(super) async fn install(&mut self, files: &mut [FilePatch]) -> Result<(), DiffError> {
        for file in files {
            let ordinal = self.file;
            self.file += 1;
            if file.is_unreadable() {
                continue;
            }
            if self.line.prefix().is_empty() {
                self.advance(None).await?;
            }
            file.patch.range.start = self.line.start;
            file.patch.entries.start = self.layout.begin_file(ordinal, self.line.start);
            let sections = if file.status == b'T' { 2 } else { 1 };
            let mut lookahead = Sha256::new();
            for section in 0..sections {
                if section != 0 {
                    file.patch.restart = Some(self.layout.position());
                }
                if !self.line.prefix().starts_with(SECTION) {
                    return Err(DiffError::Incomplete);
                }
                let mut header = true;
                loop {
                    self.advance((section + 1 == sections).then_some(&mut lookahead))
                        .await?;
                    let prefix = self.line.prefix();
                    if self.line.start == self.selected.len() || prefix.starts_with(SECTION) {
                        break;
                    }
                    if header {
                        header = read_header(file, prefix)?;
                    }
                    if header || file.binary {
                        continue;
                    }
                    if prefix.starts_with(b"@@ ") {
                        self.layout.header(prefix).await?;
                    } else {
                        file.patch.added += usize::from(prefix.starts_with(b"+"));
                        file.patch.removed += usize::from(prefix.starts_with(b"-"));
                        self.layout.body(&mut self.line, self.position).await?;
                    }
                }
                self.layout.finish_section().await?;
            }
            // A type change can reveal a binary post-image after an entire
            // text deletion. Its provisional checkpoints have no visible patch.
            if file.binary {
                self.layout.discard(file.patch.entries.start).await?;
            }
            file.patch.entries.end = self.layout.position();
            file.patch.gaps = file.has_context();
            file.patch.range.end = self.line.start;
            let digest = std::mem::replace(&mut self.digest, lookahead).finalize();
            file.patch.digest = Some(
                Sha256Hex::new(base16ct::lower::encode_string(&digest))
                    .expect("a SHA-256 digest in lowercase hex"),
            );
            file.patch.selected = Some(self.selected.clone());
        }
        Ok(())
    }

    pub(super) async fn finish(self) -> Result<LayoutIndex, DiffError> {
        if self.line.start != self.selected.len() {
            return Err(DiffError::Incomplete);
        }
        self.layout.finish().await
    }

    // A newline marker belongs to the preceding content. Read it together with
    // that line so a literal CR before an artificial newline remains content.
    async fn advance(&mut self, lookahead: Option<&mut Sha256>) -> Result<(), DiffError> {
        self.line.reset(self.position);
        if self.position == self.selected.len() {
            return Ok(());
        }
        self.read_line(true, lookahead).await?;
        let marker = self.line.is_body() && self.input.fill_buf().await?.starts_with(b"\\");
        self.line.finish(marker);
        if marker {
            self.read_line(false, None).await?;
        }
        Ok(())
    }

    async fn read_line(
        &mut self,
        retain: bool,
        mut lookahead: Option<&mut Sha256>,
    ) -> Result<(), DiffError> {
        loop {
            let block = self.input.fill_buf().await?;
            if block.is_empty() {
                return Err(DiffError::Incomplete);
            }
            let newline = memchr::memchr(b'\n', block);
            let length = newline.unwrap_or(block.len());
            if retain {
                self.line.push(&block[..length], &mut self.layout).await?;
            }
            let consumed = length + usize::from(newline.is_some());
            // Only the header beyond the final section belongs to the next file.
            // Wait for its prefix if a buffer split it, then hash the saved bytes too.
            let prefix = self.line.prefix();
            if let Some(next) = lookahead.as_deref_mut() {
                if prefix.len() >= SECTION.len() || newline.is_some() {
                    let digest = if prefix.starts_with(SECTION) {
                        next
                    } else {
                        &mut self.digest
                    };
                    let prior = self.position - self.line.start;
                    if prior != 0 && prior < SECTION.len() {
                        digest.update(&prefix[..prior]);
                    }
                    digest.update(&block[..consumed]);
                }
            } else {
                self.digest.update(&block[..consumed]);
            }
            self.input.consume(consumed);
            self.position += consumed;
            if newline.is_some() {
                return Ok(());
            }
        }
    }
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
