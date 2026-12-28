//! A comparison's authenticated selection indexes the lines on the owning disk.
//! Working bytes stay in the project and each reopened block must match. Git
//! streams are sequential, so only those use anonymous scratch files.

use std::fs::File;
use std::io::{self, Read as _, Seek as _, SeekFrom};
use std::num::NonZeroUsize;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use lru::LruCache;
use sha2::{Digest as _, Sha256};
use sidekicks_contracts::artifacts::ingest::ARTIFACT_CHUNK_MAX_BYTES;
use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::repo::git_reads::{
    PROJECT_FILE_GAP_PIECE_BYTES, ProjectFileGapTag, ProjectFileLineRange, ProjectFileReadResponse,
};
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::wire::list::BoundedVec;
use sidekicks_std::keyed_lock::KeyedLock;
use sidekicks_std::mutex_lock::lock;
use sidekicks_std::utf8_stream::Utf8Check;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio::time::Instant;

use crate::git::process::{GIT_OUTPUT_MAX_BYTES, GitStorage, SelectionBlocks};

const BLOCK: usize = PROJECT_FILE_GAP_PIECE_BYTES;
const INDEX_UNIT: usize = 2 * (size_of::<Block>() + size_of::<LongLine>());
const PIECE: u64 = BLOCK as u64;
const IDLE: Duration = Duration::from_secs(60);

pub(super) type Slot = Arc<OnceLock<Snapshot>>;

/// A bounded set of previously verified sources. A checkout or service change
/// issues a different key. A note batch ends on its final line or on expiry.
pub(crate) struct Snapshots {
    pub(super) reads: KeyedLock<ProjectFileGapTag>,
    /// Only immutable chunks still held by live selections can be shared.
    pub(in crate::git) selection_blocks: SelectionBlocks,
    entries: Mutex<LruCache<ProjectFileGapTag, (Instant, Slot)>>,
    expiring: AtomicBool,
    blocks: Arc<Semaphore>,
    disk: Arc<Semaphore>,
}

impl Default for Snapshots {
    fn default() -> Self {
        Self {
            reads: KeyedLock::new(),
            selection_blocks: SelectionBlocks::default(),
            entries: Mutex::new(LruCache::new(
                NonZeroUsize::new(32).expect("positive capacity"),
            )),
            expiring: AtomicBool::new(false),
            // Charge both live and cached reads. Allow one Git output budget
            // for indexes including vector growth and sixteen for scratch data.
            blocks: Arc::new(Semaphore::new(GIT_OUTPUT_MAX_BYTES / INDEX_UNIT)),
            disk: Arc::new(Semaphore::new(Self::STORAGE_BYTES / BLOCK)),
        }
    }
}

impl Snapshots {
    /// Bound the combined anonymous contents of live comparisons and cached blobs.
    pub(in crate::git) const STORAGE_BYTES: usize = 16 * GIT_OUTPUT_MAX_BYTES;

    /// Share only the index allowance with immutable Git storage. A stored
    /// snapshot cannot point back to the cache which owns it.
    pub(in crate::git) fn index_budget(&self) -> Arc<Semaphore> {
        Arc::clone(&self.blocks)
    }

    /// Charge a growing patch index against the same memory as checked source
    /// coordinates. The charge follows that index into the catalog writer.
    pub(in crate::git) fn reserve_index(
        budget: &Arc<Semaphore>,
        held: &mut Option<OwnedSemaphorePermit>,
        bytes: usize,
    ) -> io::Result<()> {
        let units = bytes.div_ceil(INDEX_UNIT);
        let current = held.as_ref().map_or(0, OwnedSemaphorePermit::num_permits);
        if units > current {
            let amount = u32::try_from(units - current)
                .map_err(|error| io::Error::new(io::ErrorKind::StorageFull, error))?;
            let permits = Arc::clone(budget)
                .try_acquire_many_owned(amount)
                .map_err(|error| io::Error::new(io::ErrorKind::StorageFull, error))?;
            reserve(held, permits);
        }
        Ok(())
    }

    /// Reserve scratch blocks before writing through `end`, including partial writes.
    /// Fail without waiting when all remaining space belongs to live reads.
    pub(in crate::git) fn reserve_disk(
        &self,
        storage: &mut Option<OwnedSemaphorePermit>,
        end: usize,
    ) -> io::Result<()> {
        let held = storage
            .as_ref()
            .map_or(0, OwnedSemaphorePermit::num_permits);
        for _ in held..end.div_ceil(BLOCK) {
            reserve(storage, self.room(&self.disk)?);
        }
        Ok(())
    }

    // A read takes its slot exclusively. A failed or cancelled read drops it.
    pub(super) fn take(&self, key: &ProjectFileGapTag) -> Slot {
        lock(&self.entries)
            .pop(key)
            .map_or_default(|(_, slot)| slot)
    }

    pub(super) fn retain(self: &Arc<Self>, key: ProjectFileGapTag, slot: Slot) {
        let now = Instant::now();
        let mut entries = lock(&self.entries);
        entries.put(key, (now, slot));
        if !self.expiring.swap(true, Ordering::Relaxed) {
            let weak = Arc::downgrade(self);
            tokio::spawn(async move {
                let mut next = now + IDLE;
                loop {
                    tokio::time::sleep_until(next).await;
                    let Some(cache) = weak.upgrade() else { return };
                    let mut entries = lock(&cache.entries);
                    while let Some((_, (last, _))) = entries.peek_lru() {
                        next = *last + IDLE;
                        if next > Instant::now() {
                            break;
                        }
                        entries.pop_lru();
                    }
                    if entries.is_empty() {
                        cache.expiring.store(false, Ordering::Relaxed);
                        return;
                    }
                }
            });
        }
    }

    fn room(&self, source: &Arc<Semaphore>) -> io::Result<OwnedSemaphorePermit> {
        loop {
            if let Ok(permit) = Arc::clone(source).try_acquire_owned() {
                return Ok(permit);
            }
            if lock(&self.entries).pop_lru().is_none() {
                return Err(io::ErrorKind::StorageFull.into());
            }
        }
    }
}

pub(super) struct Snapshot {
    pub(super) index: Index,
    pub(super) spool: Option<GitStorage>,
}

struct Block {
    completed: u64,
    digest: [u8; 32],
}

struct LongLine {
    line: u64,
    start: u64,
    length: u64,
}

#[derive(Default)]
pub(super) struct Index {
    blocks: Vec<Block>,
    long_lines: Vec<LongLine>,
    size: u64,
    start: u64,
    last_cr: bool,
    utf8: Utf8Check,
    binary: bool,
    memory: Option<OwnedSemaphorePermit>,
}

fn reserve(held: &mut Option<OwnedSemaphorePermit>, next: OwnedSemaphorePermit) {
    if let Some(existing) = held {
        existing.merge(next);
    } else {
        *held = Some(next);
    }
}

impl Index {
    pub(super) fn push(&mut self, bytes: &[u8], cache: &Snapshots) -> io::Result<()> {
        for chunk in bytes.chunks(BLOCK) {
            self.block(chunk, cache)?;
        }
        Ok(())
    }

    fn block(&mut self, bytes: &[u8], cache: &Snapshots) -> io::Result<()> {
        reserve(&mut self.memory, cache.room(&cache.blocks)?);
        // Only the first newline in a block can finish a line longer than
        // one piece. Index its extent so every piece is a direct seek.
        if let Some(first) = memchr::memchr(b'\n', bytes) {
            let cr = if first == 0 {
                self.last_cr
            } else {
                bytes[first - 1] == b'\r'
            };
            self.end_line(self.size + first as u64 - u64::from(cr));
            let last = memchr::memrchr(b'\n', bytes).expect("at least one newline");
            self.start = self.size + last as u64 + 1;
        }
        self.last_cr = bytes.ends_with(b"\r");
        self.size += bytes.len() as u64;
        self.binary |= bytes.contains(&0);
        self.utf8.feed(bytes);
        let completed = self.completed() + memchr::memchr_iter(b'\n', bytes).count() as u64;
        self.blocks.push(Block {
            completed,
            digest: Sha256::digest(bytes).into(),
        });
        Ok(())
    }

    fn end_line(&mut self, end: u64) {
        let length = end - self.start;
        if length > PIECE {
            self.long_lines.push(LongLine {
                line: self.completed() + 1,
                start: self.start,
                length,
            });
        }
    }

    pub(super) fn finish(mut self) -> Self {
        self.end_line(self.size);
        self
    }

    fn completed(&self) -> u64 {
        self.blocks.last().map_or(0, |block| block.completed)
    }

    // Return only bytes from blocks whose contents still match the verified image.
    fn read(&self, file: &mut File, start: u64, end: u64) -> io::Result<Vec<u8>> {
        if start >= end {
            return Ok(Vec::new());
        }
        let block = BLOCK as u64;
        let base = start / block * block;
        let limit = end.next_multiple_of(block).min(self.size);
        let mut bytes = vec![0; usize::try_from(limit - base).expect("one page fits in memory")];
        file.seek(SeekFrom::Start(base))?;
        file.read_exact(&mut bytes)?;
        let first = usize::try_from(base / block).expect("the index fits in memory");
        for (chunk, entry) in bytes.chunks(BLOCK).zip(&self.blocks[first..]) {
            if Sha256::digest(chunk).as_slice() != entry.digest {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
        }
        bytes.truncate(usize::try_from(end - base).expect("one page fits in memory"));
        bytes.drain(..usize::try_from(start - base).expect("the first block fits"));
        Ok(bytes)
    }

    // The byte immediately after the Nth newline. A final unterminated line
    // ends at EOF. Only the block containing that delimiter has to be read.
    fn boundary(&self, file: &mut File, line: u64) -> io::Result<u64> {
        if line == 0 {
            return Ok(0);
        }
        let at = self.blocks.partition_point(|block| block.completed < line);
        if at == self.blocks.len() {
            return Ok(self.size);
        }
        let previous = if at == 0 {
            0
        } else {
            self.blocks[at - 1].completed
        };
        let base = at as u64 * BLOCK as u64;
        let block = self.read(file, base, (base + BLOCK as u64).min(self.size))?;
        let n = usize::try_from(line - previous - 1).expect("the delimiter is in this block");
        let offset = memchr::memchr_iter(b'\n', &block)
            .nth(n)
            .ok_or(io::ErrorKind::UnexpectedEof)?;
        Ok(base + offset as u64 + 1)
    }

    pub(super) fn page(
        &self,
        file: &mut File,
        path: FilesystemPath,
        range: ProjectFileLineRange,
    ) -> io::Result<ProjectFileReadResponse> {
        let stale = || ProjectFileReadResponse::Stale {};
        if self.binary || !self.utf8.is_utf8() {
            return Ok(ProjectFileReadResponse::Binary {});
        }
        let first = range.from.get();
        let count = range.count.get().cast_unsigned();
        let total = self.completed() + u64::from(self.size > self.start);
        let mut lines = Vec::new();
        let mut next_offset = None;
        let mut line_bytes = None;
        if count > 0 && first <= total {
            let at = self.long_lines.partition_point(|row| row.line < first);
            let next_long = self.long_lines.get(at);
            if let Some(row) = next_long.filter(|row| row.line == first) {
                let start = row.start;
                let length = row.length;
                let offset = range.offset.map_or(0, SafeInt::get);
                if offset >= length || !offset.is_multiple_of(PIECE) || (offset > 0 && count != 1) {
                    return Ok(stale());
                }
                let left = offset.saturating_sub(3);
                let right = (offset + PIECE).min(length);
                let bytes = self.read(file, start + left, start + right)?;
                let boundary = |at: u64| {
                    let mut pos = usize::try_from(at - left).expect("one piece fits");
                    while pos > 0 && bytes.get(pos).is_some_and(|byte| byte & 0xc0 == 0x80) {
                        pos -= 1;
                    }
                    pos
                };
                let piece = &bytes[boundary(offset)..];
                let piece = match std::str::from_utf8(piece) {
                    Ok(text) => text,
                    Err(error) if error.error_len().is_none() => {
                        std::str::from_utf8(&piece[..error.valid_up_to()])
                            .map_err(io::Error::other)?
                    }
                    Err(_) => return Ok(stale()),
                };
                lines.push(piece.to_owned());
                line_bytes = SafeInt::new(length);
                if right < length {
                    next_offset = SafeInt::new(right);
                }
            } else {
                if range.offset.is_some() {
                    return Ok(stale());
                }
                let start = self.boundary(file, first - 1)?;
                let last = (first + count - 1).min(total);
                let end = if let Some(row) = next_long.filter(|row| row.line <= last) {
                    row.start
                } else {
                    self.boundary(file, last)?
                };
                let limit = (start + ARTIFACT_CHUNK_MAX_BYTES as u64).min(end);
                let mut page = self.read(file, start, limit)?;
                if limit < end {
                    let last = memchr::memrchr(b'\n', &page).ok_or(io::ErrorKind::UnexpectedEof)?;
                    page.truncate(last + 1);
                }
                let text = std::str::from_utf8(&page).map_err(io::Error::other)?;
                lines.extend(text.lines().map(str::to_owned));
            }
        } else if range.offset.is_some() {
            return Ok(stale());
        }
        Ok(ProjectFileReadResponse::Lines {
            path,
            lines: BoundedVec::new(lines).ok_or(io::ErrorKind::InvalidData)?,
            first_line: range.from,
            total_lines: SafeInt::new(total).ok_or(io::ErrorKind::InvalidData)?,
            next_offset,
            line_bytes,
        })
    }
}
