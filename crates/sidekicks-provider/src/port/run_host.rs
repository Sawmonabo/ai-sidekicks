//! The run engine as a driver reaches it: a turn opened and numbered, a step counted, a turn's end
//! that moves no run, its provider's or the daemon's own, a settled output speed, a turn the daemon
//! or its provider starts on a session itself, the turns a process left as it exited or its session
//! closed, a session's stored leg, and whether a run reached its token limit.

use std::error::Error;

use futures::future::BoxFuture;
use sidekicks_contracts::provider::driver::output_speed::ProviderOutputSpeedState;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::queue::QueueItemId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::turn::ProviderTurnId;
use sidekicks_contracts::wire::integer::SafeInt;

use crate::run::start_request::DaemonTurnStartRequest;
use crate::run::state_entry::ProviderProcessExit;
use crate::run::turn_end::{ProviderTurnEnd, StartedTurn, TurnOutcome};
use crate::runtime_binding::store::RuntimeBinding;

#[cfg(any(test, feature = "test-support"))]
pub mod test_host;

/// A failure the run engine reports to a driver, kept whole.
pub type RunHostError = Box<dyn Error + Send + Sync>;

/// The refusal of a daemon turn on a session whose turn is held for another of its runs.
#[derive(Debug, thiserror::Error)]
#[error("the session's turn is held for another of its runs")]
pub struct DaemonTurnHeld {
    /// The session whose turn is held.
    pub session_id: SessionId,
}

/// What a driver asks of the run engine; the daemon's start registers the engine as it.
pub trait RunHost: Send + Sync {
    /// Opens and numbers `run_id`'s next turn, its steps counted against `step_bound`, recording
    /// `provider_turn_id`, the provider's own id of the turn where it reports one, and `opening`,
    /// the queue item whose message the turn was opened with: the daemon's own opening, or else
    /// the first of the person's messages the turn took as one command, which may be a steer
    /// kept past the turn before; `None` for a turn the provider or the daemon started without
    /// one, as a turn started with only the messages kept past the turn before is. A steer taken
    /// mid-turn never opens one. Answers `None` once the run ended. Fails as the turn's start is
    /// not written.
    fn start_turn(
        &self,
        run_id: RunId,
        provider_turn_id: Option<ProviderTurnId>,
        step_bound: Option<SafeInt<1>>,
        opening: Option<QueueItemId>,
    ) -> BoxFuture<'_, Result<Option<StartedTurn>, RunHostError>>;

    /// Counts one step of `run_id`'s open turn, stopping the run at its step limit. Fails as the
    /// limit's stop fails.
    fn count_step(&self, run_id: RunId) -> BoxFuture<'_, Result<(), RunHostError>>;

    /// Ends a turn whose end moves no run; answers whether the end was written. A limit's
    /// interrupt the end hands again and fails is logged, never failed.
    fn record_turn_end(
        &self,
        run_id: RunId,
        turn_end: ProviderTurnEnd,
    ) -> BoxFuture<'_, Result<bool, RunHostError>>;

    /// Ends turn `turn_number` of `run_id` as the daemon writes it with no provider frame, moving
    /// no run; answers whether the end was written, an end the turn already holds kept. Fails as
    /// the run's read or the end's write fails.
    fn record_daemon_turn_end(
        &self,
        run_id: RunId,
        turn_number: SafeInt<1>,
        outcome: TurnOutcome,
    ) -> BoxFuture<'_, Result<bool, RunHostError>>;

    /// Records the output speed `run_id`'s process settled at. Fails as its write fails.
    fn record_settled_output_speed(
        &self,
        session_id: SessionId,
        run_id: RunId,
        state: ProviderOutputSpeedState,
    ) -> BoxFuture<'_, Result<(), RunHostError>>;

    /// Starts a turn the daemon or its provider starts on a session itself, as the session's own
    /// run, and answers the run. Fails with a boxed [`DaemonTurnHeld`] while the session's turn is
    /// held for another of its runs: writing nothing when the hold refuses the run, and with the
    /// run written and ended `stopped` with `turnTaken` when its turn's start was refused because
    /// a newer lead run took the session's turn. Fails as the run's start or the driver's start of
    /// its turn otherwise fails.
    fn start_daemon_turn(
        &self,
        request: DaemonTurnStartRequest,
    ) -> BoxFuture<'_, Result<RunId, RunHostError>>;

    /// Ends `run_id`'s turn, and the helpers beneath it, on the exit of the process that ran it,
    /// `process_exit` naming the provider whose process it was; a helper's own run ends as one its
    /// lead's process ended.
    fn end_turn_on_process_exit(
        &self,
        run_id: RunId,
        process_exit: ProviderProcessExit,
    ) -> BoxFuture<'_, Result<(), RunHostError>>;

    /// Ends `run_id`'s turn, and the helpers beneath it, as the daemon closed its session.
    fn end_turn_on_close(&self, run_id: RunId) -> BoxFuture<'_, Result<(), RunHostError>>;

    /// Ends `run_id`, a live run its driver answered still running on a resume, as a resume that
    /// found its turn gone ends it: by its stops, else interrupted as the restart cut it. A driver
    /// calls it once its provider shows the turn it owed the run never started; a run that ended
    /// meanwhile is left as it is. Fails as the run's read or its end's write fails.
    fn end_run_on_turn_gone(&self, run_id: RunId) -> BoxFuture<'_, Result<(), RunHostError>>;

    /// `session_id`'s stored leg, its newest binding with a conversation to resume, at rest as
    /// live; `None` for a session that never ran. Fails as its read fails.
    fn read_session_leg(
        &self,
        session_id: SessionId,
    ) -> BoxFuture<'_, Result<Option<RuntimeBinding>, RunHostError>>;

    /// Whether `run_id` reached its token limit, from the stop that reaches it until the run
    /// ends, past the hand of its interrupt, so its provider's next tool call can be denied.
    fn has_reached_token_limit(&self, run_id: RunId) -> bool;
}
