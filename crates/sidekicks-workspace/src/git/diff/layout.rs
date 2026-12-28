//! Sparse checkpoints shared by Review, held notes and GitLab publication.
//! Ordinary change groups fit together in a single byte window. A replacement
//! longer than a window keeps separate sequential slices of each side so its
//! lines can still be paired by number without holding the other side in memory.

use std::ops::Range;
use std::sync::{Arc, LazyLock};

use regex::bytes::Regex;
use sidekicks_contracts::git::local::pages::{DIFF_BAND_BLOCKS, DiffBlock};
use sidekicks_contracts::repo::git_reads::PROJECT_FILE_GAP_PIECE_BYTES as PIECE;
use sidekicks_contracts::review_note::ReviewNoteSide;
use sidekicks_contracts::wire::integer::SafeInt;
use tokio::io::AsyncWriteExt as _;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use super::catalog::index_word;
use super::document::{Snapshots, note_excerpt};
use super::{DiffError, Patch};
use crate::git::process::{GitSpool, GitStorage};

mod bands;

const BLOCK: usize = PIECE * 4;
// Enough for two full SHA-256 object IDs, a mode and Git's header punctuation.
const HEADER: usize = 160;

// Keep one full literal across a cut, including Unicode case variants.
const OVERLAP: usize = 4 * "automatically generated file".len();
const MARKER_WINDOW: usize = OVERLAP + PIECE + 4;
static GENERATED: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)@generated\b|automatically generated file")
        .expect("the generated file marker expression is valid")
});
static CODE_GENERATED: LazyLock<Regex> =
    LazyLock::new(|| Regex::new("(?i)code generated ").expect("valid generated code opener"));
static DO_NOT_EDIT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new("(?i)do not edit").expect("valid generated code ending"));

#[derive(Default)]
struct Marker {
    window: Vec<u8>,
    opened: bool,
    found: bool,
}

impl Marker {
    fn reset(&mut self) {
        self.window.clear();
        self.opened = false;
        self.found = false;
    }

    fn scan(&mut self, block: &Block, bytes: &[u8], last: bool) -> bool {
        if block.count.new == 0 || block.start.new > 4 {
            return false;
        }
        if self.found {
            return true;
        }
        self.window.extend_from_slice(bytes);
        // An artificial end cannot establish the word boundary of @generated.
        if GENERATED
            .find(&self.window)
            .is_some_and(|m| last || m.end() < self.window.len())
        {
            self.found = true;
            return true;
        }
        // The two parts of "code generated .*do not edit" may be arbitrarily
        // far apart. Carry just the opener state and the suffix after it. Like
        // the Unicode dot in the expression, stop at malformed UTF-8.
        let mut keep = self.window.len();
        for chunk in self.window.utf8_chunks() {
            let text = chunk.valid().as_bytes();
            let body = if self.opened {
                Some(text)
            } else {
                CODE_GENERATED.find(text).map(|m| &text[m.end()..])
            };
            if let Some(body) = body {
                if DO_NOT_EDIT.is_match(body) {
                    self.found = true;
                    return true;
                }
                self.opened = true;
                keep = body.len();
            }
            if !chunk.invalid().is_empty() {
                self.opened = false;
                keep = self.window.len();
            }
        }
        let mut cut = self.window.len() - keep.min(OVERLAP);
        while self.window.get(cut).is_some_and(|byte| byte & 0xc0 == 0x80) {
            cut += 1;
        }
        self.window.drain(..cut);
        false
    }
}

/// Cursors immediately before a selected line, including the other side of a change.
pub struct PatchPosition {
    /// One-based cursor in the original.
    pub old: usize,
    /// One-based cursor in the post-image.
    pub new: usize,
    /// None for unchanged context.
    pub change: Option<ReviewNoteSide>,
    /// A bounded quote, or None when the checked gap source must supply it.
    pub excerpt: Option<String>,
}

// Ten counts or addresses, then three flags. Fixed-width entries allow a direct
// seek by global ordinal and a binary search by line within a patch section.
const WIDTH: usize = 11 * size_of::<u64>();

/// The sealed checkpoint table shared by the comparison and note readers.
#[derive(Clone)]
pub struct LayoutIndex {
    disk: GitStorage,
}

pub(super) struct Layout {
    output: GitSpool,
    written: usize,
    file: usize,
    base: usize,
    mixed: Option<Block>,
    removed: Option<Block>,
    added: Option<Block>,
    spilling: bool,
    inserting: bool,
    hunk: Option<Hunk>,
    end: Option<Cursors>,
    _charge: Option<OwnedSemaphorePermit>,
}

struct Hunk {
    cursor: Cursors,
    end: Cursors,
    first: bool,
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
struct Cursors {
    old: usize,
    new: usize,
}

#[derive(Clone, Copy)]
struct Block {
    file: usize,
    start: Cursors,
    count: Cursors,
    offset: usize,
    length: usize,
    lines: usize,
    split: usize,
    hunk: bool,
    generated: bool,
    unterminated: bool,
    column: Option<usize>,
}

pub(super) struct Line {
    pub(super) start: usize,
    prefix: Vec<u8>,
    tail: Vec<u8>,
    marker: Marker,
    offset: usize,
    column: usize,
    unterminated: bool,
}

impl Default for Line {
    fn default() -> Self {
        Self {
            start: 0,
            prefix: Vec::with_capacity(HEADER),
            tail: Vec::with_capacity(PIECE + 4),
            marker: Marker {
                window: Vec::with_capacity(MARKER_WINDOW),
                ..Marker::default()
            },
            offset: 0,
            column: 0,
            unterminated: false,
        }
    }
}

impl Line {
    pub(super) fn reset(&mut self, start: usize) {
        self.start = start;
        self.prefix.clear();
        self.tail.clear();
        self.marker.reset();
        self.offset = 0;
        self.column = 0;
        self.unterminated = false;
    }

    pub(super) fn prefix(&self) -> &[u8] {
        &self.prefix
    }

    // With diff.suppressBlankEmpty, a context line may have no prefix.
    pub(super) fn is_body(&self) -> bool {
        matches!(self.prefix.first(), None | Some(b' ' | b'-' | b'+'))
    }

    // Preserve four bytes of lookahead for a split scalar and a possible CR.
    // A long line's completed pieces go straight to the shared block table.
    pub(super) async fn push(
        &mut self,
        mut bytes: &[u8],
        layout: &mut Layout,
    ) -> Result<(), DiffError> {
        let first = self.prefix.is_empty();
        self.prefix
            .extend_from_slice(&bytes[..bytes.len().min(HEADER - self.prefix.len())]);
        if layout.hunk.is_none() || !self.is_body() || bytes.is_empty() {
            return Ok(());
        }
        if first {
            bytes = &bytes[1..];
        }
        while !bytes.is_empty() {
            let take = bytes.len().min(PIECE + 4 - self.tail.len());
            self.tail.extend_from_slice(&bytes[..take]);
            bytes = &bytes[take..];
            if self.tail.len() == PIECE + 4 {
                layout.piece(self, false).await?;
            }
        }
        Ok(())
    }

    pub(super) fn finish(&mut self, unterminated: bool) {
        self.unterminated = unterminated;
        if !unterminated && self.tail.last() == Some(&b'\r') {
            self.tail.pop();
        }
    }

    fn width(&self) -> usize {
        let mut length = self.tail.len().min(PIECE);
        while length < PIECE + 3
            && self
                .tail
                .get(length)
                .is_some_and(|byte| byte & 0xc0 == 0x80)
        {
            length += 1;
        }
        length
    }
}

impl Cursors {
    fn side(self, side: ReviewNoteSide) -> usize {
        match side {
            ReviewNoteSide::Removed => self.old,
            ReviewNoteSide::Added => self.new,
        }
    }

    fn advance(&mut self, count: Self) {
        self.old += count.old;
        self.new += count.new;
    }

    fn step(prefix: Option<&u8>) -> Result<Self, DiffError> {
        Ok(match prefix {
            Some(b'+') => Self { old: 0, new: 1 },
            Some(b'-') => Self { old: 1, new: 0 },
            Some(b' ') | None => Self { old: 1, new: 1 },
            _ => return Err(DiffError::Incomplete),
        })
    }

    fn position(self, count: Self, body: &[u8]) -> PatchPosition {
        PatchPosition {
            old: self.old,
            new: self.new,
            change: if count.old == 0 {
                Some(ReviewNoteSide::Added)
            } else if count.new == 0 {
                Some(ReviewNoteSide::Removed)
            } else {
                None
            },
            excerpt: Some(note_excerpt(&String::from_utf8_lossy(body))),
        }
    }
}

impl Layout {
    pub(super) fn new(output: GitSpool, budget: &Arc<Semaphore>) -> Result<Self, DiffError> {
        let mut charge = None;
        // The only live index state is one incomplete line window and a
        // bounded run. Each completed block is charged as anonymous disk data.
        Snapshots::reserve_index(
            budget,
            &mut charge,
            size_of::<Self>() + HEADER + 2 * (PIECE + 4) + MARKER_WINDOW,
        )?;
        Ok(Self {
            output,
            written: 0,
            file: 0,
            base: 0,
            mixed: None,
            removed: None,
            added: None,
            spilling: false,
            inserting: false,
            hunk: None,
            end: None,
            _charge: charge,
        })
    }

    pub(super) fn begin_file(&mut self, file: usize, base: usize) -> usize {
        self.file = file;
        self.base = base;
        self.written
    }

    pub(super) fn position(&self) -> usize {
        self.written
    }

    pub(super) async fn discard(&mut self, start: usize) -> Result<(), DiffError> {
        if start != self.written {
            self.output.rewind(start * WIDTH).await?;
            self.written = start;
        }
        Ok(())
    }

    pub(super) async fn finish(self) -> Result<LayoutIndex, DiffError> {
        Ok(LayoutIndex {
            disk: self.output.finish().await?,
        })
    }

    pub(super) async fn header(&mut self, header: &[u8]) -> Result<(), DiffError> {
        self.flush_hunk().await?;
        let mut words = header.split(|byte| *byte == b' ').skip(1);
        let mut range = |prefix| {
            let part = words
                .next()
                .and_then(|field| field.strip_prefix(&[prefix]))
                .ok_or(DiffError::Incomplete)?;
            let text = std::str::from_utf8(part)?;
            let (start, count) = text.split_once(',').unwrap_or((text, "1"));
            let integer = |value: &str| {
                value.parse::<u32>().map(|v| v as usize).map_err(|error| {
                    tracing::debug!(
                        error = &error as &(dyn std::error::Error + 'static),
                        "invalid line number or count in a Git hunk header"
                    );
                    DiffError::Incomplete
                })
            };
            let count = integer(count)?;
            // In an empty range the header names the line before the cursor.
            let start = integer(start)?
                .checked_add(usize::from(count == 0))
                .filter(|n| *n > 0)
                .ok_or(DiffError::Incomplete)?;
            let end = start.checked_add(count).ok_or(DiffError::Incomplete)?;
            Ok::<_, DiffError>((start, end))
        };
        let (old, old_end) = range(b'-')?;
        let (new, new_end) = range(b'+')?;
        let cursor = Cursors { old, new };
        let end = Cursors {
            old: old_end,
            new: new_end,
        };
        if cursor == end
            || words.next() != Some(b"@@".as_slice())
            || self
                .end
                .is_some_and(|last| old < last.old || new < last.new)
        {
            return Err(DiffError::Incomplete);
        }
        self.hunk = Some(Hunk {
            cursor,
            end,
            first: true,
        });
        Ok(())
    }

    fn block(&self, line: &Line, length: usize) -> Result<Block, DiffError> {
        let hunk = self.hunk.as_ref().ok_or(DiffError::Incomplete)?;
        let count = Cursors::step(line.prefix.first())?;
        Ok(Block {
            file: self.file,
            start: hunk.cursor,
            count,
            offset: line.start - self.base,
            length,
            lines: 1,
            split: 1,
            hunk: hunk.first && line.offset == 0,
            generated: false,
            unterminated: line.unterminated,
            column: None,
        })
    }

    // Pieces share one logical cursor. Commit that cursor only once the marker
    // following the physical newline has been read and the last piece is known.
    async fn piece(&mut self, line: &mut Line, final_window: bool) -> Result<(), DiffError> {
        let length = line.width();
        let mut block = self.block(line, length)?;
        if line.offset == 0 {
            self.boundary(block.count).await?;
            self.spill().await?;
            self.spilling = block.count.old != block.count.new;
        }
        block.offset += 1 + line.offset;
        block.column = Some(line.column);
        let last = final_window && length == line.tail.len();
        block.unterminated &= last;
        block.generated = line.marker.scan(&block, &line.tail[..length], last);
        self.write(block).await?;
        line.column += String::from_utf8_lossy(&line.tail[..length])
            .encode_utf16()
            .count();
        line.offset += length;
        line.tail.drain(..length);
        Ok(())
    }

    pub(super) async fn body(&mut self, line: &mut Line, end: usize) -> Result<(), DiffError> {
        let mut block = self.block(line, end - line.start)?;
        if line.tail.len() > PIECE || line.offset != 0 {
            while !line.tail.is_empty() {
                self.piece(line, true).await?;
            }
        } else {
            block.generated = line.marker.scan(&block, &line.tail, true);
            self.boundary(block.count).await?;
            if block.count.old == block.count.new {
                self.append(block).await?;
            } else {
                let held = self.removed.map_or(0, |part| part.length)
                    + self.added.map_or(0, |part| part.length);
                if held + block.length > BLOCK {
                    self.spill().await?;
                    self.spilling = true;
                }
                let pending = if block.count.old > 0 {
                    &mut self.removed
                } else {
                    &mut self.added
                };
                if let Some(last) = pending {
                    last.extend(&block);
                } else {
                    *pending = Some(block);
                }
            }
        }
        let hunk = self.hunk.as_mut().ok_or(DiffError::Incomplete)?;
        hunk.first = false;
        hunk.cursor.advance(block.count);
        if hunk.cursor.old > hunk.end.old || hunk.cursor.new > hunk.end.new {
            return Err(DiffError::Incomplete);
        }
        Ok(())
    }

    async fn boundary(&mut self, count: Cursors) -> Result<(), DiffError> {
        if count.old == count.new || (count.new == 0 && self.inserting) {
            self.flush_change().await?;
        }
        self.inserting = count.old == 0;
        Ok(())
    }

    async fn write(&mut self, block: Block) -> Result<(), DiffError> {
        let words = block.words();
        self.output.write_all(words.as_flattened()).await?;
        self.written += 1;
        Ok(())
    }

    async fn append(&mut self, block: Block) -> Result<(), DiffError> {
        if let Some(mixed) = self
            .mixed
            .as_mut()
            .filter(|part| part.length + block.length <= BLOCK)
        {
            mixed.extend(&block);
        } else if let Some(previous) = self.mixed.replace(block) {
            self.write(previous).await?;
        }
        Ok(())
    }

    // Never publish a mixed block containing half a replacement. If the group
    // crosses the byte window, its remaining slices must keep their own signs
    // so the reader can pair additions and deletions across band boundaries.
    async fn spill(&mut self) -> Result<(), DiffError> {
        for block in [self.mixed.take(), self.removed.take(), self.added.take()]
            .into_iter()
            .flatten()
        {
            self.write(block).await?;
        }
        Ok(())
    }

    async fn flush_change(&mut self) -> Result<(), DiffError> {
        self.inserting = false;
        if std::mem::take(&mut self.spilling) {
            self.spill().await?;
        } else if let Some(mut block) = self.removed.take() {
            if let Some(inserted) = self.added.take() {
                block.extend(&inserted);
                block.split = block.count.old.max(block.count.new);
            }
            self.append(block).await?;
        } else if let Some(block) = self.added.take() {
            self.append(block).await?;
        }
        Ok(())
    }

    async fn flush_hunk(&mut self) -> Result<(), DiffError> {
        if let Some(hunk) = self.hunk.take() {
            if hunk.cursor != hunk.end {
                return Err(DiffError::Incomplete);
            }
            self.end = Some(hunk.end);
            self.flush_change().await?;
            self.spill().await?;
        }
        Ok(())
    }

    pub(super) async fn finish_section(&mut self) -> Result<(), DiffError> {
        self.flush_hunk().await?;
        self.end = None;
        Ok(())
    }
}

impl LayoutIndex {
    /// Return exactly the requested checkpoints from the selected table.
    /// Reject invalid counts, ranges and incomplete records.
    pub async fn blocks(&self, start: usize, count: usize) -> Result<Vec<DiffBlock>, DiffError> {
        if !(1..=DIFF_BAND_BLOCKS).contains(&count) {
            return Err(DiffError::Incomplete);
        }
        Ok(self
            .read(start, count)
            .await?
            .into_iter()
            .map(Block::wire)
            .collect())
    }

    async fn read(&self, start: usize, count: usize) -> Result<Vec<Block>, DiffError> {
        let end = start
            .checked_add(count)
            .filter(|n| *n <= self.disk.len() / WIDTH)
            .ok_or(DiffError::Incomplete)?;
        self.disk
            .bytes(start * WIDTH..end * WIDTH)
            .await?
            .as_chunks::<WIDTH>()
            .0
            .iter()
            .map(Block::decode)
            .collect()
    }

    async fn block(&self, index: usize) -> Result<Block, DiffError> {
        self.read(index, 1)
            .await?
            .pop()
            .ok_or(DiffError::Incomplete)
    }

    // Each section is monotone on each side, including zero-width changes and
    // repeated piece coordinates. A type transition starts a new section whose
    // cursors can restart at one. Search those two ranges independently.
    pub(super) async fn locate(
        &self,
        patch: &Patch,
        range: Range<usize>,
        restart: Option<usize>,
        side: ReviewNoteSide,
        line: SafeInt<1>,
    ) -> Result<Option<PatchPosition>, DiffError> {
        let Ok(number) = usize::try_from(line.get()) else {
            return Ok(None);
        };
        let split = restart.unwrap_or(range.end);
        let mut gap = Cursors { old: 1, new: 1 };
        for section in [range.start..split, split..range.end] {
            let mut candidate = None;
            let mut low = section.start;
            let mut high = section.end;
            while low < high {
                let mid = low + (high - low) / 2;
                let block = self.block(mid).await?;
                if block.end().side(side) <= number {
                    gap = block.end();
                    low = mid + 1;
                } else {
                    candidate = Some(block);
                    high = mid;
                }
            }
            if let Some(block) = candidate
                && block.start.side(side) <= number
            {
                if block.column.is_some() {
                    let bytes = patch.page(block.offset, PIECE + 1).await?;
                    return Ok(Some(block.start.position(block.count, &bytes)));
                }
                let bytes = patch.page(block.offset, block.length).await?;
                return block.find(&bytes, side, number).map(Some);
            }
        }
        let offset = number - gap.side(side);
        Ok(Some(PatchPosition {
            old: gap.old.checked_add(offset).ok_or(DiffError::Incomplete)?,
            new: gap.new.checked_add(offset).ok_or(DiffError::Incomplete)?,
            change: None,
            excerpt: None,
        }))
    }
}

fn positive(value: usize) -> SafeInt<1> {
    SafeInt::new(value as u64).expect("a positive Git coordinate fits the wire integer")
}

impl Block {
    fn end(self) -> Cursors {
        let mut end = self.start;
        end.advance(self.count);
        end
    }

    fn words(self) -> [[u8; 8]; 11] {
        let flags = usize::from(self.hunk)
            | usize::from(self.generated) << 1
            | usize::from(self.unterminated) << 2;
        [
            self.file,
            self.offset,
            self.length,
            self.start.old,
            self.start.new,
            self.count.old,
            self.count.new,
            self.lines,
            self.split,
            self.column.map_or(0, |value| value + 1),
            flags,
        ]
        .map(|value| (value as u64).to_be_bytes())
    }

    fn decode(bytes: &[u8; WIDTH]) -> Result<Self, DiffError> {
        let mut words = bytes.as_chunks::<8>().0.iter();
        let mut next = || {
            let word = words.next().ok_or(DiffError::Incomplete)?;
            index_word(word)
        };
        let file = next()?;
        let offset = next()?;
        let length = next()?;
        let start = Cursors {
            old: next()?,
            new: next()?,
        };
        let count = Cursors {
            old: next()?,
            new: next()?,
        };
        let lines = next()?;
        let split = next()?;
        let column = next()?.checked_sub(1);
        let flags = next()?;
        Ok(Self {
            file,
            offset,
            length,
            start,
            count,
            lines,
            split,
            column,
            hunk: flags & 1 != 0,
            generated: flags & 2 != 0,
            unterminated: flags & 4 != 0,
        })
    }

    fn extend(&mut self, next: &Self) {
        self.count.advance(next.count);
        self.lines += next.lines;
        self.split += next.split;
        self.length += next.length;
        self.generated |= next.generated;
        self.unterminated = next.unterminated;
    }

    fn wire(self) -> DiffBlock {
        DiffBlock {
            file: SafeInt::from_usize(self.file),
            offset: SafeInt::from_usize(self.offset),
            length: positive(self.length),
            old_start: positive(self.start.old),
            new_start: positive(self.start.new),
            old_lines: SafeInt::from_usize(self.count.old),
            new_lines: SafeInt::from_usize(self.count.new),
            lines: positive(self.lines),
            split: positive(self.split),
            hunk: self.hunk,
            generated: self.generated,
            unterminated: self.unterminated,
            column: self.column.map(SafeInt::from_usize),
        }
    }

    fn find(
        &self,
        bytes: &[u8],
        side: ReviewNoteSide,
        number: usize,
    ) -> Result<PatchPosition, DiffError> {
        let mut cursor = self.start;
        let mut lines = bytes.split(|byte| *byte == b'\n').peekable();
        while let Some(line) = lines.next() {
            if line.starts_with(b"\\") {
                continue;
            }
            let count = Cursors::step(line.first())?;
            if cursor.side(side) == number && count.side(side) > 0 {
                let text = line.get(1..).unwrap_or_default();
                let body = if lines.peek().is_some_and(|line| line.starts_with(b"\\")) {
                    text
                } else {
                    text.strip_suffix(b"\r").unwrap_or(text)
                };
                return Ok(cursor.position(count, body));
            }
            cursor.advance(count);
        }
        Err(DiffError::Incomplete)
    }
}
