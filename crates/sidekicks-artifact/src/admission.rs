//! The one admission every upload a client sends passes before a byte of it is spooled: an ingest
//! stream at its opening and a publish once its frame is read. Admissions run one at a time against
//! the bound on open uploads and the disk's free room, read at each admission, less what the open
//! uploads have yet to write. A release only lowers those totals, so one landing during an
//! admission only makes it more careful.

use std::cmp::Ordering as Comparison;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use sidekicks_contracts::session::transfer::blocks::TRANSFER_PAGE_SIZE;
use sidekicks_std::keyed_lock::{KeyHold, KeyedLock};
use sidekicks_std::mutex_lock::lock;
#[cfg(test)]
use sidekicks_std::pause_point::PausePoint;
use sidekicks_store::data_folder::removal::{CaptureSpace, StoredTree};
use sidekicks_store::database::connection::read_pool::{DatabaseReadPool, ReadLength};
use sidekicks_store::database::writer::WriteError;
use sidekicks_store::database::writer::repack::VolumeFreeBytesReader;
use tokio::io::AsyncWriteExt as _;
use tokio_util::task::TaskTracker;

use crate::ingest::limits::MAX_ACTIVE_INGEST_STREAMS;
use crate::refusals::{ArtifactError, artifact_too_large_for_volume, ingest_capacity_exhausted};

// Capture runs on blocking workers, including within the source's read snapshot.
// Give those workers the remaining headroom of the most recent admission. A new
// volume reading must also deduct every write that could have raced that reading.
#[derive(Default)]
struct Reservations {
    uploads: Vec<Arc<AtomicU64>>,
    transfers: u64,
    available: u64,
    pending: u64,
    since_read: u64,
    overlap: u64,
}

impl Reservations {
    fn upload_bytes(&self) -> u64 {
        self.uploads
            .iter()
            .map(|upload| upload.load(Ordering::Acquire))
            .fold(0, u64::saturating_add)
    }
}

struct CaptureWrite {
    ledger: Arc<Mutex<Reservations>>,
    bytes: u64,
}

impl Drop for CaptureWrite {
    fn drop(&mut self) {
        lock(&self.ledger).pending -= self.bytes;
    }
}

/// The admission ledger over every open upload a client sent.
pub struct UploadAdmission {
    /// Private folder used for both spool creation and free-space checks.
    pub(crate) spool: StoredTree,
    /// Includes the last reader and abandoned cleanup after cancellation.
    pub(crate) spool_work: TaskTracker,
    read_volume_free_bytes: VolumeFreeBytesReader,
    ledger: KeyedLock<()>,
    reservations: Arc<Mutex<Reservations>>,
    transfers: Option<Arc<DatabaseReadPool>>,
    /// Where a test holds an admission between reading the open uploads and installing its own.
    #[cfg(test)]
    pub(crate) pause: PausePoint,
}

/// One admitted upload's place among the open uploads and the room it has yet to write; dropping
/// it gives both back.
pub(crate) struct AdmittedUpload {
    remaining_bytes: Arc<AtomicU64>,
    reservations: Arc<Mutex<Reservations>>,
}

impl UploadAdmission {
    /// An admission over the selected private spool folder,
    /// reading the volume's free room with `read_volume_free_bytes`.
    pub fn new(spool: StoredTree, read_volume_free_bytes: VolumeFreeBytesReader) -> Self {
        Self {
            spool,
            spool_work: TaskTracker::new(),
            read_volume_free_bytes,
            ledger: KeyedLock::new(),
            reservations: Arc::default(),
            transfers: None,
            #[cfg(test)]
            pause: PausePoint::default(),
        }
    }

    /// Include the daemon's durable transfer reservations at every admission, even after restart.
    #[must_use]
    pub fn with_transfer_reservations(mut self, reads: Arc<DatabaseReadPool>) -> Self {
        self.transfers = Some(reads);
        self
    }

    /// Hold upload admission until a transfer's reservation is durable. Fails if these bytes
    /// would spend another upload's room or the volume or reservation read failed.
    pub async fn reserve_transfer(&self, bytes: u64) -> Result<KeyHold<'_, ()>, ArtifactError> {
        let hold = self.ledger.acquire(()).await;
        self.check_room(bytes, None, false).await?.transfers += bytes;
        Ok(hold)
    }

    /// Settle the signed change to verified staging bytes with its durable receipt.
    /// Damage must reacquire room before acknowledging a gap. A failed write
    /// returns only that provisional charge, preserving all durable promises.
    pub async fn record_transfer_progress<T>(
        &self,
        delta: i64,
        receipt: impl Future<Output = Result<T, WriteError>>,
    ) -> Result<(), ArtifactError> {
        let bytes = delta.unsigned_abs();
        let _hold = match delta.cmp(&0) {
            Comparison::Less => Some(self.reserve_transfer(bytes).await?),
            Comparison::Greater => Some(self.ledger.acquire(()).await),
            Comparison::Equal => None,
        };
        let result = receipt.await;
        if (delta > 0 && result.is_ok()) || (delta < 0 && result.is_err()) {
            // The last admission may have observed both the flushed bytes and
            // their promise. A fresh volume read can reclaim only actual room.
            let mut space = lock(&self.reservations);
            let released = bytes.min(space.transfers);
            space.transfers -= released;
            space.overlap = space.overlap.saturating_add(released);
        }
        result.map(drop).map_err(ArtifactError::from)
    }

    /// Charge actual source bytes against unpromised room, without keeping the
    /// admission lock across a Git call, a provider read or an attachment copy.
    pub fn capture_space(&self) -> CaptureSpace {
        let ledger = Arc::clone(&self.reservations);
        let spool = self.spool.clone();
        let read_volume_free_bytes = self.read_volume_free_bytes;
        Arc::new(move |bytes| {
            let mut space = lock(&ledger);
            // A competing admission may have seen both an outstanding copy and
            // its bytes already on disk. Reclaim only that possible double charge,
            // only against fresh free space, and still cover every pending write.
            if bytes > space.available && space.overlap != 0 {
                spool.verify()?;
                // Read remaining promises first. An upload that finishes during
                // the volume read can only make this estimate more conservative.
                let uploads = space.upload_bytes();
                let free = read_volume_free_bytes(spool.path())?
                    .saturating_sub(uploads)
                    .saturating_sub(space.transfers)
                    .saturating_sub(space.pending);
                let reclaimed = free.saturating_sub(space.available).min(space.overlap);
                space.available += reclaimed;
                space.overlap -= reclaimed;
            }
            space.available = space
                .available
                .checked_sub(bytes)
                .ok_or(std::io::ErrorKind::StorageFull)?;
            space.pending += bytes;
            space.since_read += bytes;
            Ok(Box::new(CaptureWrite {
                ledger: Arc::clone(&ledger),
                bytes,
            }))
        })
    }

    async fn transfer_reservations(&self) -> Result<u64, ArtifactError> {
        let Some(reads) = &self.transfers else {
            return Ok(0);
        };
        reads
            .read(ReadLength::Short, |db| {
                // The last page is accepted first and commits the extent of the inventory.
                // Only a flushed, verified block releases its staging bytes.
                let mut query = db.prepare_cached(
                    "SELECT total,verified,COALESCE(
                    (SELECT MAX(number)+1 FROM session_transfer_blocks WHERE transfer_id=t.id),0)
                 FROM session_transfers t WHERE incoming=1 AND storage IS NOT NULL
                   AND phase NOT IN ('complete','canceled','failed')",
                )?;
                let mut rows = query.query([])?;
                let mut reserved = 0u64;
                while let Some(row) = rows.next()? {
                    reserved = reserved.saturating_add(transfer_space(
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                    ));
                }
                Ok(reserved)
            })
            .await
    }

    /// Admits an upload of `declared_size_bytes`, reserving that room until the returned upload
    /// drops. Fails with `artifact.tooLarge` when the disk could not hold it with no other upload
    /// open, naming `file_name` when there is one, with `artifact.ingest.capacityExhausted` at the
    /// bound on open uploads or when the disk has no room for it beside theirs, and with the
    /// disk's own failure; a failure admits nothing.
    pub(crate) async fn admit(
        &self,
        declared_size_bytes: u64,
        file_name: Option<&str>,
    ) -> Result<AdmittedUpload, ArtifactError> {
        let _ledger_hold = self.ledger.acquire(()).await;
        let remaining_bytes = Arc::new(AtomicU64::new(declared_size_bytes));
        self.check_room(declared_size_bytes, file_name, true)
            .await?
            .uploads
            .push(Arc::clone(&remaining_bytes));
        Ok(AdmittedUpload {
            remaining_bytes,
            reservations: Arc::clone(&self.reservations),
        })
    }

    /// Reserves the next chunk of an open stream whose final length is unknown.
    pub(crate) async fn reserve_chunk(
        &self,
        upload: &AdmittedUpload,
        bytes: u64,
        file_name: &str,
    ) -> Result<(), ArtifactError> {
        let _ledger_hold = self.ledger.acquire(()).await;
        let _space = self.check_room(bytes, Some(file_name), false).await?;
        upload.set_remaining_bytes(bytes);
        Ok(())
    }

    /// Writes one bounded chunk of generated data without taking a second upload slot or
    /// spending the space promised to open uploads. Releases the ledger after the write lands.
    pub(crate) async fn write_preview_chunk(
        &self,
        spool: &mut tokio::fs::File,
        chunk: &[u8],
    ) -> Result<(), ArtifactError> {
        let _ledger_hold = self.ledger.acquire(()).await;
        let bytes = chunk.len() as u64;
        self.check_room(bytes, None, false).await?.pending += bytes;
        let _pending = CaptureWrite {
            ledger: Arc::clone(&self.reservations),
            bytes,
        };
        spool.write_all(chunk).await?;
        spool.flush().await?;
        Ok(())
    }

    // Install the new promise under this same guard. Otherwise a synchronous
    // capture could refresh between charging the room and recording its owner.
    async fn check_room(
        &self,
        declared_size_bytes: u64,
        file_name: Option<&str>,
        is_new: bool,
    ) -> Result<MutexGuard<'_, Reservations>, ArtifactError> {
        // A completed write reduces both free space and its reservation. Observe
        // reservations first so the same bytes never appear free on both sides.
        let transfers = self.transfer_reservations().await?;
        let (reserved_bytes, pending) = {
            let mut space = lock(&self.reservations);
            space.since_read = 0;
            (
                space.upload_bytes().saturating_add(transfers),
                space.pending,
            )
        };
        let spool = self.spool.clone();
        let read_volume_free_bytes = self.read_volume_free_bytes;
        let available_bytes = tokio::task::spawn_blocking(move || {
            spool.verify()?;
            read_volume_free_bytes(spool.path())
        })
        .await??;
        #[cfg(test)]
        self.pause.pass().await;
        let mut space = lock(&self.reservations);
        let overlap = pending.saturating_add(space.since_read);
        let room = available_bytes.checked_sub(reserved_bytes.saturating_add(overlap));
        if declared_size_bytes > available_bytes {
            return Err(artifact_too_large_for_volume(file_name, available_bytes).into());
        }
        if is_new && space.uploads.len() >= MAX_ACTIVE_INGEST_STREAMS {
            return Err(ingest_capacity_exhausted().into());
        }
        let Some(remaining) = room.and_then(|free| free.checked_sub(declared_size_bytes)) else {
            return Err(ingest_capacity_exhausted().into());
        };
        // A declined admission acquired no space and cannot reduce a capture's
        // previously admitted allowance.
        space.available = remaining;
        space.overlap = overlap;
        space.transfers = transfers;
        Ok(space)
    }

    /// Holds the ledger, so no admission runs until the hold drops: for a pass that must see the
    /// open uploads hold still.
    pub(crate) async fn hold_still(&self) -> KeyHold<'_, ()> {
        self.ledger.acquire(()).await
    }
}

/// Staging still to write, a second copy for publication and room for private directories.
pub fn transfer_space(total: u64, verified: u64, pages: u64) -> u64 {
    total
        .saturating_sub(verified)
        .saturating_add(total)
        .saturating_add(64 * 1024)
        .saturating_add(transfer_inventory_space(pages))
}

/// Charge every position, even an empty file, for allocation rounding in both trees and
/// for the inventory, receipts and journal. Round a partial page up before any file is opened.
pub fn transfer_inventory_space(pages: u64) -> u64 {
    const BYTES_PER_POSITION: u64 = 3 * 4096;
    pages.saturating_mul(TRANSFER_PAGE_SIZE as u64 * BYTES_PER_POSITION)
}

impl AdmittedUpload {
    /// Sets the declared bytes the upload has yet to write, as its chunks land.
    pub(crate) fn set_remaining_bytes(&self, remaining_bytes: u64) {
        self.remaining_bytes
            .store(remaining_bytes, Ordering::Release);
    }
}

impl Drop for AdmittedUpload {
    fn drop(&mut self) {
        lock(&self.reservations)
            .uploads
            .retain(|upload| !Arc::ptr_eq(upload, &self.remaining_bytes));
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use sidekicks_contracts::jsonrpc::refusal::RefusalCode;

    use super::UploadAdmission;
    use crate::ingest::limits::MAX_ACTIVE_INGEST_STREAMS;
    use crate::test_store::refusal_code_of;

    /// The free room the test's volume reports.
    const FREE_BYTES: u64 = 1_000;

    #[tokio::test]
    async fn a_refused_admission_holds_nothing_and_a_release_admits_the_next() {
        let folder = tempfile::tempdir().expect("the test makes a folder");
        let admission = test_admission(&folder);
        for (declared_size_bytes, open_before, expected) in [
            (FREE_BYTES + 1, 0, RefusalCode::ArtifactTooLarge),
            (
                1,
                MAX_ACTIVE_INGEST_STREAMS,
                RefusalCode::ArtifactIngestCapacityExhausted,
            ),
            (FREE_BYTES, 1, RefusalCode::ArtifactIngestCapacityExhausted),
        ] {
            let mut open = Vec::new();
            for _ in 0..open_before {
                open.push(admission.admit(1, None).await.expect("an upload admits"));
            }
            let refused = admission
                .admit(declared_size_bytes, Some("a.txt"))
                .await
                .err()
                .expect("the admission refuses");
            assert_eq!(refusal_code_of(&refused), Some(expected));
            drop(open.pop());
            admission
                .admit(declared_size_bytes.min(FREE_BYTES), Some("a.txt"))
                .await
                .expect("the available place and room admit a valid upload");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn two_admissions_against_one_place_left_admit_exactly_one() {
        let folder = tempfile::tempdir().expect("the test makes a folder");
        let admission = Arc::new(test_admission(&folder));
        let mut open = Vec::new();
        for _ in 0..MAX_ACTIVE_INGEST_STREAMS - 1 {
            open.push(admission.admit(1, None).await.expect("an upload admits"));
        }
        let paused = admission.pause.arm();
        let first = tokio::spawn({
            let admission = Arc::clone(&admission);
            // The upload is kept, so its place stays taken while the other admission runs.
            async move { admission.admit(1, None).await.ok() }
        });
        paused
            .reached
            .await
            .expect("the first admission reaches the pause");
        let mut second = tokio::spawn({
            let admission = Arc::clone(&admission);
            // The upload is kept, so its place stays taken while the other admission runs.
            async move { admission.admit(1, None).await.ok() }
        });
        // The paused clock moves only once no task can go on, the second admission's disk read
        // included, so the wait ends with the second admission as far as it can get.
        let second_while_held = tokio::time::timeout(Duration::from_secs(1), &mut second).await;
        assert!(
            second_while_held.is_err(),
            "the second admission waits for the first"
        );
        paused.release.send(()).expect("the first admission waits");
        let admitted = [
            first.await.expect("the first admission ends"),
            second.await.expect("the second admission ends"),
        ];
        assert_eq!(admitted.iter().flatten().count(), 1);
    }

    /// An admission over a fresh folder whose volume always has [`FREE_BYTES`] free.
    fn test_admission(folder: &tempfile::TempDir) -> UploadAdmission {
        UploadAdmission::new(crate::test_store::test_spool(folder.path()), |_folder| {
            Ok(FREE_BYTES)
        })
    }
}
