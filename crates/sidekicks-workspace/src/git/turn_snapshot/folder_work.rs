//! The file work in an owner's storage folder that outlives a caller cut short: a blocking file
//! call runs to its end once begun, and a fold or a workflow run's pack runs off its caller's path.
//! The stop ends those tasks and waits for both before the data folder may be deleted, and waits
//! past any bound for a call holding git's index lock in a person's repository.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};

use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::methods::SessionState;
use sidekicks_platforms::{Spawner, wsl};
use sidekicks_std::keyed_lock::read_write::{KeyReadHold, KeyWriteHold, KeyedReadWriteLock};
use sidekicks_std::mutex_lock::lock;
use sidekicks_std::scheduler::budget::{ProcessorMeter, run_blocking};
use sidekicks_store::data_folder::session_storage_folder;
use sidekicks_store::database::connection::read_pool::{DatabaseReadError, DatabaseReadPool};
use sidekicks_store::database::schema::session_directory::read_session_state_through;
use tokio::task::JoinError;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

// Always take the data folder first, then the owner. A capture never queues behind
// deletion: an erase still needs the rest of the service to be able to stop.
static CAPTURES: LazyLock<KeyedReadWriteLock<PathBuf>> = LazyLock::new(KeyedReadWriteLock::new);
// A failed erase check must never appear as a closure to a concurrent capture.
// This mutex covers only synchronous lock attempts and the guest receipt check.
static ADMISSION: Mutex<()> = Mutex::new(());

/// A capture that may still publish files or name them in the database.
/// The hold ends with the final writer, including any work outliving its caller.
pub struct CaptureHold {
    _data: KeyReadHold<'static, PathBuf>,
    _owner: KeyReadHold<'static, PathBuf>,
}

/// Keeps captures out of a session and its workflow runs through the purge transaction.
pub struct CaptureDrain {
    _data: KeyReadHold<'static, PathBuf>,
    _owner: KeyWriteHold<'static, PathBuf>,
    runs: Vec<KeyWriteHold<'static, PathBuf>>,
}

#[derive(Debug, thiserror::Error)]
enum AdmissionError {
    #[error(transparent)]
    Pool(#[from] DatabaseReadError),
    #[error(transparent)]
    Session(#[from] rusqlite::Error),
}

fn share(folder: &Path) -> io::Result<KeyReadHold<'static, PathBuf>> {
    let _admitting = lock(&ADMISSION);
    CAPTURES
        .try_read(folder.to_path_buf())
        .ok_or_else(|| io::Error::new(io::ErrorKind::WouldBlock, "capture storage is closing"))
}

impl CaptureHold {
    /// Admits a writer before it reads the session's capture inputs. Check the durable
    /// purge mark under the hold, including on retries and after a restart.
    /// Fails if the session is missing, closing or unreadable.
    pub async fn session(
        pool: &DatabaseReadPool,
        data: &Path,
        session: SessionId,
    ) -> io::Result<Arc<Self>> {
        Self::session_if_present(pool, data, session)
            .await?
            .ok_or_else(|| io::Error::other("the session cannot accept captures"))
    }

    /// A closing or removed session owes no new capture. A failed session
    /// read still requires coverage of the affected turn in a surviving run.
    pub async fn session_if_present(
        pool: &DatabaseReadPool,
        data: &Path,
        session: SessionId,
    ) -> io::Result<Option<Arc<Self>>> {
        let hold = match Self::session_owner(data, session) {
            Ok(hold) => hold,
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => return Ok(None),
            Err(error) => return Err(error),
        };
        Ok(hold.session_present(pool, session).await?.then_some(hold))
    }

    /// Holds the session across admission and failure bookkeeping. Fails during deletion.
    /// Check [`Self::session_present`] before reading any capture inputs or publishing files.
    pub fn session_owner(data: &Path, session: SessionId) -> io::Result<Arc<Self>> {
        Self::owner(data, &session_storage_folder(data, &session))
    }

    /// A missing or retiring session needs no capture. On a read error, the
    /// caller can still settle an existing command under this same hold.
    pub async fn session_present(
        &self,
        pool: &DatabaseReadPool,
        session: SessionId,
    ) -> io::Result<bool> {
        let state = read_session_state_through::<AdmissionError>(pool, session)
            .await
            .map_err(io::Error::other)?;
        Ok(!matches!(state, None | Some(SessionState::PurgeRequested)))
    }

    /// Takes an owner hold before checking persisted state. Fails during deletion.
    pub fn owner(data: &Path, folder: &Path) -> io::Result<Arc<Self>> {
        Ok(Arc::new(Self {
            _data: share(data)?,
            _owner: share(folder)?,
        }))
    }

    /// Waits for this session's writers without blocking another session. Fails during erase.
    pub async fn drain_session(data: &Path, session: SessionId) -> io::Result<CaptureDrain> {
        Self::drain_owner(data, session_storage_folder(data, &session)).await
    }

    /// Waits for the selected owner's outstanding writers. Fails during erase.
    pub async fn drain_owner(data: &Path, folder: PathBuf) -> io::Result<CaptureDrain> {
        Ok(CaptureDrain {
            _data: share(data)?,
            _owner: CAPTURES.write(folder).await,
            runs: Vec::new(),
        })
    }

    /// Only closes an idle folder. Dropping the hold inside `take` checks
    /// readiness without turning away a capture during reversible preflight.
    /// Fails if a writer is still active or a guest write remains unconfirmed.
    pub fn if_idle<T>(
        data: &Path,
        spawner: &Spawner,
        take: impl FnOnce(KeyWriteHold<'static, PathBuf>) -> T,
    ) -> io::Result<T> {
        let _admitting = lock(&ADMISSION);
        let all = CAPTURES.try_write(data.to_path_buf()).ok_or_else(|| {
            io::Error::new(io::ErrorKind::WouldBlock, "capture work is still running")
        })?;
        wsl::check_writes(spawner, None)?;
        Ok(take(all))
    }
}

impl CaptureDrain {
    /// Extends this purge to a workflow run owned by the same session.
    pub async fn drain_run(&mut self, folder: PathBuf) {
        self.runs.push(CAPTURES.write(folder).await);
    }
}

/// The blocking file calls and the tasks off a caller's path under way in owners' storage folders,
/// from the captures, packs, folds, sweeps, carries and edit copies, until
/// [`OwnerFolderWork::end`]. Clones share one record.
#[derive(Clone, Debug, Default)]
pub struct OwnerFolderWork {
    tracker: TaskTracker,
    /// Ends every task [`OwnerFolderWork::spawn`] started.
    cut: CancellationToken,
    /// The blocking calls holding git's index lock in a person's repository, each one index copy.
    index_lock_spans: TaskTracker,
}

impl OwnerFolderWork {
    /// A canceled caller stops waiting. The admitted worker finishes its
    /// file work under the hold. Only the daemon's final cut interrupts it,
    /// with blocking calls and unanswered guest writes tracked independently.
    /// Returns an error if the task ends before delivering its response.
    pub async fn finish_capture<Answer: Send + 'static>(
        &self,
        hold: Arc<CaptureHold>,
        work: impl Future<Output = Answer> + Send + 'static,
    ) -> io::Result<Answer> {
        let (answer, finished) = tokio::sync::oneshot::channel();
        let meter = ProcessorMeter::of_current_run();
        self.spawn(async move {
            let _hold = hold;
            let result = match meter {
                Some(meter) => meter.scope(work).await,
                None => work.await,
            };
            drop(answer.send(result));
        });
        finished.await.map_err(io::Error::other)
    }

    /// Keep the admission and packing holds inside an admitted removal until its
    /// disk calls and owner eviction finish, even when its caller stops waiting.
    /// Shutdown waits for this task just as it waits for a started blocking call.
    /// Fails if the task ends without returning an answer.
    pub async fn finish_removal<Answer: Send + 'static>(
        &self,
        work: impl Future<Output = Answer> + Send + 'static,
    ) -> io::Result<Answer> {
        if self.is_cut() {
            return Err(io::ErrorKind::Interrupted.into());
        }
        let meter = ProcessorMeter::of_current_run();
        self.tracker
            .spawn(async move {
                match meter {
                    Some(meter) => meter.scope(work).await,
                    None => work.await,
                }
            })
            .await
            .map_err(io::Error::other)
    }

    /// Runs `work` on a blocking thread, metered as `run_blocking` meters it, as a call
    /// [`OwnerFolderWork::end`] waits for whether or not its caller still waits. Fails as the
    /// blocking task fails.
    pub fn run_blocking<Answer: Send + 'static>(
        &self,
        work: impl FnOnce() -> Answer + Send + 'static,
    ) -> impl Future<Output = Result<Answer, JoinError>> + Send + '_ {
        let tracker = &self.tracker;
        async move {
            let token = tracker.token();
            run_blocking(move || {
                let answer = work();
                drop(token);
                answer
            })
            .await
        }
    }

    /// Runs `work`, which takes and removes git's index lock in a person's repository, as
    /// [`OwnerFolderWork::run_blocking`] does, and as a span
    /// [`OwnerFolderWork::wait_for_index_lock_spans`] waits for.
    pub(crate) async fn run_under_index_lock<Answer: Send + 'static>(
        &self,
        work: impl FnOnce() -> Answer + Send + 'static,
    ) -> Result<Answer, JoinError> {
        let span = self.index_lock_spans.token();
        self.run_blocking(move || {
            let answer = work();
            drop(span);
            answer
        })
        .await
    }

    /// Waits with no bound for every call holding git's index lock to end, so no stop leaves the
    /// lock in a person's repository, where nothing could tell it from git's own; called once
    /// every caller is cut, so none begins after.
    pub async fn wait_for_index_lock_spans(&self) {
        self.index_lock_spans.close();
        self.index_lock_spans.wait().await;
    }

    /// Tracks background capture or checkpoint work until [`OwnerFolderWork::cut`].
    /// A cut drops the task where it stands, so it must be safe to resume on the next start.
    pub fn spawn(&self, task: impl Future<Output = ()> + Send + 'static) {
        let cut = self.cut.clone();
        self.tracker.spawn(async move {
            tokio::select! {
                biased;
                () = cut.cancelled() => {}
                () = task => {}
            }
        });
    }

    /// Ends every task [`OwnerFolderWork::spawn`] started where it stands, before the first await.
    pub fn cut(&self) {
        self.cut.cancel();
    }

    /// Whether shutdown has cut folder work. A blocking call can still check this before
    /// it publishes a change under the index lock.
    pub fn is_cut(&self) -> bool {
        self.cut.is_cancelled()
    }

    /// Cuts as [`OwnerFolderWork::cut`] does, then waits for every task it cut and every blocking
    /// call begun to end. A blocking call begun after the wait answered is not waited for, so the
    /// stop calls this once every caller is cut.
    pub async fn end(&self) {
        self.cut();
        self.tracker.close();
        self.tracker.wait().await;
    }
}
