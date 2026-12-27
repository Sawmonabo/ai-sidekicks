//! The content-addressed store of artifact payloads: a payload is kept once, under its SHA-256, and
//! every manifest over the same bytes references that one copy. The key is the digest, so no
//! caller's string is ever part of a stored path.
//!
//! Writing a payload and recording the reference to it run inside one exclusion per storage key, so
//! a removal deciding whether any reference is left cannot interleave with a write that adds one.
//! The bytes and every folder entry leading to them are flushed to disk before the reference is
//! recorded: a crash between leaves stored bytes nothing references, never a reference to missing
//! bytes, and a record that fails takes back the bytes its own call moved in.
//!
//! A payload goes only once no reference names it, the count derived again under its key, never
//! kept: a session's purge reclaims the payloads its rows named once they are deleted, and the
//! orphan sweep reclaims bytes a crash left behind with nothing naming them.

use std::collections::HashSet;
use std::error::Error;
use std::fmt;
use std::fs::File;
use std::future::Future;
use std::io::{self, Read as _, Seek as _, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};

use rusqlite::OptionalExtension as _;
use sha2::{Digest as _, Sha256};
use sidekicks_contracts::artifacts::ingest::{
    ARTIFACT_CHUNK_MAX_BYTES, ArtifactIngestWriteRequest,
};
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_platforms::HeldFolder;
use sidekicks_std::file::run_on_blocking_thread;
use sidekicks_std::keyed_lock::KeyedLock;
use sidekicks_std::missing_entry::MissingEntry as _;
use sidekicks_std::scheduler::budget::run_blocking;
use sidekicks_store::data_folder::removal::{RemovalRoot, StoredTree};
use sidekicks_store::database::connection::read_pool::{
    DatabaseReadError, DatabaseReadPool, ReadLength,
};

use crate::refusals::ArtifactError;
use crate::spool::Spool;

// The digest's algorithm, the key's prefix and the store's top folder.
const CONTENT_HASH_ALGORITHM: &str = "sha256";

// A SHA-256 digest's length in lowercase hex digits.
const SHA256_HEX_LEN: usize = 64;

// Whether any reference still names a storage key.
const KEY_REFERENCED_SQL: &str = "SELECT 1 FROM artifact_payload_refs WHERE storage_path = ?1";

// Every storage key a reference names.
const REFERENCED_KEYS_SQL: &str = "SELECT DISTINCT storage_path FROM artifact_payload_refs";

/// Why a payload no reference names was not reclaimed; the orphan sweep tries it again.
#[derive(Debug, thiserror::Error)]
pub enum PayloadReclaimError {
    /// SQLite refused the count of the payload's references.
    #[error("the payload's references could not be counted")]
    Database(#[from] rusqlite::Error),
    /// The read pool is closed, a connection did not open, or the read did not finish.
    #[error(transparent)]
    Pool(#[from] DatabaseReadError),
    /// The store's folder could not be listed or the payload's file not removed.
    #[error("the stored payload could not be removed")]
    Disk(#[from] io::Error),
}

/// A payload's content hash, `sha256:<64 lowercase hex digits>`: the manifest's digest and the
/// payload's key in the store.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ContentHash(String);

/// Stored text that is no content hash; it names no value.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("the stored text is not a sha256 content hash")]
pub struct NotAContentHash;

// A disk task must keep the key even if its async caller is canceled. Keying by the
// complete path also excludes other holders of this same store.
pub(crate) static OBJECTS: LazyLock<KeyedLock<PathBuf>> = LazyLock::new(KeyedLock::new);

/// The content-addressed payload store under one folder.
#[derive(Clone)]
pub struct PayloadStore {
    data: RemovalRoot,
    objects: StoredTree,
}

impl PayloadStore {
    /// Open the private objects directory under `store_folder`. Blocks and fails when
    /// storage leaves the selected data tree or the directory cannot be made durable.
    pub fn new(data: RemovalRoot, store_folder: &Path) -> io::Result<Self> {
        let objects = data.ensure_private_folder(&store_folder.join("objects"))?;
        HeldFolder::open_stored(data.path(), store_folder)?.flush(store_folder)?;
        data.held()?.flush(data.path())?;
        Ok(Self { data, objects })
    }

    /// Stores the selected spool under `content_hash`, moving it in place, or deleting it
    /// when the same bytes are already stored, then awaits `record_reference` while still holding
    /// the key, and returns what it answers. The spool must lie under the same data root. Fails
    /// with the file system's failure or `record_reference`'s; a failed record deletes the bytes
    /// this call moved in, and bytes stored before it stay for the references they have.
    pub(crate) async fn admit<Recorded>(
        &self,
        spool: Arc<Spool>,
        content_hash: &ContentHash,
        size: u64,
        record_reference: impl Future<Output = Result<Recorded, ArtifactError>>,
    ) -> Result<Recorded, ArtifactError> {
        let hold = OBJECTS.acquire(self.object_path_of(content_hash)).await;
        let store = self.clone();
        let hash = content_hash.clone();
        let (hold, moved) = tokio::task::spawn_blocking(move || {
            store
                .move_into_store(&spool, &hash, size)
                .map(|moved| (hold, moved))
        })
        .await??;
        let failure = match record_reference.await {
            Ok(recorded) => return Ok(recorded),
            Err(failure) => failure,
        };
        let Some(moved) = moved else {
            return Err(failure);
        };
        // Roll back only the very file this call moved, never an earlier or replacement copy.
        let store = self.clone();
        let hash = content_hash.clone();
        let removal = tokio::task::spawn_blocking(move || {
            let _hold = hold;
            store.remove(&hash, Some(&moved))
        })
        .await;
        let cleanup_failures = match removal {
            Ok(Ok(_removed)) => Vec::new(),
            Ok(Err(removal_failure)) => vec![removal_failure],
            Err(interrupted) => vec![io::Error::other(interrupted)],
        };
        Err(failure.with_cleanup_failures(cleanup_failures, "taking back the stored payload"))
    }

    /// Records another manifest over an existing object while excluding a concurrent reclaim.
    /// Fails if the source disappeared or its recorded length no longer matches.
    pub(crate) async fn reference<Recorded>(
        &self,
        content_hash: &ContentHash,
        size: u64,
        record_reference: impl Future<Output = Result<Recorded, ArtifactError>>,
    ) -> Result<Recorded, ArtifactError> {
        let _hold = OBJECTS.acquire(self.object_path_of(content_hash)).await;
        self.open_file(content_hash, size, None).await?;
        record_reference.await
    }

    /// Unlinks each payload of `content_hashes` that no reference names any more, whether one does
    /// read on `reads` under the payload's key, so an admit of the same bytes keeps them; for a
    /// purge, after its rows' delete committed. Each read and removal is measured on the meter of
    /// the metered run whose task calls, if any. A payload already gone counts as removed; one
    /// whose read or removal fails is logged and left to the orphan sweep.
    pub async fn reclaim_unreferenced(
        &self,
        reads: &DatabaseReadPool,
        content_hashes: impl IntoIterator<Item = ContentHash>,
    ) {
        for content_hash in content_hashes {
            if let Err(error) = self.reclaim(reads, content_hash).await {
                tracing::warn!(
                    error = &error as &(dyn Error + 'static),
                    "a stored payload no reference names was not removed; the orphan sweep \
                     removes it"
                );
            }
        }
    }

    /// Reclaims every stored payload no reference names, as
    /// [`PayloadStore::reclaim_unreferenced`] does, for bytes a crash left behind: run at the
    /// daemon's start and on the ingest reaper's cadence. Answers the payloads it examined, each
    /// one stored. Fails when the store's folder cannot be listed or the referenced keys read.
    pub async fn sweep_orphans(
        &self,
        reads: &DatabaseReadPool,
    ) -> Result<u64, PayloadReclaimError> {
        let store = self.clone();
        let stored = run_blocking(move || store.list_stored())
            .await
            .map_err(io::Error::other)??;
        let referenced = reads
            .read(ReadLength::Long, |connection| {
                connection
                    .prepare_cached(REFERENCED_KEYS_SQL)?
                    .query_map([], |row| row.get::<_, String>(0))?
                    .collect::<rusqlite::Result<HashSet<String>>>()
                    .map_err(PayloadReclaimError::from)
            })
            .await?;
        let examined = u64::try_from(stored.len()).expect("a payload count fits in u64");
        // Each is read again under its key, since an admit may reference it after the list.
        let orphans = stored
            .into_iter()
            .filter(|content_hash| !referenced.contains(content_hash.as_str()));
        self.reclaim_unreferenced(reads, orphans).await;
        Ok(examined)
    }

    /// Removes the payload if no reference names it under its key. Fails on a read or unlink error.
    pub(crate) async fn reclaim(
        &self,
        reads: &DatabaseReadPool,
        content_hash: ContentHash,
    ) -> Result<(), PayloadReclaimError> {
        let hold = OBJECTS.acquire(self.object_path_of(&content_hash)).await;
        let key = content_hash.as_str().to_owned();
        let is_referenced = reads
            .read(ReadLength::Short, move |connection| {
                connection
                    .prepare_cached(KEY_REFERENCED_SQL)?
                    .query_row([key], |_row| Ok(()))
                    .optional()
                    .map(|found| found.is_some())
                    .map_err(PayloadReclaimError::from)
            })
            .await?;
        if is_referenced {
            return Ok(());
        }
        let store = self.clone();
        run_blocking(move || {
            let _hold = hold;
            store.remove(&content_hash, None)
        })
        .await
        .map_err(io::Error::other)??;
        Ok(())
    }

    /// Reads one UTF-8 payload through its held parent. Fails on a link, a shared or special
    /// file, an unreadable file or a mismatch with the manifest's size or content hash.
    pub(crate) async fn read_text(
        &self,
        content_hash: &ContentHash,
        size: SafeInt<0>,
    ) -> Result<String, ArtifactError> {
        let bytes = self.read_bytes(content_hash, size.get(), None).await?;
        String::from_utf8(bytes).map_err(|_| changed_payload().into())
    }

    /// Read only the requested window. Check the digest whenever the entire object is read.
    /// Fail on missing or unsafe storage, changed length, short reads and digest mismatches.
    pub(crate) async fn read_bytes(
        &self,
        hash: &ContentHash,
        size: u64,
        window: Option<(u64, usize)>,
    ) -> Result<Vec<u8>, ArtifactError> {
        let store = self.clone();
        let hash = hash.clone();
        Ok(run_blocking(move || -> io::Result<_> {
            let mut file = store.open(&hash, Some(size))?;
            if let Some((start, length)) = window
                && (start != 0 || length as u64 != size)
            {
                file.seek(SeekFrom::Start(start))?;
                let mut bytes = vec![0; length];
                file.read_exact(&mut bytes)?;
                return Ok(bytes);
            }
            let mut bytes = Vec::new();
            copy_checked(file, &hash, size, &mut bytes, || false)?;
            Ok(bytes)
        })
        .await??)
    }

    /// Open the private spool while publishing, otherwise the stored object. Refuse
    /// absent, redirected, shared, non-regular or incorrectly sized entries.
    pub(crate) async fn open_file(
        &self,
        hash: &ContentHash,
        size: u64,
        spool: Option<&Arc<Spool>>,
    ) -> io::Result<File> {
        let store = self.clone();
        let hash = hash.clone();
        let spool = spool.cloned();
        run_on_blocking_thread(move || match spool {
            Some(spool) => spool.read(size),
            None => store.open(&hash, Some(size)),
        })
        .await
        .map_err(io::Error::from)
    }

    /// Stream a stored payload into an unpublished destination. Return false
    /// only if the stored object was absent. Fail on any
    /// cancellation, changed size, digest, redirection or shared file. The caller must discard
    /// incomplete output on error. Blocks on the file system.
    pub fn copy_verified(
        &self,
        content_hash: &ContentHash,
        size: u64,
        output: &mut impl io::Write,
        canceled: impl Fn() -> bool,
    ) -> io::Result<bool> {
        let Some(file) = self.open(content_hash, Some(size)).none_if_missing()? else {
            return Ok(false);
        };
        copy_checked(file, content_hash, size, output, canceled)?;
        Ok(true)
    }

    /// Where the payload stored under `content_hash` sits, `sha256/ab/abcd…` under the store's
    /// folder: the first two hex digits fan the payloads out over 256 folders.
    pub fn object_path_of(&self, content_hash: &ContentHash) -> PathBuf {
        let hex = content_hash.hex();
        self.objects
            .path()
            .join(CONTENT_HASH_ALGORITHM)
            .join(&hex[..2])
            .join(hex)
    }

    /// Recover a manifest's original digest only from its exact store location.
    pub(crate) fn object_hash(&self, path: &Path) -> io::Result<ContentHash> {
        let hex = path
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or_else(changed_payload)?;
        ContentHash::from_stored(format!("{CONTENT_HASH_ALGORITHM}:{hex}"))
            .ok()
            .filter(|hash| self.object_path_of(hash) == path)
            .ok_or_else(changed_payload)
    }

    /// Block to open the isolated object under its original data folder. Fail on
    /// absence, redirection or a mismatch with any supplied manifest length.
    pub(crate) fn open(&self, hash: &ContentHash, size: Option<u64>) -> io::Result<File> {
        let path = self.object_path_of(hash);
        let (parent, folder, name) = self.parent(&path)?;
        let (file, facts) = parent
            .open_isolated_file(folder, name)?
            .ok_or(io::ErrorKind::NotFound)?;
        self.objects.verify()?;
        if size.is_some_and(|expected| facts.size != expected) {
            return Err(changed_payload());
        }
        Ok(file)
    }

    fn parent<'a>(&self, path: &'a Path) -> io::Result<(HeldFolder, &'a Path, &'a Path)> {
        let folder = path.parent().ok_or(io::ErrorKind::InvalidInput)?;
        let name = Path::new(path.file_name().ok_or(io::ErrorKind::InvalidInput)?);
        self.objects.verify()?;
        let parent = HeldFolder::open_stored(self.data.path(), folder)?;
        Ok((parent, folder, name))
    }
}

/// Copy at most the recorded length, failing on cancellation, growth, truncation or corruption.
pub(crate) fn copy_checked(
    file: impl io::Read,
    expected: &ContentHash,
    size: u64,
    output: &mut impl io::Write,
    canceled: impl Fn() -> bool,
) -> io::Result<()> {
    let mut input = file.take(size.checked_add(1).ok_or_else(changed_payload)?);
    let mut hash = Sha256::new();
    let mut buffer = [0; 8192];
    let mut remaining = size;
    loop {
        if canceled() {
            return Err(io::ErrorKind::Interrupted.into());
        }
        let count = input.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        remaining = remaining
            .checked_sub(count as u64)
            .ok_or_else(changed_payload)?;
        hash.update(&buffer[..count]);
        output.write_all(&buffer[..count])?;
    }
    if remaining != 0 || ContentHash::of_sha256(&hash.finalize()) != *expected {
        return Err(changed_payload());
    }
    Ok(())
}

/// Failure for a stored payload whose size or bytes no longer match the reference.
pub(crate) fn changed_payload() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "The stored artifact has changed.",
    )
}

/// One digest per wire chunk of a verified file. A later read from the same
/// open handle can still observe a write made while the peer was waiting.
pub struct VerifiedChunks(Vec<[u8; 32]>);

impl VerifiedChunks {
    /// Reject a missing sequence or changed bytes before sending the buffer.
    pub fn check(&self, part: &ArtifactIngestWriteRequest) -> io::Result<()> {
        let index = usize::try_from(part.sequence_number.get()).map_err(|_| changed_payload())?;
        let digest: [u8; 32] = Sha256::digest(part.chunk.as_bytes()).into();
        if self.0.get(index) != Some(&digest) {
            return Err(changed_payload());
        }
        Ok(())
    }
}

// The verification reader can split a wire chunk at any byte.
#[derive(Default)]
struct ChunkWriter {
    digests: Vec<[u8; 32]>,
    partial: Sha256,
    used: usize,
}

impl io::Write for ChunkWriter {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let count = bytes.len().min(ARTIFACT_CHUNK_MAX_BYTES - self.used);
        self.partial.update(&bytes[..count]);
        self.used += count;
        if self.used == ARTIFACT_CHUNK_MAX_BYTES {
            self.digests.push(self.partial.finalize_reset().into());
            self.used = 0;
        }
        Ok(count)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl ContentHash {
    /// Check an isolated selected file from the first byte and return it rewound.
    /// Blocks on disk. Reject a canceled read, changed length, digest, link or file facts.
    pub fn verified(&self, file: File, size: u64, canceled: impl Fn() -> bool) -> io::Result<File> {
        self.verify_into(file, size, &mut io::sink(), canceled)
    }

    /// Verify the file and remember the chunks from that same pass, including
    /// a short final chunk. Blocks and fails as for [Self::verified].
    pub fn verified_chunks(
        &self,
        file: File,
        size: u64,
        canceled: impl Fn() -> bool,
    ) -> io::Result<(File, VerifiedChunks)> {
        let mut chunks = ChunkWriter::default();
        let file = self.verify_into(file, size, &mut chunks, canceled)?;
        if chunks.used != 0 {
            chunks.digests.push(chunks.partial.finalize().into());
        }
        Ok((file, VerifiedChunks(chunks.digests)))
    }

    fn verify_into(
        &self,
        mut file: File,
        size: u64,
        output: &mut impl io::Write,
        canceled: impl Fn() -> bool,
    ) -> io::Result<File> {
        let before = sidekicks_platforms::file_facts_of(&file)?;
        if before.size != size || before.link_count != 1 {
            return Err(changed_payload());
        }
        file.rewind()?;
        copy_checked(&file, self, size, output, canceled)?;
        if sidekicks_platforms::file_facts_of(&file)? != before {
            return Err(changed_payload());
        }
        file.rewind()?;
        Ok(file)
    }

    /// The content hash of a payload whose SHA-256 digest is `digest`.
    pub fn of_sha256(digest: &[u8]) -> Self {
        Self(format!(
            "{CONTENT_HASH_ALGORITHM}:{}",
            base16ct::lower::encode_string(digest)
        ))
    }

    /// Takes stored text back as a content hash, refusing anything but `sha256:` and 64 lowercase
    /// hex digits, so a damaged row can never name a path outside the store.
    pub fn from_stored(text: String) -> Result<Self, NotAContentHash> {
        let is_content_hash = text
            .strip_prefix(CONTENT_HASH_ALGORITHM)
            .and_then(|rest| rest.strip_prefix(':'))
            .is_some_and(|hex| hex.len() == SHA256_HEX_LEN && is_lower_hex(hex));
        if is_content_hash {
            Ok(Self(text))
        } else {
            Err(NotAContentHash)
        }
    }

    /// The hash's text, `sha256:<hex>`.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    // The hex digits after the algorithm's prefix.
    fn hex(&self) -> &str {
        &self.0[CONTENT_HASH_ALGORITHM.len() + 1..]
    }
}

impl fmt::Display for ContentHash {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl PayloadStore {
    // A name is a stored key only at its canonical fan-out location. Never descend
    // into arbitrary directory entries, or follow links to a different store.
    fn list_stored(&self) -> io::Result<Vec<ContentHash>> {
        let algorithm = self.objects.path().join(CONTENT_HASH_ALGORITHM);
        self.objects.verify()?;
        let Some(parent) =
            HeldFolder::open_stored(self.data.path(), &algorithm).none_if_missing()?
        else {
            return Ok(Vec::new());
        };
        let mut stored = Vec::new();
        for folder in parent.entry_names()? {
            let folder = folder?;
            let Some(prefix) = folder.to_str().filter(|s| s.len() == 2 && is_lower_hex(s)) else {
                continue;
            };
            let child = HeldFolder::open_stored(self.data.path(), &algorithm.join(prefix))?;
            for entry in child.entry_names()? {
                if let Some(hex) = entry?.to_str()
                    && hex.starts_with(prefix)
                    && let Ok(hash) =
                        ContentHash::from_stored(format!("{CONTENT_HASH_ALGORITHM}:{hex}"))
                {
                    stored.push(hash);
                }
            }
        }
        self.objects.verify()?;
        Ok(stored)
    }

    fn remove(&self, hash: &ContentHash, original: Option<&File>) -> io::Result<()> {
        let path = self.object_path_of(hash);
        let Some((parent, folder, name)) = self.parent(&path).none_if_missing()? else {
            return Ok(());
        };
        let Some((file, facts)) = parent.open_isolated_file(folder, name)? else {
            return Ok(());
        };
        if let Some(original) = original
            && sidekicks_platforms::open_file_identity(original)? != facts.identity
        {
            return Err(changed_payload());
        }
        parent.remove_regular_file_while(folder, name, &file, || {
            self.objects.verify().map(|()| true)
        })?;
        Ok(())
    }

    // Keep a handle for rollback only when this move claimed the destination.
    fn move_into_store(
        &self,
        spool: &Spool,
        hash: &ContentHash,
        size: u64,
    ) -> io::Result<Option<File>> {
        let source = spool.path();
        let object = self.object_path_of(hash);
        let (parent, folder, name) = self.parent(source)?;
        let file = spool.read(size)?;
        let facts = sidekicks_platforms::file_facts_of(&file)?;
        if let Some(stored) = self.open(hash, Some(facts.size)).none_if_missing()? {
            if sidekicks_platforms::open_file_identity(&stored)? == facts.identity {
                return Err(io::ErrorKind::InvalidInput.into());
            }
            hash.verified(stored, facts.size, || false)?;
            parent.remove_regular_file_while(folder, name, &file, || {
                self.objects.verify().map(|()| true)
            })?;
            spool.keep();
            return Ok(None);
        }
        let fan_out = object.parent().expect("a payload has a fan-out folder");
        let algorithm = fan_out.parent().expect("a fan-out has an algorithm folder");
        // Distinct hashes can create the same fan-out concurrently.
        let selected = match self.data.ensure_private_folder(fan_out) {
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                self.objects.descendant(fan_out)?
            }
            result => result?,
        };
        self.objects.verify()?;
        selected.verify()?;
        parent.flush_regular_file(folder, name, facts.identity)?;
        sidekicks_platforms::rename_without_replacing(source, &object)?;
        spool.keep();
        let destination = selected.held()?;
        let (stored, published) = destination
            .open_isolated_file(fan_out, Path::new(hash.hex()))?
            .ok_or(io::ErrorKind::NotFound)?;
        if published.identity != facts.identity || published.size != facts.size {
            return Err(changed_payload());
        }
        if let Err(failure) = hash.verified(stored, size, || false) {
            return Err(match self.remove(hash, Some(&file)) {
                Ok(()) => failure,
                Err(removal) => io::Error::other(sidekicks_platforms::AtomicWriteError {
                    failure,
                    removal_failure: Some(removal),
                }),
            });
        }
        if !destination
            .open_isolated_file(fan_out, Path::new(hash.hex()))?
            .is_some_and(|(_, current)| current == published)
        {
            return Err(changed_payload());
        }
        destination.flush(fan_out)?;
        HeldFolder::open_stored(self.data.path(), algorithm)?.flush(algorithm)?;
        self.objects.held()?.flush(self.objects.path())?;
        Ok(Some(file))
    }
}

fn is_lower_hex(text: &str) -> bool {
    text.bytes()
        .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use sha2::{Digest as _, Sha256};
    use sidekicks_std::scheduler::budget::ProcessorMeter;
    use tokio::sync::oneshot;

    use super::{ContentHash, PayloadStore};
    use crate::refusals::ArtifactError;
    use crate::test_store::{ArtifactTestStore, write_payload_reference};

    fn content_hash_of(bytes: &[u8]) -> ContentHash {
        ContentHash::of_sha256(&Sha256::digest(bytes))
    }

    // Catches an unlink without the reference count read again under the payload's key: a payload
    // a manifest names stays, one nothing names goes, and the bytes an admit is referencing while
    // it holds their key stay though their reclaim was asked first.
    #[tokio::test]
    async fn a_reclaim_removes_only_bytes_no_reference_names_under_their_key() {
        let store = ArtifactTestStore::open().await;
        let named = store.store_unreferenced(b"named", "named").await;
        write_payload_reference(&store.writer, store.session_id, &named).await;
        let unnamed = store.store_unreferenced(b"unnamed", "unnamed").await;
        let admitted = store.store_unreferenced(b"admitted", "admitted").await;

        let spool = store.spool_folder().join("admitted again");
        std::fs::write(&spool, b"admitted").expect("the test writes a spool");
        let (reached, holding) = oneshot::channel();
        let (release, released) = oneshot::channel::<()>();
        let admitting = tokio::spawn({
            let payloads = Arc::clone(&store.payloads);
            let admitted = admitted.clone();
            let writer = Arc::clone(&store.writer);
            let session_id = store.session_id;
            async move {
                payloads
                    .admit_test_file(spool, &admitted.clone(), async move {
                        reached.send(()).expect("the test waits for the key's hold");
                        released.await.expect("the test releases the admit");
                        write_payload_reference(&writer, session_id, &admitted).await;
                        Ok(())
                    })
                    .await
            }
        });
        holding.await.expect("the admit holds the key");
        let meter = ProcessorMeter::default();
        let reclaiming = tokio::spawn({
            let payloads = Arc::clone(&store.payloads);
            let reads = Arc::clone(&store.reads);
            let hashes = vec![admitted.clone(), named.clone(), unnamed.clone()];
            let meter = meter.clone();
            async move {
                meter
                    .scope(payloads.reclaim_unreferenced(&reads, hashes))
                    .await;
            }
        });
        // The reclaim reaches the admitted bytes' key while the admit still holds it.
        tokio::task::yield_now().await;
        release.send(()).expect("the admit waits");
        admitting
            .await
            .expect("the admit ends")
            .expect("the admit records");
        reclaiming.await.expect("the reclaim ends");
        // Each key's read, which the read pool measures on the run meter of the reclaim's task, and
        // the one unlink are measured on that meter, read as the pieces it measured, since a clock
        // that moves in ticks may count none of the time. Killed by a removal or a read off it.
        assert_eq!(meter.take_spent().expect("the clock reads").readings, 4);

        assert!(
            store.payloads.object_path_of(&named).exists(),
            "a named payload stays"
        );
        assert!(
            !store.payloads.object_path_of(&unnamed).exists(),
            "an unnamed payload goes"
        );
        assert!(
            store.payloads.object_path_of(&admitted).exists(),
            "bytes an admit referenced under their key stay"
        );
        // The sweep counts each payload it examined, the two kept ones that it does not remove.
        // Killed by a count of the payloads removed in place of those examined.
        let examined = store
            .payloads
            .sweep_orphans(&store.reads)
            .await
            .expect("the sweep ends cleanly");
        assert_eq!(examined, 2);
    }

    #[tokio::test]
    async fn a_failed_record_takes_back_only_the_bytes_its_own_call_moved_in() {
        let folder = tempfile::tempdir().expect("the test makes a folder");
        let store = PayloadStore::new(
            super::RemovalRoot::open(folder.path()).expect("the store folder opens"),
            folder.path(),
        )
        .expect("the test makes the store");
        let stored_hash = content_hash_of(b"kept");
        let source = folder.path().join("first");
        std::fs::write(&source, b"kept").expect("the test writes a spool");
        store
            .admit_test_file(source.clone(), &stored_hash, async { Ok(()) })
            .await
            .expect("the first admit records");
        let stored = store.object_path_of(&stored_hash);
        assert!(stored.exists() && !source.exists());

        // The same bytes again: the source goes, and a failed record leaves the earlier copy.
        let second = folder.path().join("second");
        std::fs::write(&second, b"kept").expect("the test writes a spool");
        let refused = store
            .admit_test_file(second.clone(), &stored_hash, async {
                Err::<(), _>(ArtifactError::Disk(std::io::Error::other("refused")))
            })
            .await;
        assert!(refused.is_err());
        assert!(
            !second.exists(),
            "a payload already stored drops its source"
        );
        assert!(stored.exists(), "bytes stored before the call stay");

        // New bytes whose record fails are taken back.
        let new_hash = content_hash_of(b"new");
        let third = folder.path().join("third");
        std::fs::write(&third, b"new").expect("the test writes a spool");
        let refused = store
            .admit_test_file(third, &new_hash, async {
                Err::<(), _>(ArtifactError::Disk(std::io::Error::other("refused")))
            })
            .await;
        assert!(refused.is_err());
        assert!(!store.object_path_of(&new_hash).exists());
    }

    #[test]
    fn a_stored_key_outside_the_hash_form_is_refused() {
        let hash = content_hash_of(b"kept");
        assert_eq!(
            ContentHash::from_stored(hash.as_str().to_owned()).as_ref(),
            Ok(&hash)
        );
        let (algorithm, hex) = hash
            .as_str()
            .split_once(':')
            .expect("a hash names its algorithm");
        let uppercase = format!("{algorithm}:{}", hex.to_ascii_uppercase());
        for damaged in ["sha256:../../etc", &uppercase, "md5:00", ""] {
            assert!(ContentHash::from_stored(damaged.to_owned()).is_err());
        }
    }
}
