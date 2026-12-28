//! The interventions service's failures: a dispatch's, which its row records, and the service's
//! own, which answers the caller.

use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::intervention::{InterventionId, InterventionState, InterventionType};
use sidekicks_contracts::wire::text::TextError;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_ipc::registry::HandlerError;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::error_causes::read_provider_failure_words;
use sidekicks_std::error_description::describe_error;
use sidekicks_std::settle_all::SettleFailures;
use sidekicks_store::database::connection::read_pool::DatabaseReadError;
use sidekicks_store::events::session::appender::{SessionEventAppendError, SessionEventDraftError};

use crate::driver_resolution::LiveRunDriverError;
use crate::interventions::interrupt_queue::InterruptQueueError;
use crate::run::engine::errors::RunEngineError;

/// Why a dispatch threw or could not run; its row moves to `failed` with a refusal's code, else
/// its description.
#[derive(Debug, thiserror::Error)]
pub enum DispatchError {
    /// A refusal with a code: the run has no row.
    #[error(transparent)]
    Refused(#[from] DomainError),
    /// The run's driver was not resolved: the live run has no binding, or no driver answers its
    /// provider (`provider.notFound`).
    #[error(transparent)]
    NoDriver(#[from] LiveRunDriverError),
    /// The driver failed.
    #[error(transparent)]
    Driver(DriverError),
    /// The run engine's route or read failed.
    #[error(transparent)]
    Engine(RunEngineError),
    /// The retry's refusal gave a reason that is no machine-readable cause.
    #[error("the retry's refusal gave a reason that cannot be recorded")]
    RejectionReason(#[source] TextError),
    /// The requested run ended and continued before dispatch. Its new turn owns its own stop.
    #[error("the run ended and was continued before the dispatch")]
    RunContinued,
}

impl From<rusqlite::Error> for DispatchError {
    /// A read the run engine would have made, kept whole as its failure.
    fn from(error: rusqlite::Error) -> Self {
        Self::Engine(error.into())
    }
}

impl From<DatabaseReadError> for DispatchError {
    /// A read the pool did not run, kept whole as the run engine's failure.
    fn from(error: DatabaseReadError) -> Self {
        Self::Engine(error.into())
    }
}

impl From<RunEngineError> for DispatchError {
    /// A refusal keeps its code; any other engine failure is kept whole.
    fn from(error: RunEngineError) -> Self {
        match error {
            RunEngineError::Refused(refusal) => Self::Refused(refusal.into()),
            RunEngineError::Provider(refusal) => Self::Refused(refusal),
            error @ (RunEngineError::Change { .. }
            | RunEngineError::Released { .. }
            | RunEngineError::Gate { .. }
            | RunEngineError::NoSessionPosture { .. }
            | RunEngineError::NoResolvedPosture { .. }
            | RunEngineError::Driver { .. }
            | RunEngineError::LimitInterrupterGone { .. }
            | RunEngineError::LimitInterrupt { .. }
            | RunEngineError::InterruptRelease { .. }
            | RunEngineError::DaemonTurn { .. }
            | RunEngineError::Agent { .. }
            | RunEngineError::Draft { .. }
            | RunEngineError::Append { .. }
            | RunEngineError::Read { .. }
            | RunEngineError::Pool { .. }
            | RunEngineError::Standing { .. }
            | RunEngineError::Several { .. }) => Self::Engine(error),
        }
    }
}

/// Why the service did not answer an intervention; what each step wrote before the failure is
/// kept.
#[derive(Debug, thiserror::Error)]
pub enum InterventionError {
    /// A refusal with a code: an unknown run, or a reused key with another request.
    #[error(transparent)]
    Refused(DomainError),
    /// The insert was refused on a spent key, and the row saved under it cannot be read back.
    #[error("the intervention saved under key {key} on run {run_id} cannot be read back")]
    Unsaved {
        /// The run.
        run_id: RunId,
        /// The spent key.
        key: String,
    },
    /// A row another write settled first cannot be read back.
    #[error("intervention {intervention_id} cannot be read back")]
    Unread {
        /// The intervention.
        intervention_id: InterventionId,
    },
    /// A rejected or failed row holds no reason.
    #[error(
        "intervention {intervention_id} ended {} with no reason",
        <&'static str>::from(*.state)
    )]
    Unreasoned {
        /// The intervention.
        intervention_id: InterventionId,
        /// Its state.
        state: InterventionState,
    },
    /// An intervention's event breaks a check of its type.
    #[error("the intervention's event could not be drafted")]
    Draft(#[from] SessionEventDraftError),
    /// The event log did not keep a step's write.
    #[error("the intervention's step was not recorded")]
    Append(#[from] SessionEventAppendError),
    /// A read or the run's end failed.
    #[error(transparent)]
    Engine(#[from] RunEngineError),
    /// The run queue's part in an interrupt failed.
    #[error("the run queue failed its part in the interrupt")]
    Queue(#[source] InterruptQueueError),
    /// The run's driver was not resolved: the live run has no binding, or no driver answers its
    /// provider (`provider.notFound`).
    #[error(transparent)]
    NoDriver(#[from] LiveRunDriverError),
    /// The dispatch threw, and the write recording its failure did not land.
    #[error(
        "intervention {intervention_id} failed in dispatch ({}), and recording it failed too",
        describe_error(dispatch)
    )]
    Unrecorded {
        /// The intervention.
        intervention_id: InterventionId,
        /// What the dispatch threw.
        dispatch: Box<DispatchError>,
        /// Why the failure was not recorded.
        #[source]
        record: SessionEventAppendError,
    },
    /// The daemon's own interrupt for an undo did not end the run's turn: its row ended in
    /// `state`, degraded, failed or expired, or stayed `accepted` with the provider's answer
    /// outstanding, with what its dispatch threw where it threw. The caller does not cut.
    #[error(
        "intervention {intervention_id} ended {} without ending the run's turn",
        <&'static str>::from(*.state)
    )]
    TurnNotEnded {
        /// The intervention.
        intervention_id: InterventionId,
        /// The state its row reached.
        state: InterventionState,
        /// What the dispatch threw, where it threw.
        #[source]
        dispatch: Option<Box<DispatchError>>,
    },
    /// A step failed and so did the release of the queue's hold after it, both kept.
    #[error(transparent)]
    Several(Box<SettleFailures<InterventionError>>),
}

impl From<rusqlite::Error> for InterventionError {
    /// A read the run engine would have made, kept whole as its failure.
    fn from(error: rusqlite::Error) -> Self {
        Self::Engine(error.into())
    }
}

impl From<DatabaseReadError> for InterventionError {
    /// A read the pool did not run, kept whole as the run engine's failure.
    fn from(error: DatabaseReadError) -> Self {
        Self::Engine(error.into())
    }
}

impl From<InterventionError> for HandlerError {
    /// A refusal answers by its code, the run engine's included (an unknown run); the rest are
    /// faults in the daemon, since a dispatch that threw answers its row `failed` rather than
    /// failing the call.
    fn from(error: InterventionError) -> Self {
        match error {
            InterventionError::Refused(refusal)
            | InterventionError::NoDriver(LiveRunDriverError::ProviderNotFound(refusal)) => {
                Self::Refused(refusal)
            }
            InterventionError::Engine(RunEngineError::Provider(refusal)) => Self::Refused(refusal),
            InterventionError::Engine(RunEngineError::Refused(refusal)) => {
                Self::Refused(refusal.into())
            }
            fault @ (InterventionError::Unsaved { .. }
            | InterventionError::Unread { .. }
            | InterventionError::Unreasoned { .. }
            | InterventionError::Draft(_)
            | InterventionError::Append(_)
            | InterventionError::Engine(
                RunEngineError::Change(_)
                | RunEngineError::Released(_)
                | RunEngineError::Gate { .. }
                | RunEngineError::NoSessionPosture { .. }
                | RunEngineError::NoResolvedPosture { .. }
                | RunEngineError::Driver { .. }
                | RunEngineError::LimitInterrupterGone { .. }
                | RunEngineError::LimitInterrupt { .. }
                | RunEngineError::InterruptRelease { .. }
                | RunEngineError::DaemonTurn(_)
                | RunEngineError::Agent(_)
                | RunEngineError::Draft(_)
                | RunEngineError::Append(_)
                | RunEngineError::Read(_)
                | RunEngineError::Pool(_)
                | RunEngineError::Standing(_)
                | RunEngineError::Several(_),
            )
            | InterventionError::Queue(_)
            | InterventionError::NoDriver(LiveRunDriverError::Unbound { .. })
            | InterventionError::Unrecorded { .. }
            | InterventionError::TurnNotEnded { .. }
            | InterventionError::Several(_)) => Self::Internal(Box::new(fault)),
        }
    }
}

/// A retry's receipt is shown in the conversation. Keep process diagnostics in the log.
pub(super) fn failure_text_of(error: &DispatchError, intervention: InterventionType) -> String {
    if intervention == InterventionType::FasterModelRetry {
        if let Some(words) = read_provider_failure_words(error) {
            return words.as_str().to_owned();
        }
        return match error {
            DispatchError::Refused(refusal) => refusal.code.as_str().to_owned(),
            DispatchError::Driver(DriverError::Refused(refusal)) => {
                refusal.code.as_str().to_owned()
            }
            DispatchError::NoDriver(_) => "The provider is unavailable.".to_owned(),
            DispatchError::Driver(_)
            | DispatchError::Engine(_)
            | DispatchError::RejectionReason(_)
            | DispatchError::RunContinued => "The provider could not retry this turn.".to_owned(),
        };
    }
    match error {
        DispatchError::Refused(refusal)
        | DispatchError::NoDriver(LiveRunDriverError::ProviderNotFound(refusal)) => {
            refusal.code.as_str().to_owned()
        }
        DispatchError::Driver(driver) => driver_failure_text(driver),
        DispatchError::NoDriver(LiveRunDriverError::Unbound { .. })
        | DispatchError::Engine(_)
        | DispatchError::RejectionReason(_)
        | DispatchError::RunContinued => describe_error(error),
    }
}

/// What a driver's failure records: a refusal's code, an unanswered request's refusal's code,
/// else its description.
pub(crate) fn driver_failure_text(error: &DriverError) -> String {
    match error {
        DriverError::Refused(refusal) => refusal.code.as_str().to_owned(),
        DriverError::Unanswered(unanswered) => unanswered.refusal.code.as_str().to_owned(),
        DriverError::SteerTurnEnded(_)
        | DriverError::RunRefused(_)
        | DriverError::CapabilityProbe(_)
        | DriverError::ExecutableUnresolvable(_)
        | DriverError::ModelCatalogUnreadable(_)
        | DriverError::ProviderAxisInvalid(_)
        | DriverError::RuleNotKept(_)
        | DriverError::SkillNotListed(_)
        | DriverError::NoPersonServerEntry(_)
        | DriverError::SignInFailed(_)
        | DriverError::SessionTurnInFlight { .. }
        | DriverError::Internal(_) => describe_error(error),
    }
}
