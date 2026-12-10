//! The file work in an owner's storage folder that outlives a caller cut short: a blocking file
//! call runs to its end once begun, and a fold or a workflow run's pack runs off its caller's path.
//! The stop ends those tasks and waits for both before the data folder may be deleted.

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

    /// Spawns `task` off its caller's path on the current runtime, ended where it stands by
    /// [`OwnerFolderWork::cut`], and never polled once the cut fired, so no file work begins past
    /// it.
    pub(crate) fn spawn(&self, task: impl Future<Output = ()> + Send + 'static) {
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

    /// Cuts as [`OwnerFolderWork::cut`] does, then waits for every task it cut and every blocking
    /// call begun to end. A blocking call begun after the wait answered is not waited for, so the
    /// stop calls this once every caller is cut.
    pub async fn end(&self) {
        self.cut();
        self.tracker.close();
        self.tracker.wait().await;
    }
}
