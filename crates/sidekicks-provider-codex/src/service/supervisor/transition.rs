//! The one function that moves a supervisor's state: given the state and an event, it answers the
//! next state and the actions the supervisor's runner carries out whole before it reads the next
//! event. It reads no clock and draws no random number: each event carries the instants it needs,
//! and the runner draws the reconnect's jitter and runs the silence watch. Every launch, dial,
//! wait and watch takes a ticket of its own; an outcome whose ticket the state no longer names is
//! stale, and one that carries a connection or a process is torn down, never dropped.

use std::sync::Arc;
use std::time::{Duration, SystemTime};

use sidekicks_provider::crash_window::{CrashOutcome, CrashWindow};
use sidekicks_provider::driver::daemon_stop::DaemonStopIntent;

use crate::service::home::CodexServiceKind;
use crate::service::supervisor::events::CodexServiceRecoveryCause;
use crate::service::supervisor::transition::action::{LastingServiceEnd, SupervisorAction};
use crate::service::supervisor::transition::event::SupervisorEvent;
use crate::service::supervisor::transition::state::{StoppingThen, SupervisorState};
use crate::session::errors::CodexError;

pub(crate) mod action;
pub(crate) mod event;
pub(crate) mod state;
mod table;

/// How long a service the daemon started may answer nothing, since its connection dropped or a
/// request on its open connection went unanswered, before the daemon ends it as a crash.
pub(crate) const SERVICE_SILENCE_LIMIT: Duration = Duration::from_mins(2);

// The span over which silent ends are counted apart from the crash window, which two-minute
// silences can never fill.
const SILENT_END_WINDOW: Duration = Duration::from_mins(30);

// One entry per silent end the window lets pass, so the fifth leaves the service down; only the
// count is read, since the crash window gives the wait before each restart.
const SILENT_ENDS_PASSED: &[Duration] = &[Duration::ZERO; 4];

/// How a service stands, as the callers waiting on it read it.
#[derive(Clone, Debug)]
pub(crate) enum CodexServiceAvailability {
    /// Nothing runs.
    Stopped,
    /// A start is under way.
    Starting,
    /// It runs and its connection is open.
    Up,
    /// Its connection is coming back.
    Reconnecting,
    /// A crash restart waits.
    Restarting,
    /// The last start failed.
    StartFailed(Arc<CodexError>),
    /// The terminal start failure, or None when the process itself exited.
    CrashLoop(Option<Arc<CodexError>>),
    /// A stop is under way.
    Stopping,
    /// It was shut down with the daemon.
    ShutDown,
}

// A process can exit during startup. Keep its diagnostic for the session
// notice while the caller gets the same outcome as an exit after startup.
struct FailedStart {
    failure: Arc<CodexError>,
    process_exited: bool,
}

/// One supervisor's state, its kind and its crash window.
#[derive(Debug)]
pub(crate) struct Supervision {
    state: SupervisorState,
    kind: CodexServiceKind,
    crash_window: CrashWindow,
    // The silent ends over the last half hour.
    silent_ends: CrashWindow,
    next_ticket: u64,
    // Whether another service took this one's place on its home.
    is_replaced: bool,
}

impl CodexServiceAvailability {
    /// Whether the service is on its way back up: starting, reconnecting or restarting.
    pub(crate) const fn is_coming_back(&self) -> bool {
        matches!(self, Self::Starting | Self::Reconnecting | Self::Restarting)
    }
}

impl Supervision {
    /// A stopped service of `kind` with an empty crash window, which starts empty at each daemon
    /// start.
    pub(crate) fn new(kind: CodexServiceKind) -> Self {
        Self {
            state: SupervisorState::Stopped,
            kind,
            crash_window: CrashWindow::provider(),
            silent_ends: CrashWindow::new(SILENT_END_WINDOW, SILENT_ENDS_PASSED),
            next_ticket: 1,
            is_replaced: false,
        }
    }

    /// Where the service stands.
    pub(crate) fn state(&self) -> &SupervisorState {
        &self.state
    }

    /// The kind of service it is, as the last start found it.
    pub(crate) fn kind(&self) -> CodexServiceKind {
        self.kind
    }

    /// Moves the state by `event` and answers what the runner carries out, in order; a silence
    /// watch the new state no longer names is ended first.
    pub(crate) fn transition(&mut self, event: SupervisorEvent) -> Vec<SupervisorAction> {
        let state = std::mem::replace(&mut self.state, SupervisorState::Stopped);
        let watched = state.silence_ticket();
        let (next, mut actions) = self.step(state, event);
        if watched.is_some() && next.silence_ticket() != watched {
            actions.insert(0, SupervisorAction::ClearSilence);
        }
        self.state = next;
        actions
    }

    // Forgets every crash and silent end; a restart of a crash loop does this.
    fn forget_crashes(&mut self) {
        self.crash_window.clear();
        self.silent_ends.clear();
    }

    // A silence watch, `silent_for` into its limit already, for a service the daemon started; one
    // it joined is never ended.
    fn watch_silence(
        &mut self,
        actions: &mut Vec<SupervisorAction>,
        silent_for: Duration,
    ) -> Option<u64> {
        if !self.kind.is_daemons_own() {
            return None;
        }
        let ticket = self.mint_ticket();
        actions.push(SupervisorAction::WatchSilence { ticket, silent_for });
        Some(ticket)
    }

    fn mint_ticket(&mut self) -> u64 {
        let ticket = self.next_ticket;
        self.next_ticket += 1;
        ticket
    }

    // A fresh start, after `recovery` when the conversations need resuming.
    fn start(
        &mut self,
        recovery: Option<CodexServiceRecoveryCause>,
        mut actions: Vec<SupervisorAction>,
    ) -> (SupervisorState, Vec<SupervisorAction>) {
        let launch = self.mint_ticket();
        actions.push(SupervisorAction::Launch { launch });
        actions.push(SupervisorAction::Publish(
            CodexServiceAvailability::Starting,
        ));
        (SupervisorState::Starting { launch, recovery }, actions)
    }

    // The process ended on its own at `at`, or the daemon ended it for its silence: a restart after
    // the crash window's wait, or the crash loop that leaves it down, reported with `start_failure`
    // where the crash was a restart that failed; a silent end also counts toward the half hour's
    // limit. A replaced service is never restarted and its record goes; a transient one stops.
    // With no `at`, a lasting service a former daemon started whose end the daemon could not read
    // starts again at once, uncounted, since a crash loop names its end.
    fn crash(
        &mut self,
        at: Option<SystemTime>,
        start_failure: Option<FailedStart>,
        silent_for: Option<Duration>,
        mut actions: Vec<SupervisorAction>,
    ) -> (SupervisorState, Vec<SupervisorAction>) {
        if self.kind == CodexServiceKind::Transient {
            actions.push(SupervisorAction::Publish(CodexServiceAvailability::Stopped));
            return (SupervisorState::Stopped, actions);
        }
        actions.push(match silent_for {
            Some(silent_for) => SupervisorAction::ReportSilentEnd { silent_for },
            None => SupervisorAction::ReportProcessExited,
        });
        if self.is_replaced {
            actions.push(SupervisorAction::RetireRecord);
            actions.push(SupervisorAction::Publish(CodexServiceAvailability::Stopped));
            return (SupervisorState::Stopped, actions);
        }
        let Some(at) = at else {
            return self.start(Some(CodexServiceRecoveryCause::Crash), actions);
        };
        let mut outcome = self.crash_window.record_crash(at);
        if silent_for.is_some() && self.silent_ends.record_crash(at) == CrashOutcome::CrashLoop {
            outcome = CrashOutcome::CrashLoop;
        }
        match outcome {
            CrashOutcome::RestartAfter(wait) => {
                let ticket = self.mint_ticket();
                actions.push(SupervisorAction::WaitToRestart { ticket, wait });
                actions.push(SupervisorAction::Publish(
                    CodexServiceAvailability::Restarting,
                ));
                (SupervisorState::Restarting { wait: ticket }, actions)
            }
            // Published first, so a session's state reads down by the time the loop is reported.
            CrashOutcome::CrashLoop => {
                let failure = start_failure
                    .as_ref()
                    .filter(|start| !start.process_exited)
                    .map(|start| Arc::clone(&start.failure));
                actions.push(SupervisorAction::Publish(
                    CodexServiceAvailability::CrashLoop(failure),
                ));
                actions.push(SupervisorAction::ReportCrashLoop(
                    start_failure.map(|start| start.failure),
                ));
                (SupervisorState::CrashLoop, actions)
            }
        }
    }

    // A start that failed at `at`: one after a crash or a restart of a crash loop counts as
    // another crash, any other leaves the service stopped with the failure for its callers.
    fn fail_start(
        &mut self,
        recovery: Option<CodexServiceRecoveryCause>,
        at: SystemTime,
        start: FailedStart,
        mut actions: Vec<SupervisorAction>,
    ) -> (SupervisorState, Vec<SupervisorAction>) {
        if matches!(
            recovery,
            Some(CodexServiceRecoveryCause::Crash | CodexServiceRecoveryCause::LoopRestart)
        ) {
            actions.push(SupervisorAction::ReportStartFailed(Arc::clone(
                &start.failure,
            )));
            return self.crash(Some(at), Some(start), None, actions);
        }
        actions.push(SupervisorAction::Publish(
            CodexServiceAvailability::StartFailed(start.failure),
        ));
        actions.push(SupervisorAction::ReportStoppedOnFailedStart);
        (SupervisorState::Stopped, actions)
    }

    // A stop of the running process, then `then`.
    fn stop(
        launch: u64,
        then: StoppingThen,
        end: LastingServiceEnd,
        mut actions: Vec<SupervisorAction>,
    ) -> (SupervisorState, Vec<SupervisorAction>) {
        actions.push(SupervisorAction::StopService { launch, end });
        actions.push(SupervisorAction::Publish(
            CodexServiceAvailability::Stopping,
        ));
        (SupervisorState::Stopping { launch, then, end }, actions)
    }

    // What a stop under `intent`, `None` for a stop of the person's or the switch's, does with a
    // lasting process, a terminal service's or an account home's: a daemon restart keeps it
    // running, a service another took the home's link from drains, and any other is stopped.
    fn lasting_end(&self, intent: Option<DaemonStopIntent>) -> LastingServiceEnd {
        match intent {
            Some(DaemonStopIntent::Restart) => LastingServiceEnd::Keep,
            Some(DaemonStopIntent::Stop) | None if self.is_replaced => LastingServiceEnd::Drain,
            Some(DaemonStopIntent::Stop) | None => LastingServiceEnd::Stop,
        }
    }

    // A redial after `attempt` earlier ones, waiting the wait grown from that count, under the
    // silence watch `silence`.
    fn redial(
        &mut self,
        launch: u64,
        attempt: u32,
        silence: Option<u64>,
        mut actions: Vec<SupervisorAction>,
    ) -> (SupervisorState, Vec<SupervisorAction>) {
        let dial = self.mint_ticket();
        actions.push(SupervisorAction::Dial { dial, attempt });
        actions.push(SupervisorAction::Publish(
            CodexServiceAvailability::Reconnecting,
        ));
        (
            SupervisorState::Reconnecting {
                launch,
                dial,
                attempt,
                silence,
            },
            actions,
        )
    }
}
