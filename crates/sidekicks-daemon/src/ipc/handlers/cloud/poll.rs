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
use sidekicks_contracts::session::id::SessionId;
use sidekicks_ipc::registry::HandlerError;
use sidekicks_provider::cloud::store::{CloudStore, PendingTask, PollGroup};
use sidekicks_provider::cloud::{CloudOperation, ProviderCloudTasks, TaskPage, TaskReport};
use sidekicks_provider::driver::registry::ProviderRegistry;
use sidekicks_std::scheduler::{JobCondition, ScheduledJobHandle, Scheduler};
use sidekicks_store::events::log_service::{EventAppendError, SessionAppendRefusal};
use sidekicks_store::events::session::appender::{
    SessionEventAppendError, SessionEventAppender, SessionEventLinkage,
};
use tokio::sync::{Mutex, Notify, watch};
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
    /// A newly checked installation may make an old task list readable again.
    pub(super) installations: watch::Receiver<()>,
    scheduler: Arc<Scheduler>,
    stop: CancellationToken,
    // The flag records submissions that arrived during a list.
    jobs: Mutex<HashMap<PollGroup, bool>>,
}

enum Follow {
    Continue,
    AwaitInstallation,
    Done,
}

impl CloudPoller {
    /// Builds an idle poller. Resume it once the session projections have recovered.
    pub(crate) fn new(
        store: CloudStore,
        appender: Arc<SessionEventAppender>,
        providers: Arc<ProviderRegistry>,
        installations: watch::Receiver<()>,
        scheduler: Arc<Scheduler>,
        stop: CancellationToken,
    ) -> Arc<Self> {
        Arc::new(Self {
            store,
            appender,
            providers,
            installations,
            scheduler,
            stop,
            jobs: Mutex::default(),
        })
    }

    /// Resume pending groups at startup or just those of a released session.
    pub(crate) async fn resume(self: &Arc<Self>, session: Option<SessionId>) {
        match self.store.groups(session).await {
            Ok(groups) => {
                for group in groups {
                    self.arm(group).await;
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

    /// A submission is already committed when the worker starts. Never ask for a resend.
    pub(super) async fn arm(self: &Arc<Self>, group: PollGroup) {
        if self.jobs.lock().await.insert(group.clone(), true).is_some() {
            return;
        }
        let poller = Arc::clone(self);
        tokio::spawn(async move {
            poller.follow(&group).await;
        });
    }

    fn schedule(&self, wake: Arc<Notify>) -> Result<ScheduledJobHandle, HandlerError> {
        self.scheduler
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
            .map_err(internal)
    }

    async fn follow(&self, group: &PollGroup) {
        let mut misses = HashMap::new();
        let mut installations = self.installations.clone();
        loop {
            let tick = Arc::new(Notify::new());
            let timer = match self.schedule(Arc::clone(&tick)) {
                Ok(timer) => timer,
                Err(error) => {
                    tracing::warn!(
                        error = &error as &(dyn Error + 'static),
                        "the cloud task timer could not start"
                    );
                    self.jobs.lock().await.remove(group);
                    return;
                }
            };
            loop {
                let result = tokio::select! {
                    () = self.stop.cancelled() => {
                        timer.cancel();
                        return;
                    }
                    result = async {
                        tick.notified().await;
                        self.jobs.lock().await.insert(group.clone(), false);
                        installations.mark_unchanged();
                        self.poll(group, &mut misses).await
                    } => result,
                };
                match result {
                    Err(error) => tracing::warn!(
                        error = &error as &(dyn Error + 'static),
                        "a cloud task list failed"
                    ),
                    Ok(Follow::Continue) => {}
                    Ok(Follow::AwaitInstallation) => break,
                    Ok(Follow::Done) => {
                        let mut jobs = self.jobs.lock().await;
                        if jobs.get(group) == Some(&false) {
                            jobs.remove(group);
                            timer.cancel();
                            return;
                        }
                    }
                }
            }
            timer.cancel();
            tokio::select! {
                () = self.stop.cancelled() => return,
                result = installations.changed() => if result.is_err() { return; },
            }
        }
    }

    async fn poll(
        &self,
        group: &PollGroup,
        misses: &mut HashMap<CloudTaskId, usize>,
    ) -> Result<Follow, HandlerError> {
        let pending = self.store.pending(group.clone()).await.map_err(internal)?;
        let Some(first) = pending.first() else {
            return Ok(Follow::Done);
        };
        let provider = &group.provider;
        let Some(ProviderCloudTasks::Tasks(driver)) = self
            .providers
            .lookup(provider)
            .ok()
            .and_then(|driver| driver.cloud_tasks())
        else {
            // Registered drivers only change on daemon restart, when resume reads this group.
            return Ok(Follow::Done);
        };
        let Some(target) = self
            .store
            .target(
                first.session_id,
                provider.clone(),
                group.account.clone(),
                CloudOperation::List,
            )
            .await
            .map_err(internal)?
        else {
            return Ok(Follow::AwaitInstallation);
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
                .list(target.clone(), Some(group.environment.clone()), cursor)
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
                .list(target, None, None)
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
                // A capture can win after the shared list started. Its release will rearm
                // this group. The other sessions still need their own reports now.
                match self
                    .appender
                    .append(draft, SessionEventLinkage::default())
                    .await
                {
                    Ok(_)
                    | Err(SessionEventAppendError::Append(
                        EventAppendError::SessionWriteRefused(SessionAppendRefusal::ReadOnly),
                    )) => {}
                    Err(error) => return Err(internal(error)),
                }
            }
        }
        Ok(if done { Follow::Done } else { Follow::Continue })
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
                environment_id: details.environment_id,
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
        environment_id: details.environment_id,
        attempts: details.attempts,
        bring_back: None,
        state,
    })
}
