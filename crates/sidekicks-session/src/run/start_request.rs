//! What the run engine is handed to start a send's run with its admitted item, and to continue an
//! interrupted run on the next message its queue admits. A start and a continue share how the
//! run's turn reaches the driver.

use std::error::Error;

use sidekicks_contracts::agent::definition::binding::ProviderToken;
use sidekicks_contracts::provider::driver::capabilities::ExecutionPosture;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::repo::mount::WorkspaceId;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::queue::MessageContent;
use sidekicks_provider::run::start_request::DriverStep;
use sidekicks_workspace::run_setup_gates::ParentRun;

use super::engine::errors::RunEngineError;
use super::state_change::RunWriteCompanions;

type Opening<'a> = Box<dyn FnOnce(Option<&RunEngineError>) -> RunWriteCompanions + Send + 'a>;

/// The queue work that commits with the run after a driver attempt.
pub enum RunningCompanions<'attempt> {
    /// Only a running provider turn takes over the previous lead's waiting messages.
    TakeOver,
    /// An opening settles with the run. The argument is the error if delivery failed.
    Opening(Opening<'attempt>),
}

/// The caller withdrew an opening before the provider accepted any input.
#[derive(Debug, thiserror::Error)]
#[error("the opening was withdrawn before delivery")]
pub struct OpeningWithdrawn;

impl OpeningWithdrawn {
    /// Only an unsubmitted opening may stop quietly instead of recording a provider failure.
    pub fn caused(error: &RunEngineError) -> bool {
        matches!(error, RunEngineError::Driver { source, .. } if source.is::<Self>())
    }
}

/// The driver accepted the opening before a later step of the start failed.
#[derive(Debug, thiserror::Error)]
#[error("the provider took the opening but completing the start failed")]
pub struct AfterDelivery(#[source] pub Box<dyn Error + Send + Sync>);

/// What a run's start and its continue both take: the run, the workspace its send bound, the
/// posture requested, and the driver's start and interrupt of the run's turn.
pub struct RunTurnStart {
    /// The run.
    pub run_id: RunId,
    /// The workspace the send bound the run to; absent where none was named.
    pub workspace_id: Option<WorkspaceId>,
    /// The run whose checkout this turn inherits, for a workflow step.
    pub parent_run: Option<ParentRun>,
    /// The posture requested for the turn, checked by the setup gate.
    pub execution_posture: ExecutionPosture,
    /// Starts the turn after the gates and returns the resolved posture actually sent.
    /// Opening the provider may have changed it since admission.
    pub start_driver: Box<dyn Fn() -> DriverStep<ExecutionPosture> + Send + Sync>,
    /// Ends the turn `start_driver` started through the driver's interrupt, when the run's
    /// `running` write fails after it, so no turn runs on for a run that cannot record it.
    pub interrupt_driver: Box<dyn Fn() -> DriverStep + Send + Sync>,
}

/// What the engine's `start_run` needs beside the run's turn start: the item the queue admitted,
/// the provider the run runs on, the output speed it starts at, and what its `running`
/// write carries.
pub struct RunStartRequest<'attempt> {
    /// The run and how its turn reaches the driver.
    pub turn: RunTurnStart,
    /// The words of the item that starts the run, a message's or a plan message's; absent for a
    /// review and on a turn the daemon or its provider starts on a session.
    pub opening_words: Option<MessageContent>,
    /// The provider the run runs on; its settled output speed is read against this one's standard.
    pub provider: ProviderId,
    /// The output speed the run starts at, held until its provider reports the speed settled.
    pub output_speed: Option<ProviderToken>,
    /// Builds the queue changes for the driver's answer.
    pub running_companions: Option<RunningCompanions<'attempt>>,
}

/// A driver step refused because the daemon's stop has begun. The engine's start leaves a run
/// whose driver step fails with it among its causes `starting`, for the settle of the runs the
/// stop or the next start finds live, since the stop is no failure of the run.
#[derive(Debug, thiserror::Error)]
#[error("the background service is stopping")]
pub struct DaemonStopRefusal;

impl DaemonStopRefusal {
    /// Whether the daemon's stop refused a driver step, wherever among `error`'s causes it sits.
    pub fn is_among_causes(error: &(dyn Error + 'static)) -> bool {
        std::iter::successors(Some(error), |&cause| cause.source()).any(<dyn Error>::is::<Self>)
    }
}

/// What the engine's `continue_run` needs: the run's turn start and the item the queue admitted
/// to continue it, which a press of `Continue` with nothing waiting sends as the person's word. A
/// continue keeps the provider its run ran on.
pub struct RunContinueRequest {
    /// The run and how its next turn reaches the driver.
    pub turn: RunTurnStart,
    /// The words of the message that continues the run; absent for a message of files alone.
    pub opening_words: Option<MessageContent>,
}
