//! The app's windowless start for a pending banner: at most one start in flight, none while this
//! machine has a banner poster, since that app posts the banner itself.

use std::error::Error;
use std::io::{self, ErrorKind};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures::future::BoxFuture;
use sidekicks_platforms::{DesktopBanners, Spawner, WindowlessLaunch, launch_app_windowless};
use sidekicks_std::failure_episode::FailureEpisode;
use sidekicks_std::mutex_lock::lock;
use tokio::sync::watch;

#[cfg(any(test, feature = "test-support"))]
pub mod counting_starter;

// How long a start that hands back no process keeps the next one back: three times the slowest
// windowless start measured on macOS (0.21 s), so a started app that ends before it subscribes
// does not keep every later start back.
const UNWATCHED_START_HOLD: Duration = Duration::from_millis(630);

// How long a start may take before it counts as failed and the hold starts: far past the slowest
// windowless start measured on macOS (0.21 s), so only a start that is stuck reaches it. The
// start's process ends when its wait is dropped.
const START_BOUND: Duration = Duration::from_secs(10);

/// What starts the app with no window: the daemon's spawner in the program, a recording starter in
/// tests.
pub trait WindowlessAppStarter: Send + Sync {
    /// Starts the app with no window, answering whether a process came back to watch. Fails as
    /// [`launch_app_windowless`] fails, with `Unsupported` where this system starts no app yet.
    fn launch_app(&self) -> BoxFuture<'static, io::Result<WindowlessLaunch>>;
}

/// Starts the app with no window when a decision wrote a pending banner and no app of this machine
/// listens. One desktop at a time holds the poster role, even across separate installs.
pub struct BannerLauncher {
    starter: Option<Arc<dyn WindowlessAppStarter>>,
    /// Native posting and withdrawal for the service, absent in a test with a recording starter.
    pub(crate) banners: Option<DesktopBanners>,
    state: Arc<Mutex<LaunchState>>,
}

// What the launcher knows, changed only in short synchronous steps, never across an await.
struct LaunchState {
    poster: watch::Sender<bool>,
    // The number of the start in flight, which only its own end or a subscription's open lifts.
    in_flight: Option<u64>,
    // How many starts were made, which numbers the next one.
    starts_made: u64,
    // Whether this run of the daemon logged that its system starts no app yet.
    has_logged_unsupported: bool,
    // Whether a start failed since one last succeeded, which logs later failures at debug.
    start_failure_episode: FailureEpisode,
}

/// The local subscription responsible for posting until it drops.
pub struct LocalSubscriptionHold {
    state: Arc<Mutex<LaunchState>>,
}

// A start in flight, lifted when it drops unless a subscription's open lifted it first.
struct InFlightStart {
    state: Arc<Mutex<LaunchState>>,
    number: u64,
}

impl BannerLauncher {
    /// Only the service in the person's own home has access to the desktop.
    pub fn for_service(spawner: Option<Spawner>) -> Self {
        let banners = spawner.clone().map(DesktopBanners::new);
        let starter = spawner.map(|spawner| Arc::new(spawner) as Arc<dyn WindowlessAppStarter>);
        Self::with_desktop(starter, banners)
    }

    /// A launcher over a starter with no system notification server of its own.
    pub fn new(starter: Arc<dyn WindowlessAppStarter>) -> Self {
        Self::with_desktop(Some(starter), None)
    }

    fn with_desktop(
        starter: Option<Arc<dyn WindowlessAppStarter>>,
        banners: Option<DesktopBanners>,
    ) -> Self {
        Self {
            starter,
            banners,
            state: Arc::new(Mutex::new(LaunchState {
                poster: watch::Sender::new(false),
                in_flight: None,
                starts_made: 0,
                has_logged_unsupported: false,
                start_failure_episode: FailureEpisode::default(),
            })),
        }
    }

    /// Watch a desktop take or release responsibility for this machine's banners.
    pub fn follow_poster(&self) -> watch::Receiver<bool> {
        lock(&self.state).poster.subscribe()
    }

    /// Elects this subscription if the previous desktop has left, lifting a start in flight.
    pub fn hold_local_subscription(&self) -> Option<LocalSubscriptionHold> {
        let mut state = lock(&self.state);
        if *state.poster.borrow() {
            return None;
        }
        state.poster.send_replace(true);
        state.in_flight = None;
        Some(LocalSubscriptionHold {
            state: Arc::clone(&self.state),
        })
    }

    /// Starts the app with no window after a decision wrote a pending banner, unless this machine
    /// has a poster or a start is in flight. A failed start is
    /// logged, never answered: the banner stays pending for the app to post.
    pub fn request_start(&self) {
        let Some(starter) = &self.starter else { return };
        let number = {
            let mut state = lock(&self.state);
            if *state.poster.borrow() || state.in_flight.is_some() {
                return;
            }
            state.starts_made += 1;
            state.in_flight = Some(state.starts_made);
            state.starts_made
        };
        let launch = starter.launch_app();
        let in_flight = InFlightStart {
            state: Arc::clone(&self.state),
            number,
        };
        tokio::spawn(launch_and_lift(launch, in_flight));
    }
}

impl WindowlessAppStarter for Spawner {
    fn launch_app(&self) -> BoxFuture<'static, io::Result<WindowlessLaunch>> {
        let spawner = self.clone();
        Box::pin(async move { launch_app_windowless(&spawner).await })
    }
}

impl Drop for LocalSubscriptionHold {
    fn drop(&mut self) {
        lock(&self.state).poster.send_replace(false);
    }
}

impl InFlightStart {
    // Whether this is the daemon's first answer that its system starts no app, marking it logged.
    fn is_first_unsupported(&self) -> bool {
        !std::mem::replace(&mut lock(&self.state).has_logged_unsupported, true)
    }
}

impl Drop for InFlightStart {
    fn drop(&mut self) {
        let mut state = lock(&self.state);
        if state.in_flight == Some(self.number) {
            state.in_flight = None;
        }
    }
}

// Waits for `launch` up to its bound, then holds `in_flight` until the started process exits, or
// with no process to watch for the fallback hold; a failed start lifts it at once, since nothing
// was started, and a start past its bound is dropped and holds as an unwatched one. The first
// failure since a start succeeded is logged at warn, later ones at debug, so a system that keeps
// refusing grows the log once.
async fn launch_and_lift(
    launch: BoxFuture<'static, io::Result<WindowlessLaunch>>,
    in_flight: InFlightStart,
) {
    let Ok(launched) = tokio::time::timeout(START_BOUND, launch).await else {
        log_failed_start(
            &in_flight,
            &io::Error::new(
                ErrorKind::TimedOut,
                "the start did not finish within its bound",
            ),
        );
        tokio::time::sleep(UNWATCHED_START_HOLD).await;
        drop(in_flight);
        return;
    };
    if launched.is_ok() {
        lock(&in_flight.state)
            .start_failure_episode
            .mark_succeeded();
    }
    match launched {
        Ok(WindowlessLaunch::Unwatched) => tokio::time::sleep(UNWATCHED_START_HOLD).await,
        // Awaited to its end even after a subscription lifted the start, which reaps the process.
        Ok(WindowlessLaunch::Watched { exit }) => {
            if let Err(error) = exit.await {
                tracing::warn!(
                    error = &error as &(dyn Error + 'static),
                    "the wait for the app started with no window failed"
                );
            }
        }
        Err(error) if error.kind() == ErrorKind::Unsupported => {
            if in_flight.is_first_unsupported() {
                tracing::info!(
                    error = &error as &(dyn Error + 'static),
                    "this system does not start the app with no window, so a banner waits for the \
                     app"
                );
            }
        }
        Err(error) => log_failed_start(&in_flight, &error),
    }
    drop(in_flight);
}

// Logs a start that failed or passed its bound: at warn the first since a start succeeded, at
// debug after.
fn log_failed_start(in_flight: &InFlightStart, error: &io::Error) {
    let error = error as &(dyn Error + 'static);
    if lock(&in_flight.state)
        .start_failure_episode
        .is_first_failure()
    {
        tracing::warn!(
            error,
            "the app could not be started with no window, so its banner waits for the app"
        );
    } else {
        tracing::debug!(
            error,
            "the app still could not be started with no window, so its banner waits for the app"
        );
    }
}

#[cfg(test)]
mod tests {
    use std::future;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use tokio::time::sleep;

    use super::*;

    struct RecordingStarter {
        launches: AtomicUsize,
    }

    impl RecordingStarter {
        fn launches(&self) -> usize {
            self.launches.load(Ordering::SeqCst)
        }
    }

    impl WindowlessAppStarter for RecordingStarter {
        fn launch_app(&self) -> BoxFuture<'static, io::Result<WindowlessLaunch>> {
            self.launches.fetch_add(1, Ordering::SeqCst);
            Box::pin(future::ready(Ok(WindowlessLaunch::Unwatched)))
        }
    }

    fn launcher_over() -> (Arc<RecordingStarter>, BannerLauncher) {
        let starter = Arc::new(RecordingStarter {
            launches: AtomicUsize::new(0),
        });
        let launcher = BannerLauncher::new(Arc::clone(&starter) as Arc<dyn WindowlessAppStarter>);
        (starter, launcher)
    }

    // Killed by a launcher that drops the in-flight guard.
    #[tokio::test(start_paused = true)]
    async fn two_requests_with_none_open_start_once() {
        let (starter, launcher) = launcher_over();

        launcher.request_start();
        sleep(Duration::from_millis(1)).await;
        launcher.request_start();

        assert_eq!(starter.launches(), 1);
    }
}
