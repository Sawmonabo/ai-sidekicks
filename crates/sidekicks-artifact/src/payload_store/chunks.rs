//! The same isolated-file scan supplies both ordered uploads and paged transfer inventories.

use std::fs::File;
use std::io;

use sha2::{Digest as _, Sha256};
use sidekicks_contracts::artifacts::ingest::ARTIFACT_CHUNK_MAX_BYTES;

use super::{ContentHash, changed_payload};

/// One digest per chunk retained for an ordered upload.
pub struct VerifiedChunks {
    size: u64,
    digests: Vec<[u8; 32]>,
}

/// The exact extent of one nonempty chunk, including a short final read.
pub struct ChunkRange {
    /// Position within the selected file.
    pub offset: u64,
    /// Bytes in this chunk.
    pub len: usize,
}

impl ChunkRange {
    /// A later read must still match the captured length and digest.
    pub fn matches(&self, expected: &[u8; 32], bytes: &[u8]) -> bool {
        self.len == bytes.len() && <[u8; 32]>::from(Sha256::digest(bytes)) == *expected
    }
}

impl VerifiedChunks {
    /// Emit the chunk hashes in order and return the whole-file hash from that same pass.
    /// Discard emitted hashes on cancellation, I/O error, changed size, link or file facts.
    pub fn capture(
        file: File,
        size: u64,
        canceled: impl Fn() -> bool,
        emit: impl FnMut([u8; 32]) -> io::Result<()>,
    ) -> io::Result<(File, [u8; 32])> {
        let mut writer = ChunkWriter {
            partial: Sha256::new(),
            used: 0,
            emit,
        };
        let result = ContentHash::scan(file, size, &mut writer, canceled)?;
        if writer.used != 0 {
            (writer.emit)(writer.partial.finalize().into())?;
        }
        Ok(result)
    }

    /// No chunk exists at or beyond EOF, including on an empty file.
    pub fn range(size: u64, index: u64) -> Option<ChunkRange> {
        let block = ARTIFACT_CHUNK_MAX_BYTES as u64;
        let offset = index.checked_mul(block)?;
        let len = size.checked_sub(offset)?.min(block);
        (len != 0).then_some(ChunkRange {
            offset,
            len: usize::try_from(len).expect("one chunk fits in memory"),
        })
    }

    /// Reject missing positions, wrong lengths and changed bytes before sending.
    pub fn check(&self, index: u64, bytes: &[u8]) -> io::Result<()> {
        let range = Self::range(self.size, index).ok_or_else(changed_payload)?;
        let expected = self
            .digests
            .get(usize::try_from(index).map_err(io::Error::other)?)
            .ok_or_else(changed_payload)?;
        if !range.matches(expected, bytes) {
            return Err(changed_payload());
        }
        Ok(())
    }
}

impl ContentHash {
    /// Verify the file and remember its chunks from that same pass, including a short tail.
    /// Blocks and fails as for [`Self::verified`].
    pub fn verified_chunks(
        &self,
        file: File,
        size: u64,
        canceled: impl Fn() -> bool,
    ) -> io::Result<(File, VerifiedChunks)> {
        let mut digests = Vec::new();
        let (file, whole) = VerifiedChunks::capture(file, size, canceled, |digest| {
            digests.push(digest);
            Ok(())
        })?;
        self.require_digest(&whole)?;
        Ok((file, VerifiedChunks { size, digests }))
    }
}

// The verification reader can split a wire chunk at any byte.
struct ChunkWriter<F> {
    partial: Sha256,
    used: usize,
    emit: F,
}

impl<F: FnMut([u8; 32]) -> io::Result<()>> io::Write for ChunkWriter<F> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let count = bytes.len().min(ARTIFACT_CHUNK_MAX_BYTES - self.used);
        self.partial.update(&bytes[..count]);
        self.used += count;
        if self.used == ARTIFACT_CHUNK_MAX_BYTES {
            (self.emit)(self.partial.finalize_reset().into())?;
            self.used = 0;
        }
        Ok(count)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
