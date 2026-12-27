//! A turn the daemon or its provider starts on a session as the session's own run, as a driver
//! asks the run engine to start it, and the driver's step a start or an interrupt settles to.

use std::error::Error;

use futures::future::BoxFuture;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::provider::driver::capabilities::ExecutionPosture;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::id::SessionId;

/// A start returns the posture used for delivery. An interrupt just confirms it finished.
pub type DriverStep<Answer = ()> = BoxFuture<'static, Result<Answer, Box<dyn Error + Send + Sync>>>;

/// What the engine's `start_daemon_turn` needs: the session whose own run the turn is, the
/// account its process was admitted against, the posture it runs at, and the driver's start of
/// the turn.
pub struct DaemonTurnStartRequest {
    /// The session.
    pub session_id: SessionId,
    /// The provider the turn runs on.
    pub provider: ProviderId,
    /// The account the session's process was admitted against.
    pub admitted_provider_account_id: ProviderAccountId,
    /// The session's current level and roots, which the turn runs at like any run.
    pub execution_posture: ExecutionPosture,
    /// Whether the provider started the turn itself: its run opens while only queued or starting
    /// lead runs stand, which give it the turn, and takes over, in its `running` write, the lead
    /// messages waiting for an interrupted run. A turn the daemon starts waits for any queued lead
    /// run and for the continue of an interrupted run the session holds its turn for.
    pub is_provider_started: bool,
    /// Start on the requested provider under the new run's id. Bind the run and write its
    /// opening, returning the posture sent. A failure ends the run `failed`.
    pub start_turn: Box<dyn Fn(RunId, ProviderId) -> DriverStep<ExecutionPosture> + Send + Sync>,
    /// Ends the turn `start_turn` started under the run's id through the driver's interrupt, when
    /// the run's `running` write fails after it.
    pub interrupt_turn: Box<dyn Fn(RunId) -> DriverStep + Send + Sync>,
}
