//! Disk-backed snapshots for readers that need one contiguous slice. Mapping the
//! original would let a concurrent truncate invalidate an outstanding reference.

use std::fs::File;
use std::io::{self, ErrorKind, Write as _};
use std::path::Path;

use memmap2::{Mmap, MmapOptions};
use tokio_util::sync::CancellationToken;

use crate::{FileFacts, HeldFolder, file_facts_of, read_exact_at, volume_free_bytes};

const COPY_BYTES: usize = 1024 * 1024;

/// Immutable bytes with the private backing file held until the map is released.
pub struct MappedFileSnapshot {
    bytes: Mmap,
    // Unmap first so Windows can dispose of the file on close.
    _storage: File,
}

impl AsRef<[u8]> for MappedFileSnapshot {
    fn as_ref(&self) -> &[u8] {
        &self.bytes
    }
}

impl HeldFolder {
    /// Copy the selected regular file on this volume, keeping at least `reserve`
    /// bytes free. The caller supplies a temporary name for systems that require
    /// one. Fail on cancellation, a changed source or folder, or insufficient room.
    /// Blocks. Never map the caller's file.
    pub fn map_file_snapshot(
        &self,
        folder: &Path,
        name: &Path,
        source: &File,
        selected: FileFacts,
        reserve: u64,
        stop: &CancellationToken,
    ) -> io::Result<MappedFileSnapshot> {
        if selected.size == 0 || isize::try_from(selected.size).is_err() {
            return Err(ErrorKind::InvalidInput.into());
        }
        self.verify_record_target(folder, name, None)?;
        if !source.metadata()?.is_file()
            || selected.identity.volume != self.identity()?.volume
            || file_facts_of(source)? != selected
        {
            return Err(ErrorKind::InvalidData.into());
        }
        let mut storage = self.temporary_file(folder, name)?;
        #[cfg(unix)]
        if file_facts_of(&storage)?.link_count != 0 {
            return Err(ErrorKind::PermissionDenied.into());
        }
        let mut buffer = Vec::new();
        buffer
            .try_reserve_exact(COPY_BYTES)
            .map_err(io::Error::other)?;
        buffer.resize(COPY_BYTES, 0);
        let mut offset = 0;
        while offset < selected.size {
            if stop.is_cancelled() {
                return Err(ErrorKind::Interrupted.into());
            }
            let remaining = selected.size - offset;
            self.require_named_entry(folder)?;
            let free = volume_free_bytes(folder)?;
            self.require_named_entry(folder)?;
            if free.saturating_sub(reserve) < remaining {
                return Err(ErrorKind::StorageFull.into());
            }
            let count =
                usize::try_from(remaining.min(COPY_BYTES as u64)).expect("a chunk fits the buffer");
            read_exact_at(source, &mut buffer[..count], offset)?;
            storage.write_all(&buffer[..count])?;
            offset += count as u64;
        }
        if stop.is_cancelled() {
            return Err(ErrorKind::Interrupted.into());
        }
        self.require_named_entry(folder)?;
        if file_facts_of(source)? != selected || storage.metadata()?.len() != selected.size {
            return Err(ErrorKind::InvalidData.into());
        }
        // SAFETY: storage is a fresh, exclusively held temporary, unlinked before
        // any writes on Unix and opened without sharing on Windows. Its only
        // handle stays private and untouched until after the read-only map drops.
        let bytes = unsafe { MmapOptions::new().no_probe_handle().map(&storage)? };
        Ok(MappedFileSnapshot {
            bytes,
            _storage: storage,
        })
    }
}
