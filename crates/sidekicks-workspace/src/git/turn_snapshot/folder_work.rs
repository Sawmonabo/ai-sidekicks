//! The file work in an owner's storage folder that outlives a caller cut short: a blocking file
//! call runs to its end once begun, and a fold or a workflow run's pack runs off its caller's path.
//! The stop ends those tasks and waits for both before the data folder may be deleted, and waits
//! past any bound for a call holding git's index lock in a person's repository.

use sidekicks_std::scheduler::budget::run_blocking;
use tokio::task::JoinError;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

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
    /// Runs `work` on a blocking thread, metered as `run_blocking` meters it, as a call
    /// [`OwnerFolderWork::end`] waits for whether or not its caller still waits. Fails as the
    /// blocking task fails.
    pub async fn run_blocking<Answer: Send + 'static>(
        &self,
        work: impl FnOnce() -> Answer + Send + 'static,
    ) -> Result<Answer, JoinError> {
        let token = self.tracker.token();
        run_blocking(move || {
            let answer = work();
            drop(token);
            answer
        })
        .await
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
    pub(crate) fn is_cut(&self) -> bool {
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
