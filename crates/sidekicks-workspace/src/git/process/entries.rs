//! Stream listings by entry and blobs by block. A comparison needs exact byte
//! ranges from a single Git read, so it streams to bounded anonymous storage.

use std::collections::HashMap;
use std::fs::File;
use std::io::{self, Read as _, Seek as _, SeekFrom, Write as _};
use std::ops::Range;
use std::pin::Pin;
use std::process::Stdio;
use std::sync::{Arc, Mutex, Weak};
use std::task::{Context, Poll};

use bytes::Bytes;
use futures::future::BoxFuture;
use futures::stream::try_unfold;
use sha2::{Digest as _, Sha256};
use sidekicks_contracts::artifacts::ingest::ARTIFACT_CHUNK_MAX_BYTES;
use sidekicks_contracts::place::Place;
use sidekicks_platforms::wsl::WslStream;
use sidekicks_platforms::{ChildTreeOutputError, read_bounded_to_end};
use sidekicks_std::child_run::{ChildRead, end_failed_tree};
use sidekicks_std::file::bounded_read::read_within_ceiling;
use sidekicks_std::mutex_lock::lock;
use tokio::io::{
    AsyncBufRead, AsyncBufReadExt as _, AsyncRead, AsyncReadExt as _, AsyncWrite,
    AsyncWriteExt as _, BufReader,
};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio_util::io::StreamReader;

use super::{GitCall, GitError, GitRunner, Snapshots, exited_failure};

const GROUP_BYTES: usize = 16 * ARTIFACT_CHUNK_MAX_BYTES;
// One full allowance in groups, with room for partial groups during replacement.
const GROUP_LIMIT: usize = 2 * Snapshots::STORAGE_BYTES / GROUP_BYTES;
const DIRECTORY_LIMIT: usize = Snapshots::STORAGE_BYTES / ARTIFACT_CHUNK_MAX_BYTES + GROUP_LIMIT;

type BlockSlot = Mutex<Option<Block>>;

/// Candidate blocks for Git output and its indexes. No selection, authority or file lives here.
pub(in crate::git) struct SelectionBlocks {
    entries: Mutex<HashMap<[u8; 32], Weak<BlockSlot>>>,
    groups: Arc<Semaphore>,
}

impl Default for SelectionBlocks {
    fn default() -> Self {
        Self {
            entries: Mutex::default(),
            groups: Arc::new(Semaphore::new(GROUP_LIMIT)),
        }
    }
}

impl SelectionBlocks {
    // Only captures of the same candidate wait for its writer. Disk reads and writes
    // never hold the directory lock. A failed writer leaves an empty slot.
    fn candidate(&self, bytes: &[u8]) -> Arc<BlockSlot> {
        let key: [u8; 32] = Sha256::digest(bytes).into();
        let mut entries = lock(&self.entries);
        if let Some(block) = entries.get(&key).and_then(Weak::upgrade) {
            return block;
        }
        if entries.len() >= DIRECTORY_LIMIT {
            entries.retain(|_, block| block.strong_count() > 0);
        }
        let slot = Arc::default();
        if entries.len() < DIRECTORY_LIMIT {
            entries.insert(key, Arc::downgrade(&slot));
        }
        slot
    }
}

// A canceled operation can outlive its waiter. The last worker closes the same
// handle before releasing its storage permits, even after a wall-clock timeout.
struct ChargedFile {
    file: File,
    storage: Option<OwnedSemaphorePermit>,
}

struct Group {
    disk: Mutex<ChargedFile>,
    _handle: OwnedSemaphorePermit,
}

struct Block {
    group: Arc<Group>,
    offset: usize,
    length: usize,
}

impl Block {
    fn read(&self, offset: usize, bytes: &mut [u8]) -> io::Result<()> {
        let mut disk = lock(&self.group.disk);
        disk.file
            .seek(SeekFrom::Start((self.offset + offset) as u64))?;
        disk.file.read_exact(bytes)
    }

    fn matches(&self, bytes: &[u8]) -> io::Result<bool> {
        if bytes.len() != self.length {
            return Ok(false);
        }
        let mut stored = vec![0; bytes.len()];
        self.read(0, &mut stored)?;
        Ok(stored == bytes)
    }
}

struct Span {
    end: usize,
    block: Arc<BlockSlot>,
}

struct Tail {
    group: Arc<Group>,
    used: usize,
    first_span: usize,
}

// A capture refers directly to its own ordered spans, never to a previous capture.
#[derive(Default)]
struct Capture {
    spans: Vec<Span>,
    tail: Option<Tail>,
    index: Option<OwnedSemaphorePermit>,
}

impl Capture {
    fn append(&mut self, cache: &Snapshots, bytes: &[u8], end: usize) -> io::Result<()> {
        Snapshots::reserve_index(
            &cache.index_budget(),
            &mut self.index,
            2 * (self.spans.len() + 1).max(4) * size_of::<Span>(),
        )?;
        let candidate = cache.selection_blocks.candidate(bytes);
        let mut slot = lock(&candidate);
        let block = match slot.as_ref() {
            Some(existing) if existing.matches(bytes)? => Arc::clone(&candidate),
            // A digest collision must neither use nor replace somebody else's data.
            Some(_) => Arc::new(Mutex::new(Some(self.store(cache, bytes)?))),
            None => {
                *slot = Some(self.store(cache, bytes)?);
                Arc::clone(&candidate)
            }
        };
        drop(slot);
        self.spans.push(Span { end, block });
        Ok(())
    }

    fn store(&mut self, cache: &Snapshots, bytes: &[u8]) -> io::Result<Block> {
        if self
            .tail
            .as_ref()
            .is_none_or(|tail| tail.used + bytes.len() > GROUP_BYTES)
        {
            let handle = Arc::clone(&cache.selection_blocks.groups)
                .try_acquire_owned()
                .map_err(|error| io::Error::new(io::ErrorKind::StorageFull, error))?;
            let group = Group {
                disk: Mutex::new(ChargedFile {
                    file: tempfile::tempfile()?,
                    storage: None,
                }),
                _handle: handle,
            };
            self.tail = Some(Tail {
                group: Arc::new(group),
                used: 0,
                first_span: self.spans.len(),
            });
        }
        let tail = self.tail.as_mut().expect("the current block has a group");
        let offset = tail.used;
        let mut disk = lock(&tail.group.disk);
        cache.reserve_disk(&mut disk.storage, offset + bytes.len())?;
        // A reader of a previous span can have moved this handle's cursor.
        disk.file.seek(SeekFrom::Start(offset as u64))?;
        disk.file.write_all(bytes)?;
        tail.used += bytes.len();
        Ok(Block {
            group: Arc::clone(&tail.group),
            offset,
            length: bytes.len(),
        })
    }

    fn rewind(&mut self, length: usize, mut buffer: Vec<u8>) -> io::Result<Vec<u8>> {
        let keep = self.spans.partition_point(|span| span.end <= length);
        let end = self.spans[..keep].last().map_or(0, |span| span.end);
        // Rebuild the cut block at the same alignment as a fresh capture.
        buffer.resize(length - end, 0);
        self.read(end, &mut buffer)?;
        self.spans.truncate(keep);
        // Another capture can still read discarded spans. Never move a group's
        // write cursor back, and drop the handle if none of its spans survive.
        if self
            .tail
            .as_ref()
            .is_some_and(|tail| tail.first_span >= keep)
        {
            self.tail = None;
        }
        Ok(buffer)
    }

    fn read(&self, mut start: usize, mut bytes: &mut [u8]) -> io::Result<()> {
        let first = self.spans.partition_point(|span| span.end <= start);
        for span in &self.spans[first..] {
            if bytes.is_empty() {
                break;
            }
            let slot = lock(&span.block);
            let block = slot.as_ref().ok_or(io::ErrorKind::UnexpectedEof)?;
            let remaining = span.end - start;
            let (part, rest) = bytes.split_at_mut(remaining.min(bytes.len()));
            block.read(block.length - remaining, part)?;
            start += part.len();
            bytes = rest;
        }
        if !bytes.is_empty() {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        Ok(())
    }
}

enum Disk {
    Standalone(ChargedFile),
    Selection(Capture),
}

/// Immutable Git output shared by the file ranges or an indexed blob.
#[derive(Clone)]
pub(in crate::git) struct GitStorage {
    disk: Arc<Mutex<Disk>>,
    index_budget: Arc<Semaphore>,
    length: usize,
}

impl GitStorage {
    /// A patch offset belongs only to the selection that produced it, even with shared blocks.
    pub(in crate::git) fn same_file(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.disk, &other.disk)
    }

    /// Live patch checkpoints and retained context indexes share this allocation.
    pub(in crate::git) fn index_budget(&self) -> &Arc<Semaphore> {
        &self.index_budget
    }

    /// Exact size of this completed selection.
    pub(in crate::git) fn len(&self) -> usize {
        self.length
    }

    /// Run a bounded operation on a standalone file. A stalled worker retains the charge.
    pub(in crate::git) async fn read<T: Send + 'static>(
        &self,
        read: impl FnOnce(&mut File) -> io::Result<T> + Send + 'static,
    ) -> io::Result<T> {
        let disk = Arc::clone(&self.disk);
        read_within_ceiling(&std::env::temp_dir(), move |_| match &mut *lock(&disk) {
            Disk::Standalone(disk) => read(&mut disk.file),
            Disk::Selection(_) => Err(io::ErrorKind::InvalidInput.into()),
        })
        .await
    }

    /// Read an exact byte range or fail on invalid offsets, short input or a stalled disk.
    pub(in crate::git) async fn bytes(&self, range: Range<usize>) -> io::Result<Vec<u8>> {
        if range.start > range.end || range.end > self.length {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let stored = self.clone();
        read_within_ceiling(&std::env::temp_dir(), move |_| {
            let mut bytes = vec![0; range.len()];
            stored.read_at(range.start, &mut bytes)?;
            Ok(bytes)
        })
        .await
    }

    /// Read from an immutable range inside a bounded disk operation.
    pub(in crate::git) fn read_at(&self, start: usize, bytes: &mut [u8]) -> io::Result<()> {
        if start > self.length || bytes.len() > self.length - start {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        match &mut *lock(&self.disk) {
            Disk::Standalone(disk) => {
                disk.file.seek(SeekFrom::Start(start as u64))?;
                disk.file.read_exact(bytes)
            }
            Disk::Selection(capture) => capture.read(start, bytes),
        }
    }

    /// Stream the selection in bounded reads. Each disk error ends the stream.
    pub(in crate::git) fn reader(self) -> impl AsyncBufRead + Unpin {
        let chunks = try_unfold((self, 0), |(stored, start)| async move {
            if start == stored.length {
                return Ok::<_, io::Error>(None);
            }
            let end = (start + ARTIFACT_CHUNK_MAX_BYTES).min(stored.length);
            let bytes = stored.bytes(start..end).await?;
            Ok(Some((Bytes::from(bytes), (stored, end))))
        });
        Box::pin(StreamReader::new(chunks))
    }
}

/// A sequential Git output. At most one block is buffered or being written.
pub(in crate::git) struct GitSpool {
    stored: GitStorage,
    cache: Arc<Snapshots>,
    buffer: Vec<u8>,
    pending: Option<BoxFuture<'static, io::Result<Vec<u8>>>>,
}

impl GitSpool {
    /// Open an anonymous, charged output. Fail on a scratch disk or worker error.
    pub(in crate::git) async fn new(git: &GitRunner) -> Result<Self, GitError> {
        Self::open(Arc::clone(&git.snapshots), false).await
    }

    /// Start a selection stream whose completed blocks may be shared across live reads.
    pub(in crate::git) async fn selection(git: &GitRunner) -> Result<Self, GitError> {
        Self::open(Arc::clone(&git.snapshots), true).await
    }

    async fn open(cache: Arc<Snapshots>, shared: bool) -> Result<Self, GitError> {
        let disk = if shared {
            Disk::Selection(Capture::default())
        } else {
            let file = read_within_ceiling(&std::env::temp_dir(), |_| tempfile::tempfile())
                .await
                .map_err(GitError::Read)?;
            Disk::Standalone(ChargedFile {
                file,
                storage: None,
            })
        };
        Ok(Self {
            stored: GitStorage {
                disk: Arc::new(Mutex::new(disk)),
                length: 0,
                index_budget: cache.index_budget(),
            },
            cache,
            buffer: Vec::new(),
            pending: None,
        })
    }

    /// Seal the source and create its layout index under the same scratch allowance.
    pub(in crate::git) async fn indexed(self) -> Result<(GitStorage, Self), GitError> {
        let cache = Arc::clone(&self.cache);
        Ok((
            self.finish().await.map_err(GitError::Read)?,
            Self::open(cache, true).await?,
        ))
    }

    /// Discard provisional layout records without changing any shared blocks.
    pub(in crate::git) async fn rewind(&mut self, length: usize) -> io::Result<()> {
        if length > self.stored.length {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        if self.pending.is_some() {
            self.flush().await?;
        }
        let persisted = self.stored.length - self.buffer.len();
        if length >= persisted {
            self.buffer.truncate(length - persisted);
        } else {
            let disk = Arc::clone(&self.stored.disk);
            let buffer = std::mem::take(&mut self.buffer);
            self.buffer =
                read_within_ceiling(&std::env::temp_dir(), move |_| match &mut *lock(&disk) {
                    Disk::Selection(capture) => capture.rewind(length, buffer),
                    Disk::Standalone(_) => Err(io::ErrorKind::InvalidInput.into()),
                })
                .await?;
        }
        self.stored.length = length;
        Ok(())
    }

    /// Prepare a fresh Git selection. Allocate scratch only for its unmatched blocks.
    pub(in crate::git) async fn capture(
        git: &GitRunner,
    ) -> Result<(Self, GitRead<Self>), GitError> {
        Ok((Self::selection(git).await?, GitRead::Write(|state| state)))
    }

    /// Return the completed selection only after the last block reached the file.
    pub(in crate::git) async fn finish(mut self) -> io::Result<GitStorage> {
        self.flush().await?;
        Ok(self.stored)
    }

    /// Send the exact stream once. A scratch or distribution failure ends the transfer.
    pub(in crate::git) async fn send(self, stream: &mut WslStream) -> io::Result<()> {
        let stored = self.finish().await?;
        let length = stored.len() as u64;
        stream.write_u64(length).await?;
        if tokio::io::copy_buf(&mut stored.reader(), stream).await? != length {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        Ok(())
    }

    /// Accept exactly one bounded stream. Reject an impossible length before reading,
    /// and fail on short input or exhaustion of the shared scratch budget.
    pub(in crate::git) async fn receive(
        git: &GitRunner,
        stream: &mut WslStream,
    ) -> Result<Self, GitError> {
        let length = stream.read_u64().await.map_err(GitError::Read)?;
        if length > Snapshots::STORAGE_BYTES as u64 {
            return Err(GitError::OutputTooLarge {
                bound: Snapshots::STORAGE_BYTES,
            });
        }
        let mut spool = Self::selection(git).await?;
        // Keep filling a block across packet delays and flush at the declared end.
        let mut input = BufReader::new(stream.take(length));
        if tokio::io::copy_buf(&mut input, &mut spool)
            .await
            .map_err(GitError::Read)?
            != length
        {
            return Err(GitError::Read(io::ErrorKind::UnexpectedEof.into()));
        }
        Ok(spool)
    }
}

impl AsyncWrite for GitSpool {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<io::Result<usize>> {
        if self.pending.is_some() || self.buffer.len() == ARTIFACT_CHUNK_MAX_BYTES {
            std::task::ready!(self.as_mut().poll_flush(cx))?;
        }
        let count = bytes
            .len()
            .min(ARTIFACT_CHUNK_MAX_BYTES - self.buffer.len());
        // Shared physical blocks must not lift the logical limit on a Git stream.
        if count > Snapshots::STORAGE_BYTES - self.stored.length {
            return Poll::Ready(Err(io::ErrorKind::StorageFull.into()));
        }
        self.buffer.extend_from_slice(&bytes[..count]);
        self.stored.length += count;
        Poll::Ready(Ok(count))
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        if this.pending.is_none() && !this.buffer.is_empty() {
            let mut bytes = std::mem::take(&mut this.buffer);
            let stored = this.stored.clone();
            let cache = Arc::clone(&this.cache);
            this.pending = Some(Box::pin(async move {
                read_within_ceiling(&std::env::temp_dir(), move |_| {
                    match &mut *lock(&stored.disk) {
                        Disk::Standalone(disk) => {
                            cache.reserve_disk(&mut disk.storage, stored.length)?;
                            disk.file.write_all(&bytes)?;
                        }
                        Disk::Selection(capture) => {
                            capture.append(&cache, &bytes, stored.length)?;
                        }
                    }
                    bytes.clear();
                    Ok(bytes)
                })
                .await
            }));
        }
        if let Some(write) = &mut this.pending {
            let result = std::task::ready!(write.as_mut().poll(cx));
            this.pending = None;
            this.buffer = result?;
        }
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.poll_flush(cx)
    }
}

/// The result a checked local read retains. All modes bound standard error.
pub(crate) enum GitRead<T> {
    /// Retain standard output within the runner's limit.
    Buffered,
    /// Write the complete stream to a bounded sink in the checked state.
    Write(fn(&mut T) -> &mut (dyn AsyncWrite + Send + Unpin)),
    /// Fold NUL-delimited fields into the caller's state.
    Records {
        /// Apply the output limit to the whole stream when retaining all records.
        bound_total: bool,
        /// A missing final separator supplies `None` instead of a complete field.
        consume: fn(&mut T, Option<&[u8]>),
    },
}

impl<T: Send + 'static> GitRead<T> {
    pub(super) fn output<R: Send + 'static>(self, bound: usize) -> ChildRead<(R, T)> {
        let (bound_total, consume) = match self {
            Self::Buffered => return ChildRead::Buffered(bound),
            Self::Write(writer) => {
                return ChildRead::Written {
                    bound,
                    writer: Box::new(move |(_, state)| writer(state)),
                };
            }
            Self::Records {
                bound_total,
                consume,
            } => (bound_total, consume),
        };
        let mut entry = Vec::new();
        let mut remaining = bound;
        ChildRead::Streamed {
            bound,
            drain: Box::new(move |(_, state), chunk| {
                let Some(mut bytes) = chunk else {
                    if !entry.is_empty() {
                        consume(state, None);
                    }
                    return Ok(());
                };
                if bound_total {
                    remaining = remaining
                        .checked_sub(bytes.len())
                        .ok_or(ChildTreeOutputError::TooLarge { bound })?;
                }
                while take_entry(&mut bytes, &mut entry, 0, bound)? {
                    consume(state, Some(&entry));
                    entry.clear();
                }
                Ok(())
            }),
        }
    }
}

impl GitRunner {
    /// Capture a full read on the selected disk. A dropped or failed read keeps
    /// its spool with the child through reaping. Propagate Git and storage failures.
    pub(in crate::git) async fn spool(
        &self,
        place: Option<&Place>,
        call: GitCall,
    ) -> Result<GitSpool, GitError> {
        if let Some(Place::Wsl(place)) = place {
            return super::transport::spool(self, place, call).await;
        }
        Ok(self.local_spool(call).await?.1)
    }

    pub(super) async fn local_spool(
        &self,
        call: GitCall,
    ) -> Result<(super::GitOutput, GitSpool), GitError> {
        let (spool, read) = GitSpool::capture(self).await?;
        self.run_checked_read(call, (), async { Ok(()) }, drop, spool, read)
            .await
    }

    /// Runs `call` for a project at `place` as [`run`](Self::run) does, but hands each entry of its
    /// standard output to `on_entry` as git prints it, without the `separator` that ends it, and
    /// answers what git printed on its standard error, as [`GitOutput::stderr`] holds it for
    /// `run`. Each entry and the standard error keep to the runner's output bound, and the whole
    /// call to its time. Fails as `run` does, with `NotStartable` for a call given input, and with
    /// `Exited` holding no standard output.
    ///
    /// [`GitOutput::stderr`]: super::GitOutput::stderr
    pub(crate) async fn run_by_entry(
        &self,
        place: Option<&Place>,
        call: GitCall,
        separator: u8,
        mut on_entry: impl FnMut(&[u8]) + Send,
    ) -> Result<String, GitError> {
        if let Some(Place::Wsl(place)) = place {
            if call.input.is_some() {
                return Err(GitError::NotStartable);
            }
            return super::transport::entries(self, place, call, separator, &mut on_entry).await;
        }
        self.local_output(
            call,
            Output::Entries(separator, EntryTarget::Local(&mut on_entry)),
        )
        .await
    }

    /// Spool a blob in blocks on its owning disk. Charge and index each block
    /// before writing it. A failure drops the child and its incomplete output.
    pub(in crate::git) async fn spool_blob(
        &self,
        call: GitCall,
        block_size: usize,
        mut consume: impl FnMut(&[u8]) -> io::Result<()> + Send,
    ) -> Result<GitStorage, GitError> {
        let mut spool = GitSpool::new(self).await?;
        self.local_output(call, Output::Blob(&mut spool, block_size, &mut consume))
            .await?;
        spool.finish().await.map_err(GitError::Read)
    }

    pub(super) async fn local_output(
        &self,
        call: GitCall,
        output: Output<'_>,
    ) -> Result<String, GitError> {
        if call.input.is_some() {
            return Err(GitError::NotStartable);
        }
        let executable = self.local_executable().await?;
        let timeout = call.timeout.map_or(self.limits.timeout, |timeout| {
            timeout.min(self.limits.timeout)
        });
        let prepared = self.prepare(&executable, call).await?;
        let mut child = self
            .start_git(
                &executable,
                prepared.arguments,
                prepared.environment,
                Vec::new(),
                false,
                Stdio::piped(),
            )
            .await?;
        let stdout = child
            .take_stdout()
            .expect("a listing's standard output is piped");
        let stderr = child
            .take_stderr()
            .expect("a git call's standard error is piped");
        let bound = self.limits.output_bytes;
        // A read runs no hook and no file-watch helper, so no process git leaves behind holds a
        // pipe open past its exit.
        let ran = tokio::time::timeout(timeout, async {
            let ((), stderr) =
                tokio::try_join!(output.read(stdout, bound), read_stderr(stderr, bound),)?;
            let status = child.wait().await.map_err(GitError::Read)?;
            Ok::<_, GitError>((status, stderr))
        })
        .await;
        let failure = match ran {
            Ok(Ok((status, stderr))) if status.success() => return Ok(stderr),
            Ok(Ok((status, stderr))) => return Err(exited_failure(status, Vec::new(), stderr)),
            Ok(Err(failure)) => failure,
            Err(_elapsed) => GitError::TimedOut { timeout },
        };
        end_failed_tree(&self.tree_ends, child);
        Err(failure)
    }
}

pub(super) enum Output<'a> {
    Entries(u8, EntryTarget<'a>),
    Blob(
        &'a mut GitSpool,
        usize,
        &'a mut (dyn FnMut(&[u8]) -> io::Result<()> + Send),
    ),
}

impl Output<'_> {
    async fn read(self, mut stream: impl AsyncRead + Unpin, bound: usize) -> Result<(), GitError> {
        match self {
            Self::Entries(separator, mut target) => {
                read_entries(stream, separator, bound, &mut target)
                    .await
                    .map_err(GitError::from)
            }
            Self::Blob(file, block_size, consume) => {
                let mut buffer = vec![0; block_size];
                let mut filled = 0;
                loop {
                    let read = stream
                        .read(&mut buffer[filled..])
                        .await
                        .map_err(GitError::Read)?;
                    filled += read;
                    if filled > 0 && (read == 0 || filled == block_size) {
                        consume(&buffer[..filled]).map_err(GitError::Read)?;
                        file.write_all(&buffer[..filled])
                            .await
                            .map_err(GitError::Read)?;
                        filled = 0;
                    }
                    if read == 0 {
                        return file.flush().await.map_err(GitError::Read);
                    }
                }
            }
        }
    }
}

pub(super) enum EntryTarget<'a> {
    Local(&'a mut (dyn FnMut(&[u8]) + Send)),
    Distribution(&'a mut WslStream),
}

impl EntryTarget<'_> {
    async fn deliver(&mut self, entry: &[u8]) -> Result<(), ChildTreeOutputError> {
        match self {
            Self::Local(consume) => consume(entry),
            Self::Distribution(stream) => {
                stream
                    .write_u64(entry.len() as u64)
                    .await
                    .map_err(ChildTreeOutputError::Io)?;
                stream
                    .write_all(entry)
                    .await
                    .map_err(ChildTreeOutputError::Io)?;
            }
        }
        Ok(())
    }
}

// Listings accept a last entry without a separator. Record consumers require the terminator.
async fn read_entries(
    stream: impl AsyncRead + Unpin,
    separator: u8,
    bound: usize,
    on_entry: &mut EntryTarget<'_>,
) -> Result<(), ChildTreeOutputError> {
    let mut reader = BufReader::new(stream);
    let mut entry = Vec::new();
    loop {
        let mut bytes = reader.fill_buf().await.map_err(ChildTreeOutputError::Io)?;
        if bytes.is_empty() {
            if !entry.is_empty() {
                on_entry.deliver(&entry).await?;
            }
            return Ok(());
        }
        let length = bytes.len();
        while take_entry(&mut bytes, &mut entry, separator, bound)? {
            on_entry.deliver(&entry).await?;
            entry.clear();
        }
        reader.consume(length);
    }
}

// Only the unfinished entry survives between chunks, including the final drain at exit.
fn take_entry(
    bytes: &mut &[u8],
    entry: &mut Vec<u8>,
    separator: u8,
    bound: usize,
) -> Result<bool, ChildTreeOutputError> {
    let end = memchr::memchr(separator, bytes);
    let length = end.unwrap_or(bytes.len());
    if length > bound - entry.len() {
        return Err(ChildTreeOutputError::TooLarge { bound });
    }
    entry.extend_from_slice(&bytes[..length]);
    *bytes = &bytes[length + usize::from(end.is_some())..];
    Ok(end.is_some())
}

// `stream` read to its end as UTF-8, any other byte replaced. Fails with `OutputTooLarge` past
// `bound`, else the read's error.
async fn read_stderr(mut stream: impl AsyncRead + Unpin, bound: usize) -> Result<String, GitError> {
    let mut bytes = Vec::new();
    read_bounded_to_end(Some(&mut stream), &mut bytes, bound).await?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}
