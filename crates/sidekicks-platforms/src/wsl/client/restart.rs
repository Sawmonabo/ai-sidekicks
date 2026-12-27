//! Restart progress belongs to the selected server across caller deadlines. Only a
//! completed attempt consumes a retry. The launch guard also owns the final notice.

use std::io;
use std::sync::Arc;
use std::time::Duration;

use sidekicks_contracts::daemon::status::DaemonWslRollback;
use sidekicks_contracts::error::ERROR_MESSAGE_MAX_LEN;
use sidekicks_contracts::place::WslPlace;
use sidekicks_contracts::wire::text::{FreeFormText, is_blank};
use tokio::sync::OwnedMutexGuard;
use tokio::time::{Instant, sleep_until, timeout};

use super::{
    Availability, Channel, Distribution, DistributionStopped, Host, LaunchPolicy, NotAnswering,
    Session, distribution_changed, host, lock, running, stopping, within_budget,
};
use crate::Spawner;
use crate::wsl::channel::{PendingSetup, handshake};
use crate::wsl::{READY_DEADLINE, RuntimeConfig};

const BACKOFF_MS: [u64; 5] = [100, 300, 1000, 3000, 10_000];

#[derive(Default)]
pub(super) struct Restarts {
    completed: usize,
    next: Option<Instant>,
    exhausted: Option<Failure>,
    cleanup_failure: Option<Arc<io::Error>>,
}

struct Failure {
    message: String,
    detail: Option<FreeFormText<ERROR_MESSAGE_MAX_LEN>>,
    delivered: bool,
}

pub(super) enum Launch {
    Ready(Arc<Channel>),
    Retry(OwnedMutexGuard<Restarts>),
}

// One admitted launch owns its native deadlines and records its outcome before
// releasing the guard. It never retries on its own or sends the user's request.
pub(super) async fn attempt(
    spawner: Spawner,
    distribution: Distribution,
    session: Arc<Session>,
    policy: LaunchPolicy,
    restarting: bool,
    mut restarts: OwnedMutexGuard<Restarts>,
) -> io::Result<Launch> {
    let host = host(&spawner)?;
    let place = &distribution.place;
    // Keep the setup pipes outside both cancellation selects. A timed-out
    // caller never owns this attempt after its first poll.
    let mut setup = PendingSetup::default();
    let start = launch(&spawner, &distribution, &host.storage, policy, &mut setup);
    let result = tokio::select! {
        biased;
        () = session.removed.cancelled() => Err(distribution_changed()),
        result = host.attempt(&spawner, start) => result,
    };
    let published: io::Result<_> = async {
        let (channel, rollback) = result?;
        let channel = Arc::new(channel);
        channel
            .publish(
                place,
                &session.channel,
                host.storage.store.as_ref(),
                setup.replacement.take(),
                || {
                    if host.shutdown.is_cancelled() {
                        return Err(stopping());
                    }
                    if session.removed.is_cancelled() {
                        return Err(distribution_changed());
                    }
                    Ok(())
                },
            )
            .await?;
        *lock(&session.rollback) = rollback;
        Ok(channel)
    }
    .await;
    #[cfg(windows)]
    let published = match setup.finish(published.is_ok()).await {
        Ok(None) => published,
        Ok(Some(error)) => Err(error),
        Err(error) => {
            // Keep the outcome for shutdown and inventory retirement even if
            // the original caller has stopped waiting for the launch.
            let action = if published.is_ok() {
                "The WSL runtime was accepted but setup did not finish"
            } else {
                "Could not confirm cleanup of the failed WSL launch"
            };
            let error = Arc::new(io::Error::other(format!(
                "{action} in {}. {error}",
                place.distro.as_str()
            )));
            restarts.cleanup_failure = Some(Arc::clone(&error));
            return Err(io::Error::other(error));
        }
    };
    if host.shutdown.is_cancelled() {
        return Err(stopping());
    }
    if session.removed.is_cancelled() {
        return Err(distribution_changed());
    }
    match published {
        Ok(channel) => {
            *restarts = Restarts::default();
            channel.advertise(place, running(&spawner))?;
            Ok(Launch::Ready(channel))
        }
        Err(error)
            if restarting
                && !error.get_ref().is_some_and(|cause| {
                    cause.is::<DistributionStopped>() || cause.is::<NotAnswering>()
                }) =>
        {
            restarts.failed(place, &error)?;
            if restarts.exhausted() {
                return Err(Restarts::report(restarts, host, place, None).await);
            }
            tracing::warn!(
                error = &error as &dyn std::error::Error,
                "the WSL server could not restart"
            );
            Ok(Launch::Retry(restarts))
        }
        Err(error) => Err(error),
    }
}

impl Restarts {
    pub(super) fn check_cleanup(&self) -> io::Result<()> {
        match &self.cleanup_failure {
            Some(error) => Err(io::Error::other(Arc::clone(error))),
            None => Ok(()),
        }
    }

    pub(super) fn exhausted(&self) -> bool {
        self.exhausted.is_some()
    }

    // Keep the absolute wait even if this caller gives up before the delay expires.
    pub(super) async fn wait(&mut self) -> io::Result<()> {
        let delay = Duration::from_millis(BACKOFF_MS[self.completed]);
        sleep_until(*self.next.get_or_insert_with(|| Instant::now() + delay)).await;
        Ok(())
    }

    fn failed(&mut self, place: &WslPlace, error: &io::Error) -> io::Result<()> {
        if let Some(delay) = BACKOFF_MS.get(self.completed + 1) {
            self.completed += 1;
            self.next = Some(Instant::now() + Duration::from_millis(*delay));
            return Ok(());
        }
        let mut message = format!(
            "{} stopped and could not start again. Restarting Windows usually brings it back.",
            place.distro.as_str()
        );
        let detail = (error.kind() != io::ErrorKind::TimedOut)
            .then(|| {
                error
                    .to_string()
                    .replace('\0', "�")
                    .chars()
                    .take(ERROR_MESSAGE_MAX_LEN)
                    .collect::<String>()
            })
            .filter(|text| !is_blank(text))
            .map(FreeFormText::new)
            .transpose()
            .map_err(io::Error::other)?;
        if let Some(text) = &detail {
            message.push('\n');
            message.push_str(text.as_str());
        }
        self.exhausted = Some(Failure {
            message,
            detail,
            delivered: false,
        });
        Ok(())
    }

    // A canceled caller releases neither delivery nor the guard. A later caller
    // retries only a failed transaction and never starts another server.
    pub(super) async fn report(
        mut guard: OwnedMutexGuard<Self>,
        host: &Host,
        place: &WslPlace,
        deadline: Option<Instant>,
    ) -> io::Error {
        let failure = guard
            .exhausted
            .as_ref()
            .expect("all restart attempts failed");
        let message = failure.message.clone();
        if !failure.delivered {
            let change = Availability::RestartFailed {
                place: place.clone(),
                error: failure.detail.clone(),
            };
            let store = Arc::clone(&host.storage.store);
            let delivery = tokio::spawn(async move {
                store.report(change).await?;
                guard
                    .exhausted
                    .as_mut()
                    .expect("the failed restart is held")
                    .delivered = true;
                Ok(())
            });
            if let Err(error) = within_budget(deadline, async { delivery.await? }).await {
                return error;
            }
        }
        io::Error::other(message)
    }
}

async fn launch(
    spawner: &Spawner,
    distribution: &Distribution,
    storage: &RuntimeConfig,
    policy: LaunchPolicy,
    setup: &mut PendingSetup,
) -> io::Result<(Channel, Option<DaemonWslRollback>)> {
    let ready = |child, executable, version, marker| async move {
        timeout(
            READY_DEADLINE,
            handshake(child, executable, version, marker),
        )
        .await?
    };
    #[cfg(windows)]
    return crate::wsl::windows::launch(spawner, distribution, storage, policy, setup, ready).await;
    #[cfg(not(windows))]
    {
        let _ = (spawner, distribution, storage, policy, setup, ready);
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "WSL requires Windows",
        ))
    }
}
