//! One timer wakes a worker per installation, account and environment. The timer never waits
//! on a provider, and slow lists never overlap.

use std::collections::{HashMap, HashSet};
use std::error::Error;
use std::sync::Arc;
use std::time::Duration;

use futures::FutureExt as _;
use sidekicks_contracts::cloud::{
    CloudTaskErrorState, CloudTaskFailed, CloudTaskId, CloudTaskKind, CloudTaskReported,
    CloudTaskState, CloudWork,
};
use sidekicks_ipc::registry::HandlerError;
use sidekicks_provider::cloud::store::{CloudStore, PendingTask, PollGroup};
use sidekicks_provider::cloud::{ProviderCloudTasks, TaskPage, TaskReport};
use sidekicks_provider::driver::registry::ProviderRegistry;
use sidekicks_std::scheduler::{JobCondition, ScheduledJobHandle, Scheduler};
use sidekicks_store::events::session::appender::{SessionEventAppender, SessionEventLinkage};
use tokio::sync::{Mutex, Notify};
use tokio_util::sync::CancellationToken;

use super::{internal, unavailable, update};

const POLL_INTERVAL: Duration = Duration::from_secs(60);
const FIRST_LIST: Duration = Duration::from_secs(2);
const PAGE_LIMIT: usize = 5;
// Stop waking for archived or unreachable tasks after repeated successful lists leave them
// out. Their last report is unchanged. A fresh submission or restart checks them again.
const MISSING_LIMIT: usize = 5;

/// The stored tasks, their drivers and the timers following them.
pub(crate) struct CloudPoller {
    /// The projection the methods read.
    pub(super) store: CloudStore,
    /// The session log that owns each report.
    pub(super) appender: Arc<SessionEventAppender>,
    /// The installed drivers by provider id.
    pub(super) providers: Arc<ProviderRegistry>,
    scheduler: Arc<Scheduler>,
    stop: CancellationToken,
    jobs: Mutex<HashMap<PollGroup, ScheduledJobHandle>>,
}

impl CloudPoller {
    /// Builds an idle poller. Resume it once the session projections have recovered.
    pub(crate) fn new(
        store: CloudStore,
        appender: Arc<SessionEventAppender>,
        providers: Arc<ProviderRegistry>,
        scheduler: Arc<Scheduler>,
        stop: CancellationToken,
    ) -> Arc<Self> {
        Arc::new(Self {
            store,
            appender,
            providers,
            scheduler,
            stop,
            jobs: Mutex::default(),
        })
    }

    /// Re-arms only accounts and environments still waiting for a report.
    pub(crate) async fn resume(self: &Arc<Self>) {
        match self.store.groups().await {
            Ok(groups) => {
                for group in groups {
                    if let Err(error) = self.arm(group).await {
                        tracing::warn!(
                            error = &error as &(dyn Error + 'static),
                            "the cloud task timer could not start"
                        );
                    }
                }
            }
            Err(error) => {
                tracing::error!(
                    error = &error as &(dyn Error + 'static),
                    "cloud tasks awaiting a report could not be read"
                );
            }
        }
    }

    /// Starts a group's timer once. Fails if the daemon's scheduler is stopping.
    pub(super) async fn arm(self: &Arc<Self>, group: PollGroup) -> Result<(), HandlerError> {
        let mut jobs = self.jobs.lock().await;
        if jobs.contains_key(&group) {
            return Ok(());
        }
        let tick = Arc::new(Notify::new());
        let wake = Arc::clone(&tick);
        let timer = self
            .scheduler
            .schedule_repeating(
                "provider cloud tasks",
                JobCondition::Always,
                POLL_INTERVAL,
                FIRST_LIST,
                move |_| {
                    wake.notify_one();
                    async { Ok(()) }.boxed()
                },
            )
            .map_err(internal)?;
        jobs.insert(group.clone(), timer);
        let poller = Arc::clone(self);
        tokio::spawn(async move {
            tokio::select! {
                () = poller.stop.cancelled() => {}
                () = poller.follow(&group, &tick) => {}
            }
        });
        Ok(())
    }

    async fn follow(&self, group: &PollGroup, tick: &Notify) {
        let mut misses = HashMap::new();
        loop {
            tick.notified().await;
            match self.poll(group, &mut misses).await {
                Err(error) => tracing::warn!(
                    error = &error as &(dyn Error + 'static),
                    "a cloud task list failed"
                ),
                Ok(false) => {}
                Ok(true) => {
                    // A new submission appends before it arms. Check again while holding the
                    // timer table so its arm can never race the removal of this timer.
                    let mut jobs = self.jobs.lock().await;
                    match self.store.pending(group.clone()).await {
                        Ok(rows)
                            if rows.iter().all(|task| {
                                misses
                                    .get(&task.id)
                                    .is_some_and(|&misses| misses >= MISSING_LIMIT)
                            }) =>
                        {
                            if let Some(timer) = jobs.remove(group) {
                                timer.cancel();
                            }
                            return;
                        }
                        Ok(_) => {}
                        Err(error) => {
                            tracing::warn!(
                                error = &error as &(dyn Error + 'static),
                                "pending cloud tasks could not be read"
                            );
                        }
                    }
                }
            }
        }
    }

    // Returns true when there is no more work for this timer.
    async fn poll(
        &self,
        group: &PollGroup,
        misses: &mut HashMap<CloudTaskId, usize>,
    ) -> Result<bool, HandlerError> {
        let pending = self.store.pending(group.clone()).await.map_err(internal)?;
        let Some(first) = pending.first() else {
            return Ok(true);
        };
        let provider = &group.provider;
        let Some(ProviderCloudTasks::Tasks(driver)) =
            self.providers.lookup(provider)?.cloud_tasks()
        else {
            return Err(internal(std::io::Error::other(
                "the submitting driver has no task list",
            )));
        };
        let mut unseen: HashSet<_> = pending.iter().map(|task| &task.id).collect();
        misses.retain(|id, _| unseen.contains(id));
        // Retired IDs must not request another page, but a later page read for a sibling
        // may still carry their result.
        let following = |id: &CloudTaskId| misses.get(id).is_none_or(|&n| n < MISSING_LIMIT);
        let mut reports = HashMap::new();
        let mut cursor = None;
        for _ in 0..PAGE_LIMIT {
            if !unseen.iter().any(|id| following(id)) {
                break;
            }
            let page = driver
                .list(
                    first.session_id,
                    group.account.clone(),
                    Some(group.environment.clone()),
                    cursor,
                )
                .await
                .map_err(|error| unavailable(provider, error))?;
            cursor = collect(page, &mut unseen, &mut reports);
            if cursor.is_none() {
                break;
            }
        }
        if pending
            .iter()
            .any(|task| task.unlisted && unseen.contains(&task.id) && following(&task.id))
        {
            let page = driver
                .list(first.session_id, group.account.clone(), None, None)
                .await
                .map_err(|error| unavailable(provider, error))?;
            drop(collect(page, &mut unseen, &mut reports));
        }

        let mut done = true;
        for id in unseen {
            let count = misses.entry(id.clone()).or_default();
            if *count >= MISSING_LIMIT {
                continue;
            }
            *count += 1;
            if *count == MISSING_LIMIT {
                tracing::warn!(
                    "a cloud task is no longer listed, leaving its last report in place"
                );
            }
            done &= *count >= MISSING_LIMIT;
        }
        for task in pending {
            if let Some(report) = reports.remove(&task.id) {
                misses.remove(&task.id);
                // The task was listed. Keep its previous state and follow the next report.
                let Some(report) = report else {
                    done = false;
                    continue;
                };
                if report == TaskReport::Pending {
                    done = false;
                    if !task.unlisted {
                        continue;
                    }
                }
                let draft = update(task.session_id, reported(task, report))?;
                self.appender
                    .append(draft, SessionEventLinkage::default())
                    .await
                    .map_err(internal)?;
            }
        }
        Ok(done)
    }
}

fn collect(
    page: TaskPage,
    unseen: &mut HashSet<&CloudTaskId>,
    reports: &mut HashMap<CloudTaskId, Option<TaskReport>>,
) -> Option<String> {
    for listed in page.tasks {
        if unseen.remove(&listed.id) {
            reports.insert(listed.id, listed.report);
        }
    }
    page.cursor
}

fn reported(task: PendingTask, report: TaskReport) -> CloudWork {
    let details = task.submission;
    let state = match report {
        TaskReport::Pending => CloudTaskState::Pending,
        TaskReport::Ready => CloudTaskState::Ready,
        TaskReport::Applied => CloudTaskState::Applied,
        TaskReport::Failed => {
            return CloudWork::FailedTask(CloudTaskFailed {
                kind: CloudTaskKind::Value,
                task_id: task.id,
                session_id: task.session_id,
                provider: details.provider,
                url: details.url,
                environment: details.environment,
                attempts: details.attempts,
                bring_back: None,
                state: CloudTaskErrorState::Value,
                error_message: None,
            });
        }
    };
    CloudWork::Task(CloudTaskReported {
        kind: CloudTaskKind::Value,
        task_id: task.id,
        session_id: task.session_id,
        provider: details.provider,
        url: details.url,
        environment: details.environment,
        attempts: details.attempts,
        bring_back: None,
        state,
    })
}
