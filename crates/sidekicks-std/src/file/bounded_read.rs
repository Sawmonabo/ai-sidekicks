//! A file read that a hung network folder can hold, run on a thread of its own and answered through
//! a channel within a wall-clock ceiling. A read the kernel holds (a hard NFS or SMB mount retries
//! for as long as the server is away) cannot be canceled, and one on tokio's blocking pool would
//! hold the runtime's stop until it returns, so a read past the ceiling is abandoned on its thread
//! and the caller answered at once.
//!
//! - The ceiling is wall-clock time, kept by the process's one deadlines thread
//!   (`deadline_after`): a paused test clock, which jumps whenever the runtime idles, would fire
//!   a tokio timer while the read's thread is still answering. Nothing of the read waits on
//!   tokio's blocking pool.
//! - The reads in flight, abandoned ones included, are capped, so hung reads cannot start threads
//!   without end; a read waiting for room counts its wait against its ceiling.
//! - Each worker holds its path and deadline until it returns, even if its caller leaves. Once
//!   overdue, another read there or below it answers `TimedOut` without starting another thread.

use std::fs::{File, Permissions};
use std::io::{self, ErrorKind, Read};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use sidekicks_platforms::{
    FileFacts, HeldFolder, RegularFileOpen, entry_identity, file_facts_of, open_regular_file,
};
use tokio::sync::{Semaphore, SemaphorePermit, oneshot};

use crate::mutex_lock::lock;
use crate::wall_clock_deadline::deadline_after;

/// How long a bounded read may take before its caller is answered without it.
pub const FILE_READ_CEILING: Duration = Duration::from_secs(10);

/// The most reads in flight at once, abandoned ones included, which bounds the reader threads.
const READS_IN_FLIGHT_MAX: usize = 512;

static READS_IN_FLIGHT: Semaphore = Semaphore::const_new(READS_IN_FLIGHT_MAX);

// Bounded by the semaphore. A dropped caller disarms its wake-up, but the worker can still hang.
static ACTIVE_READS: Mutex<Vec<Arc<FileRead>>> = Mutex::new(Vec::new());

struct FileRead {
    path: PathBuf,
    deadline: Instant,
}

// Release this worker's entry before its permit, including on a panic or thread start failure.
struct ReadReturn {
    reading: Arc<FileRead>,
    _room: SemaphorePermit<'static>,
}

/// A regular file held open across a conditional edit. The handle prevents reuse of
/// its identity if the file is removed. Both the content and mode came from this handle.
pub struct FileSnapshot {
    /// Content as it stood at the read.
    pub bytes: Vec<u8>,
    /// Permissions to preserve on replacement.
    pub permissions: Permissions,
    facts: FileFacts,
    file: File,
}

impl FileSnapshot {
    /// Open a resolved file without following a final link or blocking on a pipe, apply
    /// `check` before reading and refuse a file larger than `limit` bytes. Blocks.
    pub fn read(
        path: &Path,
        limit: usize,
        check: impl FnOnce(&FileFacts) -> io::Result<()>,
    ) -> io::Result<Self> {
        let folder = path.parent().ok_or(ErrorKind::InvalidInput)?;
        let name = Path::new(path.file_name().ok_or(ErrorKind::InvalidInput)?);
        let file = match open_regular_file(folder, name)? {
            RegularFileOpen::Opened(file) => file,
            RegularFileOpen::Gone => return Err(ErrorKind::NotFound.into()),
            RegularFileOpen::SpecialFile if path.is_dir() => {
                return Err(ErrorKind::IsADirectory.into());
            }
            RegularFileOpen::Link | RegularFileOpen::SpecialFile => {
                return Err(ErrorKind::InvalidData.into());
            }
        };
        let facts = file_facts_of(&file)?;
        check(&facts)?;
        Self::read_open(file, facts, limit)
    }

    /// Read a single-name file from its selected parent. Only a missing file returns
    /// `None`. Fail on a displaced directory, changed entry or oversized read. Blocks.
    pub fn read_isolated(
        parent: &HeldFolder,
        path: &Path,
        limit: usize,
    ) -> io::Result<Option<Self>> {
        Self::read_isolated_checked(parent, path, limit, |_| Ok(()))
    }

    /// Read as in [`Self::read_isolated`], checking the open file's access before
    /// reading any bytes and again before returning them. Fail on either refusal.
    pub fn read_isolated_checked(
        parent: &HeldFolder,
        path: &Path,
        limit: usize,
        check: impl Fn(&File) -> io::Result<()>,
    ) -> io::Result<Option<Self>> {
        let folder = path.parent().ok_or(ErrorKind::InvalidInput)?;
        let name = Path::new(path.file_name().ok_or(ErrorKind::InvalidInput)?);
        let Some((file, facts)) = parent.open_isolated_file(folder, name)? else {
            return Ok(None);
        };
        check(&file)?;
        let snapshot = Self::read_open(file, facts, limit)?;
        check(snapshot.file())?;
        parent.require_named_entry(folder)?;
        if entry_identity(path)?.identity != facts.identity {
            return Err(ErrorKind::NotFound.into());
        }
        Ok(Some(snapshot))
    }

    /// Recheck the selected parent, named file and its entire contents, including
    /// permissions. A different or missing file returns false. Other read errors fail.
    pub fn matches_isolated(&self, parent: &HeldFolder, path: &Path) -> io::Result<bool> {
        match Self::read_isolated(parent, path, self.bytes.len()) {
            Ok(Some(current)) => self.still_matches(&current),
            Ok(None) => Ok(false),
            Err(error) if matches!(error.kind(), ErrorKind::NotFound | ErrorKind::FileTooLarge) => {
                Ok(false)
            }
            Err(error) => Err(error),
        }
    }

    fn read_open(file: File, facts: FileFacts, limit: usize) -> io::Result<Self> {
        if facts.size > limit as u64 {
            return Err(ErrorKind::FileTooLarge.into());
        }
        let mut bytes = Vec::new();
        (&file)
            .take(facts.size.saturating_add(1))
            .read_to_end(&mut bytes)?;
        let permissions = file.metadata()?.permissions();
        if bytes.len() as u64 != facts.size || file_facts_of(&file)? != facts {
            return Err(io::Error::other("the file changed during the read"));
        }
        Ok(Self {
            bytes,
            permissions,
            facts,
            file,
        })
    }

    /// The original open file, for checking its name or removing this exact entry.
    pub fn file(&self) -> &File {
        &self.file
    }

    /// Require both open files to have the same identity, contents and permissions.
    /// Recheck the first handle's metadata after the second read. Blocks.
    pub fn still_matches(&self, current: &Self) -> io::Result<bool> {
        Ok(self.facts == current.facts
            && self.bytes == current.bytes
            && self.permissions == current.permissions
            && file_facts_of(&self.file)? == self.facts)
    }
}

/// Runs `read` of `path` on a thread of its own and returns its answer, or fails with `TimedOut`
/// once `FILE_READ_CEILING` of wall-clock time passes without one, the read left to finish on its
/// thread; a read of a path at or beneath one whose read is still abandoned fails with `TimedOut`
/// at once. Fails with the read's own error, the start failure of its thread or of the deadlines'
/// thread, or `Other` when the read panics.
pub async fn read_within_ceiling<Output: Send + 'static>(
    path: &Path,
    read: impl FnOnce(&Path) -> io::Result<Output> + Send + 'static,
) -> io::Result<Output> {
    check_overdue_reads(path, &lock(&ACTIVE_READS))?;
    let (deadline, mut deadline_passed) = deadline_after(read_ceiling(path))?;
    // A read still waiting for room never started, so no thread holds its path; a deadline past
    // when room comes wins, so no thread starts for a read already answered.
    let room = tokio::select! {
        biased;
        _ = &mut deadline_passed => return Err(timed_out()),
        room = READS_IN_FLIGHT.acquire() => room.expect("the read cap is never closed"),
    };
    let (answer, answer_received) = oneshot::channel();
    {
        let read_return = {
            // A read on the same mount may have passed its deadline while we waited for room.
            let mut active = lock(&ACTIVE_READS);
            if Instant::now() >= deadline.at {
                return Err(timed_out());
            }
            check_overdue_reads(path, &active)?;
            let reading = Arc::new(FileRead {
                path: path.to_path_buf(),
                deadline: deadline.at,
            });
            active.push(Arc::clone(&reading));
            ReadReturn {
                reading,
                _room: room,
            }
        };
        std::thread::Builder::new()
            .name("bounded file read".to_owned())
            .spawn(move || {
                #[cfg(any(test, feature = "test-support"))]
                stalled_reads::wait_while_stalled(&read_return.reading.path);
                let read_answer = read(&read_return.reading.path);
                // The wake-up and the caller can both run late. Only completion counts.
                let finished_at = Instant::now();
                let result = if finished_at < read_return.reading.deadline {
                    read_answer
                } else {
                    Err(timed_out())
                };
                drop(read_return);
                // A caller that stopped waiting no longer listens; its answer is dropped.
                drop(answer.send(result));
            })?;
    }
    tokio::select! {
        biased;
        read_answer = answer_received => read_answer.map_err(|_unanswered| {
            io::Error::other("the bounded read's thread ended unanswered")
        })?,
        _ = deadline_passed => Err(timed_out()),
    }
}

/// Runs `work` on a thread of its own, never on tokio's blocking pool, whose stop waits for every
/// task on it, and answers with what `work` returns. Fails with the thread's start failure, or
/// `Other` when `work` panics.
pub async fn run_on_own_thread<Output: Send + 'static>(
    thread_name: &str,
    work: impl FnOnce() -> Output + Send + 'static,
) -> io::Result<Output> {
    let (answer, answer_received) = oneshot::channel();
    std::thread::Builder::new()
        .name(thread_name.to_owned())
        .spawn(move || {
            // A caller that stopped waiting no longer listens; its answer is dropped.
            drop(answer.send(work()));
        })?;
    answer_received.await.map_err(io::Error::other)
}

impl Drop for ReadReturn {
    fn drop(&mut self) {
        let mut active = lock(&ACTIVE_READS);
        if let Some(index) = active
            .iter()
            .position(|held| Arc::ptr_eq(held, &self.reading))
        {
            active.swap_remove(index);
        }
    }
}

fn check_overdue_reads(path: &Path, active: &[Arc<FileRead>]) -> io::Result<()> {
    let now = Instant::now();
    if active
        .iter()
        .any(|read| read.deadline <= now && path.starts_with(&read.path))
    {
        return Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "an earlier read of this place in the file system has not answered yet",
        ));
    }
    Ok(())
}

// The answer to a read past its ceiling.
fn timed_out() -> io::Error {
    io::Error::new(
        io::ErrorKind::TimedOut,
        format!(
            "the file system gave no answer within {} s",
            FILE_READ_CEILING.as_secs()
        ),
    )
}

// How long a read of `path` may take: a read a test stalls gives up in moments rather than after
// the whole ceiling.
#[cfg_attr(
    not(any(test, feature = "test-support")),
    expect(unused_variables, reason = "only a test holds the reads of a path")
)]
fn read_ceiling(path: &Path) -> Duration {
    #[cfg(any(test, feature = "test-support"))]
    if stalled_reads::gives_up_early(path) {
        return stalled_reads::STALLED_READ_CEILING;
    }
    FILE_READ_CEILING
}

/// Reads a test holds: stalled ones never answer while the test runs, held ones answer once
/// released.
#[cfg(any(test, feature = "test-support"))]
mod stalled_reads {
    use std::path::{Path, PathBuf};
    use std::sync::{Arc, Condvar, Mutex, MutexGuard};
    use std::time::Duration;

    use tokio::sync::Notify;

    use crate::mutex_lock::{lock, wait};

    /// How long a held read is waited for, so a test of a read that never answers takes moments.
    pub(super) const STALLED_READ_CEILING: Duration = Duration::from_millis(200);

    // A path a test holds the reads of.
    struct Stall {
        path: PathBuf,
        // How many reads of it still pass before the stall.
        passed: usize,
        // How many held reads reached their thread.
        arrived: usize,
        // Whether a held read gives up after `STALLED_READ_CEILING`, never answering.
        gives_up: bool,
        // Told of each held read as it reaches its thread.
        arrival: Arc<Notify>,
    }

    static STALLED: Mutex<Vec<Stall>> = Mutex::new(Vec::new());
    static RELEASED: Condvar = Condvar::new();

    /// Holds every bounded read of one path past its first `passed` reads until dropped, when the
    /// held reads run: a stalled read then answers no one, a held one answers its caller.
    pub struct StalledReads {
        path: PathBuf,
        arrival: Arc<Notify>,
    }

    /// Stalls the bounded reads of exactly `path` after the first `passed` of them, until the
    /// returned guard drops; each held read gives up after [`STALLED_READ_CEILING`].
    pub fn stall_reads_of(path: &Path, passed: usize) -> StalledReads {
        hold(path, passed, true)
    }

    /// Holds every bounded read of exactly `path` until the returned guard drops, its release:
    /// each held read then runs and answers its caller, within the whole ceiling.
    pub fn hold_reads_of(path: &Path) -> StalledReads {
        hold(path, 0, false)
    }

    fn hold(path: &Path, passed: usize, gives_up: bool) -> StalledReads {
        let arrival = Arc::new(Notify::new());
        lock_stalled().push(Stall {
            path: path.to_path_buf(),
            passed,
            arrived: 0,
            gives_up,
            arrival: Arc::clone(&arrival),
        });
        StalledReads {
            path: path.to_path_buf(),
            arrival,
        }
    }

    impl StalledReads {
        /// How many reads of the path reached a thread and were held there.
        pub fn arrived(&self) -> usize {
            lock_stalled()
                .iter()
                .find(|stall| stall.path == self.path)
                .map_or(0, |stall| stall.arrived)
        }

        /// Waits until a read of the path reached a thread and was held there.
        pub async fn wait_for_arrival(&self) {
            if self.arrived() == 0 {
                self.arrival.notified().await;
            }
        }
    }

    /// Whether a test stalls reads of `path` so that they give up early.
    pub(super) fn gives_up_early(path: &Path) -> bool {
        lock_stalled()
            .iter()
            .any(|stall| stall.path == path && stall.gives_up)
    }

    /// Waits while a test stalls reads of `path`, after taking one of its passing reads if any is
    /// left.
    pub(super) fn wait_while_stalled(path: &Path) {
        let mut stalled = lock_stalled();
        let Some(stall) = stalled.iter_mut().find(|stall| stall.path == path) else {
            return;
        };
        if stall.passed > 0 {
            stall.passed -= 1;
            return;
        }
        stall.arrived += 1;
        stall.arrival.notify_one();
        while stalled.iter().any(|stall| stall.path == path) {
            stalled = wait(&RELEASED, stalled);
        }
    }

    fn lock_stalled() -> MutexGuard<'static, Vec<Stall>> {
        lock(&STALLED)
    }

    impl Drop for StalledReads {
        fn drop(&mut self) {
            lock_stalled().retain(|stall| stall.path != self.path);
            RELEASED.notify_all();
        }
    }
}

#[cfg(any(test, feature = "test-support"))]
pub use stalled_reads::{hold_reads_of, stall_reads_of};

#[cfg(test)]
mod tests {
    use std::fs;
    use std::io;
    use std::path::Path;
    use std::time::Duration;

    use tokio::time::Instant;

    use super::{
        FILE_READ_CEILING, read_within_ceiling, stall_reads_of, stalled_reads::STALLED_READ_CEILING,
    };

    async fn list(path: &Path) -> io::Result<()> {
        read_within_ceiling(path, |path| fs::read_dir(path).map(drop)).await
    }

    // Catches a dead mount filling the cap on reads in flight: once a read of a path is abandoned,
    // a read of it or beneath it answers at once and starts no thread, and the path reads again
    // once the stuck read returns.
    #[tokio::test]
    async fn a_read_on_a_dead_mount_answers_at_once_with_no_thread_once_one_hangs() {
        let scratch = tempfile::tempdir().expect("a scratch folder");
        let dead = scratch.path().join("dead");
        fs::create_dir_all(dead.join("inside")).expect("the folders are made");
        let held = stall_reads_of(&dead, 0);
        let first = list(&dead).await.expect_err("the held read gives up");
        assert_eq!(first.kind(), io::ErrorKind::TimedOut);

        let started_at = Instant::now();
        for again in [dead.clone(), dead.join("inside")] {
            let answer = list(&again)
                .await
                .expect_err("the read answers without its thread");
            assert_eq!(answer.kind(), io::ErrorKind::TimedOut);
        }
        assert!(started_at.elapsed() < STALLED_READ_CEILING);
        assert_eq!(held.arrived(), 1, "no later read reached a thread");

        drop(held);
        let deadline = Instant::now() + Duration::from_secs(5);
        while list(&dead).await.is_err() {
            assert!(Instant::now() < deadline, "the path never read again");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    // Catches the ceiling read off the test clock: a paused clock driven past the ceiling while a
    // read still answers on its thread must not abandon it.
    #[tokio::test(start_paused = true)]
    async fn a_read_still_answering_on_its_thread_answers_under_a_paused_clock() {
        let scratch = tempfile::tempdir().expect("a scratch folder");
        let file = scratch.path().join("file");
        fs::write(&file, "read").expect("the file is written");
        let (read, ()) = tokio::join!(
            read_within_ceiling(&file, |path| {
                std::thread::sleep(Duration::from_millis(300));
                fs::read_to_string(path)
            }),
            tokio::time::advance(FILE_READ_CEILING * 2),
        );
        assert_eq!(read.expect("the read answers within its ceiling"), "read");
    }
}
