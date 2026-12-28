//! Two cursors over one completed Git stream join raw records and sections in order.
//! Subscription indexes use the same charged anonymous storage as the original bytes.

use std::io;
use std::marker::PhantomData;
use std::ops::Range;
use std::path::Path;

use serde::{Deserialize, Serialize, de::DeserializeOwned};
use sidekicks_contracts::free_form_string::FILE_PATH_MAX_LEN;
use sidekicks_contracts::git::local::DiffFile;
use sidekicks_contracts::git::local::pages::DiffBand;
use sidekicks_contracts::git::local::summary::GitDiffSummaryResponse;
use sidekicks_contracts::jsonrpc::page::{PAGE_MAX_BYTES, count_entries_fitting_one_frame};
use sidekicks_contracts::place::Place;
use sidekicks_contracts::repo::git_reads::ReviewFileOffer;
use sidekicks_std::utf8_stream::Utf8Check;
use tokio::io::{AsyncBufRead, AsyncBufReadExt as _, AsyncWriteExt as _};

use super::capture::Sections;
use super::working::Unreadable;
use super::{DiffError, FilePatch, OPTIONS, Patch, Summary, blob};
use crate::git::process::{
    GIT_OUTPUT_MAX_BYTES, GitCall, GitError, GitRunner, GitSpool, GitStorage, background_read,
};

pub use super::layout::LayoutIndex;

pub(super) const BATCH_SIZE: usize = 256;
const PATH_BYTES: usize = 4 * FILE_PATH_MAX_LEN;
const INDEX_BYTES: usize = 3 * size_of::<u64>();
// Every record holds its JSON offset and two words for its patch. A continued
// subject ends the page. Its marker is outside any charged file's address space.
const CONTINUATION: u64 = u64::MAX;

type Input = Box<dyn AsyncBufRead + Send + Unpin>;

pub(super) struct Fields {
    input: Input,
    position: usize,
}

/// A cursor yielding complete file changes without retaining previous batches.
pub struct FileStream {
    raw: Fields,
    end: usize,
    selected_bytes: usize,
    sections: Sections,
    ended: bool,
    // Only a working comparison with unreadable files needs three extra lookahead records.
    unreadable: Option<Box<Unreadable>>,
}

/// Only the selected comparison keeps the checkout offer. Metadata carries eligibility alone.
#[derive(Serialize, Deserialize)]
pub struct SelectedFile {
    /// Relative path and immutable file facts.
    pub file: DiffFile,
    /// The original verified target, before checking whether a reviewed tip moved.
    pub offer: Option<ReviewFileOffer>,
}

/// Count the exact files admitted to the selection, including binary and unreadable entries.
pub struct FileWriter {
    rows: CatalogWriter<SelectedFile>,
    summary: Summary,
}

impl FileWriter {
    /// Start a comparison under the shared scratch budget. Propagate scratch failures.
    pub async fn new(git: &GitRunner) -> Result<Self, DiffError> {
        Ok(Self {
            rows: CatalogWriter::new(git).await?,
            summary: Summary::new(false),
        })
    }

    /// Keep the editor offer and original patch together. Reject overflow and storage failures.
    pub async fn push(
        &mut self,
        (entry, patch): (SelectedFile, Option<Patch>),
    ) -> Result<(), DiffError> {
        let (added, deleted) = patch.as_ref().map_or((0, 0), Patch::line_counts);
        self.summary
            .add(entry.file.path().as_str(), added as u64, deleted as u64)?;
        self.rows
            .push(
                &entry,
                patch
                    .as_ref()
                    .map_or(CatalogLink::Complete, CatalogLink::Patch),
            )
            .await
    }

    /// Seal the catalog and its checked totals. Propagate flush and count failures.
    pub async fn finish(
        self,
    ) -> Result<(Catalog<SelectedFile>, GitDiffSummaryResponse), DiffError> {
        Ok((self.rows.finish().await?, self.summary.finish()?))
    }
}

/// Each file owns a half-open span in the immutable band directory. Empty spans
/// keep non-text files addressable without making a search over other files' hunks.
pub struct BandCatalog {
    /// All layout summaries in global order.
    pub bands: Catalog<DiffBand>,
    offsets: GitStorage,
}

impl BandCatalog {
    pub(super) fn new(bands: Catalog<DiffBand>, offsets: GitStorage) -> Self {
        Self { bands, offsets }
    }

    /// Resolve a selected file page in one read. Reject missing or unordered boundaries.
    pub async fn spans(&self, start: usize, count: usize) -> Result<Vec<Range<usize>>, DiffError> {
        let width = size_of::<u64>();
        let end = start
            .checked_add(count)
            .and_then(|end| end.checked_add(1))
            .filter(|end| *end <= self.offsets.len() / width)
            .ok_or(DiffError::Incomplete)?;
        let bytes = self.offsets.bytes(start * width..end * width).await?;
        let mut first = index_word(&bytes)?;
        bytes[width..]
            .chunks_exact(width)
            .map(|bytes| {
                let last = index_word(bytes)?;
                if last < first || last > self.bands.count() {
                    return Err(DiffError::Incomplete);
                }
                let range = first..last;
                first = last;
                Ok(range)
            })
            .collect()
    }
}

/// Build a typed catalog in submission order. One pair of disk cursors indexes all rows.
pub struct CatalogWriter<T> {
    offsets: GitSpool,
    rows: GitSpool,
    position: usize,
    count: usize,
    source: Option<GitStorage>,
    entry: PhantomData<T>,
}

/// The bytes associated with one catalog entry.
pub enum CatalogLink<'a> {
    /// The full entry fits in this row.
    Complete,
    /// End this page at a prefix with its own continuation.
    Continued,
    /// Reopen this patch from the original comparison.
    Patch(&'a Patch),
}

/// The immutable rows and their optional patch spans in the original comparison.
pub struct Catalog<T> {
    offsets: GitStorage,
    rows: GitStorage,
    count: usize,
    source: Option<GitStorage>,
    entry: PhantomData<T>,
}

/// Read the exact Git comparison. Propagate subprocess, storage and malformed record errors.
pub async fn stream_patches(
    git: &GitRunner,
    place: Option<&Place>,
    folder: &Path,
    from: &str,
    to: &str,
) -> Result<FileStream, DiffError> {
    let mut arguments = background_read(folder, OPTIONS);
    arguments.extend([from, to, "--"].map(std::ffi::OsString::from));
    stream(git.spool(place, GitCall::read(arguments)).await?).await
}

/// Locate the raw separator without keeping a path list or reading the patches twice.
pub(in crate::git) async fn stream(spool: GitSpool) -> Result<FileStream, DiffError> {
    let (selected, index) = spool.indexed().await?;
    let mut scan = Fields::new(selected.clone());
    while scan.input.fill_buf().await?.starts_with(b":") {
        scan.raw().await?;
    }
    let end = scan.position;
    if scan.input.fill_buf().await?.starts_with(b"\0") {
        scan.input.consume(1);
        scan.position += 1;
    }
    if end == 0 && selected.len() != 0 {
        return Err(DiffError::Incomplete);
    }
    let raw = Fields::new(selected.clone());
    Ok(FileStream {
        raw,
        end,
        selected_bytes: selected.len(),
        sections: Sections::new(scan.input, scan.position, selected, index)?,
        ended: false,
        unreadable: None,
    })
}

impl Fields {
    pub(super) fn new(storage: GitStorage) -> Self {
        Self {
            input: Box::new(storage.reader()),
            position: 0,
        }
    }

    pub(super) async fn at_end(&mut self) -> io::Result<bool> {
        Ok(self.input.fill_buf().await?.is_empty())
    }

    pub(super) async fn field(&mut self) -> Result<String, DiffError> {
        let (field, span) = self.prefix(PATH_BYTES).await?;
        if span.len() != field.len() {
            return Err(DiffError::Incomplete);
        }
        Ok(field)
    }

    // Validate every byte, including those that will be read later by offset.
    pub(super) async fn prefix(
        &mut self,
        limit: usize,
    ) -> Result<(String, Range<usize>), DiffError> {
        let mut bytes = Vec::new();
        let span = self
            .visit(|block| {
                bytes.extend_from_slice(&block[..block.len().min(limit - bytes.len())]);
            })
            .await?;
        if let Err(split) = std::str::from_utf8(&bytes) {
            bytes.truncate(split.valid_up_to());
        }
        let text =
            String::from_utf8(bytes).map_err(|error| DiffError::Encoding(error.utf8_error()))?;
        Ok((text, span))
    }

    pub(super) async fn visit(
        &mut self,
        mut consume: impl FnMut(&[u8]),
    ) -> Result<Range<usize>, DiffError> {
        let start = self.position;
        let mut check = Utf8Check::default();
        loop {
            let block = self.input.fill_buf().await?;
            if block.is_empty() {
                return Err(DiffError::Incomplete);
            }
            let end = memchr::memchr(0, block);
            let length = end.unwrap_or(block.len());
            check.feed(&block[..length]);
            consume(&block[..length]);
            let consumed = length + usize::from(end.is_some());
            self.input.consume(consumed);
            self.position += consumed;
            if end.is_some() {
                break;
            }
        }
        if !check.is_utf8() {
            return Err(DiffError::Incomplete);
        }
        Ok(start..self.position - 1)
    }

    async fn path(&mut self) -> Result<String, DiffError> {
        let path = self.field().await?;
        if path.is_empty() {
            return Err(DiffError::Incomplete);
        }
        Ok(path)
    }

    async fn raw(&mut self) -> Result<FilePatch, DiffError> {
        let header = self.field().await?;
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
            Some(self.path().await?)
        } else {
            None
        };
        Ok(FilePatch {
            path: self.path().await?,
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
        })
    }
}

impl FileStream {
    pub(super) fn is_empty(&self) -> bool {
        self.selected_bytes == 0
    }

    pub(super) fn with_unreadable(mut self, unreadable: Unreadable) -> Self {
        if unreadable.bytes != 0 {
            self.selected_bytes += unreadable.bytes;
            self.unreadable = Some(Box::new(unreadable));
        }
        self
    }

    /// Read one bounded group, or an empty group at end. A mismatch or storage error fails
    /// the selection, even if earlier batches succeeded.
    pub async fn next_batch(&mut self) -> Result<Vec<FilePatch>, DiffError> {
        let mut files = Vec::new();
        if self
            .unreadable
            .as_ref()
            .is_none_or(|extra| extra.pending.is_empty())
        {
            while self.raw.position < self.end && files.len() < BATCH_SIZE {
                files.push(self.raw.raw().await?);
            }
        }
        if let Some(extra) = &mut self.unreadable {
            extra.merge(&mut files).await?;
        }
        // Assign file ordinals only after interleaving unreadable entries. The
        // readable subset remains in the original order of Git's patch stream.
        self.sections.install(&mut files).await?;
        self.ended = files.is_empty();
        Ok(files)
    }

    /// Seal the shared layout after the final batch. Fail on an incomplete read,
    /// a mismatch between raw paths and patch sections or a scratch failure.
    pub async fn finish(self) -> Result<LayoutIndex, DiffError> {
        if !self.ended {
            return Err(DiffError::Incomplete);
        }
        self.sections.finish().await
    }

    /// Resolve only the text changes requested by notes. A malformed selection fails the batch.
    pub async fn noted_files(
        self,
        includes: impl Fn(&str) -> bool,
    ) -> Result<Vec<FilePatch>, DiffError> {
        self.select(|file| {
            !file.binary && !file.is_unreadable() && !file.patch.is_empty() && includes(&file.path)
        })
        .await
    }

    async fn select(self, keep: impl Fn(&FilePatch) -> bool) -> Result<Vec<FilePatch>, DiffError> {
        let mut stream = self;
        let mut files: Vec<FilePatch> = Vec::new();
        loop {
            let batch = stream.next_batch().await?;
            if batch.is_empty() {
                let index = stream.finish().await?;
                for file in &mut files {
                    file.patch.index = Some(index.clone());
                }
                return Ok(files);
            }
            files.extend(batch.into_iter().filter(&keep));
        }
    }

    /// Collect for an operation which needs every patch. Fail on a malformed selection.
    pub(super) async fn collect(self) -> Result<Vec<FilePatch>, DiffError> {
        if self.selected_bytes > GIT_OUTPUT_MAX_BYTES {
            return Err(GitError::OutputTooLarge {
                bound: GIT_OUTPUT_MAX_BYTES,
            }
            .into());
        }
        self.select(|_| true).await
    }
}

impl<T: Serialize> CatalogWriter<T> {
    /// Store catalog rows and offsets under the same budget as the selection.
    pub async fn new(git: &GitRunner) -> Result<Self, DiffError> {
        Ok(Self {
            offsets: GitSpool::selection(git).await?,
            rows: GitSpool::selection(git).await?,
            position: 0,
            count: 0,
            source: None,
            entry: PhantomData,
        })
    }

    /// Index one row and any bytes from this comparison. Serialization and disk errors propagate.
    pub async fn push(&mut self, value: &T, link: CatalogLink<'_>) -> Result<(), DiffError> {
        let bytes = serde_json::to_vec(value).map_err(io::Error::other)?;
        if bytes.len() > PAGE_MAX_BYTES - 2 {
            return Err(DiffError::Incomplete);
        }
        let (start, end) = match link {
            CatalogLink::Complete => (0, 0),
            CatalogLink::Continued => (CONTINUATION, 0),
            CatalogLink::Patch(patch) => {
                let storage = patch.storage().ok_or(DiffError::Incomplete)?;
                if !self
                    .source
                    .get_or_insert_with(|| storage.clone())
                    .same_file(storage)
                {
                    return Err(DiffError::Incomplete);
                }
                let span = patch.span();
                (span.start as u64, span.end as u64)
            }
        };
        for position in [self.position as u64, start, end] {
            self.offsets.write_u64(position).await?;
        }
        self.rows.write_all(&bytes).await?;
        self.position += bytes.len();
        self.count += 1;
        Ok(())
    }

    /// Number of complete rows written so far.
    pub(super) fn count(&self) -> usize {
        self.count
    }

    /// Finish the last record. A failed flush leaves no usable catalog.
    pub async fn finish(mut self) -> Result<Catalog<T>, DiffError> {
        self.offsets.write_u64(self.position as u64).await?;
        Ok(Catalog {
            offsets: self.offsets.finish().await?,
            rows: self.rows.finish().await?,
            source: self.source,
            count: self.count,
            entry: PhantomData,
        })
    }
}

impl<T: DeserializeOwned> Catalog<T> {
    /// Exact number of indexed rows.
    pub fn count(&self) -> usize {
        self.count
    }

    /// Read a bounded group in original order. Only the exact end yields an empty group.
    /// Propagate invalid indexes, decoding and disk errors.
    pub async fn page(&self, start: usize) -> Result<Vec<T>, DiffError> {
        self.read(start, BATCH_SIZE).await
    }

    /// Seek to a bounded range without reading past the requested window.
    /// Reject empty and over-budget requests and propagate storage failures.
    pub async fn window(&self, start: usize, count: usize) -> Result<Vec<T>, DiffError> {
        if !(1..=BATCH_SIZE).contains(&count) {
            return Err(DiffError::Incomplete);
        }
        self.read(start, count).await
    }

    /// Read one catalog record. Out-of-bounds indexes and disk errors propagate.
    pub async fn entry(&self, index: usize) -> Result<T, DiffError> {
        self.read(index, 1)
            .await?
            .pop()
            .ok_or(DiffError::Incomplete)
    }

    async fn read(&self, start: usize, count: usize) -> Result<Vec<T>, DiffError> {
        if start > self.count {
            return Err(DiffError::Incomplete);
        }
        if start == self.count {
            return Ok(Vec::new());
        }
        let end = (start + count).min(self.count);
        let bytes = self
            .offsets
            .bytes(start * INDEX_BYTES..end * INDEX_BYTES + 8)
            .await?;
        let first = index_word(&bytes)?;
        let mut ranges = Vec::new();
        let mut previous = 0;
        for entry in bytes[8..].as_chunks::<INDEX_BYTES>().0 {
            let end = index_word(&entry[16..])?
                .checked_sub(first)
                .ok_or(DiffError::Incomplete)?;
            if end <= previous || end - previous > PAGE_MAX_BYTES - 2 {
                return Err(DiffError::Incomplete);
            }
            ranges.push(previous..end);
            if entry.starts_with(&CONTINUATION.to_be_bytes()) {
                break;
            }
            previous = end;
        }
        let count =
            count_entries_fitting_one_frame(&ranges, count, PAGE_MAX_BYTES, |row| Ok(row.len()))
                .map_err(io::Error::other)?;
        ranges.truncate(count);
        let length = ranges.last().ok_or(DiffError::Incomplete)?.end;
        let rows = self.rows.bytes(first..first + length).await?;
        ranges
            .into_iter()
            .map(|range| {
                serde_json::from_slice(&rows[range])
                    .map_err(|error| DiffError::Read(io::Error::other(error)))
            })
            .collect()
    }

    /// Reopen exactly the indexed patch. Refuse missing patches and out-of-range files.
    pub async fn patch(&self, file: usize) -> Result<Patch, DiffError> {
        let storage = self.source.as_ref().ok_or(DiffError::Incomplete)?;
        if file >= self.count {
            return Err(DiffError::Incomplete);
        }
        let start = file * INDEX_BYTES + 8;
        let bytes = self.offsets.bytes(start..start + 16).await?;
        let span = index_word(&bytes)?..index_word(&bytes[8..])?;
        if span.is_empty() || span.end > storage.len() {
            return Err(DiffError::Incomplete);
        }
        Ok(Patch::from_span(storage.clone(), span))
    }
}

/// Read one big-endian index value. Reject a short word or a value too large for this host.
pub(super) fn index_word(bytes: &[u8]) -> Result<usize, DiffError> {
    let word = bytes.first_chunk().ok_or(DiffError::Incomplete)?;
    usize::try_from(u64::from_be_bytes(*word)).map_err(|error| {
        tracing::debug!(
            error = &error as &(dyn std::error::Error + 'static),
            "a diff index value exceeds the host's address range"
        );
        DiffError::Incomplete
    })
}
