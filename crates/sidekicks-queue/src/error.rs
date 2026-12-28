//! Why a call on the run queue failed: a refusal the caller reads by its code, or a fault inside
//! the daemon, every cause kept.

use std::error::Error;
use std::iter::successors;
use std::sync::Arc;

use serde_json::json;
use sidekicks_contracts::event::session::SessionEventReadError;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::run::id::RunId;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_ipc::registry::HandlerError;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_session::agent_tree::controls::ChildRunControlError;
use sidekicks_session::driver_resolution::LiveRunDriverError;
use sidekicks_session::idle_sleep::IdleSleepError;
use sidekicks_session::queue_store::summary::QueueItemSummaryReadError;
use sidekicks_session::run::agent::RunAgentReadError;
use sidekicks_session::run::engine::errors::RunEngineError;
use sidekicks_session::run::refusals::RunRefusal;
use sidekicks_std::cleanup_failures::CleanupFailures;
use sidekicks_std::port_registration::PortRegistrationError;
use sidekicks_store::database::connection::read_pool::DatabaseReadError;
use sidekicks_store::database::writer::WriteError;
use sidekicks_store::events::log_service::EventAppendError;
use sidekicks_store::events::log_service::admission::AppendCancellation;
use sidekicks_store::events::session::appender::SessionEventAppendError;
use sidekicks_store::events::session::read::SessionLogReadError;
use sidekicks_workspace::lost_folder::LostFolderError;

use crate::delivery::DeliveryError;
use crate::memory_gate::MemoryAdmissionError;
use crate::provider_session::errors::ProviderSessionError;
use crate::recorder::QueueRecordError;
use crate::service::undo::ConversationCutError;

/// Why a run queue call, or the work it runs on its own, failed.
#[derive(Debug, thiserror::Error)]
pub enum QueueError {
    /// A refusal the caller reads by its code.
    #[error(transparent)]
    Refused(#[from] DomainError),
    /// SQLite refused a read, or a stored value does not read as its type.
    #[error("the run queue's read failed")]
    Read(#[from] rusqlite::Error),
    /// The read pool did not run a read.
    #[error("the run queue's read did not reach the database")]
    Pool(#[from] DatabaseReadError),
    /// A read of a session's log failed.
    #[error("the session's log could not be read")]
    EventRead(#[from] SessionLogReadError),
    /// A stored event does not read as its type.
    #[error("a stored session event does not read as its type")]
    EventParse(#[from] SessionEventReadError),
    /// A hand, a withdraw or a settle of the delivery failed.
    #[error(transparent)]
    Delivery(#[from] DeliveryError),
    /// A write no queue event records was refused or not kept.
    #[error("the run queue's write was not kept")]
    Write(#[from] WriteError),
    /// A queue change was not recorded.
    #[error(transparent)]
    Record(#[from] QueueRecordError),
    /// The run engine refused or failed a run's change.
    #[error(transparent)]
    Engine(#[from] RunEngineError),
    /// The session's provider session was not opened, or a run's binding not recorded.
    #[error(transparent)]
    ProviderSession(#[from] ProviderSessionError),
    /// A driver refused or failed a call.
    #[error(transparent)]
    Driver(DriverError),
    /// The driver of a live run was not found.
    #[error(transparent)]
    RunDriver(#[from] LiveRunDriverError),
    /// The session's lead could not be read.
    #[error(transparent)]
    Agent(#[from] RunAgentReadError),
    /// The helper's session or run could not be reached.
    #[error(transparent)]
    Child(Box<ChildRunControlError>),
    /// An independent agent could not start its provider turn.
    #[error("the sidekick could not start")]
    AgentStart(#[source] Box<dyn Error + Send + Sync>),
    /// A pending switch could not be read, sent or settled.
    #[error("the agent's provider switch failed")]
    Switch(#[source] Box<dyn Error + Send + Sync>),
    /// A run's place at the memory gate refused what was asked of it.
    #[error(transparent)]
    Gate(#[from] MemoryAdmissionError),
    /// A session's drain ended before it answered the read of the session's waiting messages asked
    /// of it, which only a drain that panicked does.
    #[error("the session's drain ended before it answered")]
    DrainEnded,
    /// The original order must stand until the provider's receipt or the interrupt settles.
    #[error("the queue is still settling run {0}")]
    SettlementPending(RunId),
    /// The caller canceled or lost authority before dispatch.
    #[error("the queue request was canceled")]
    Canceled,
    /// The queue stopped before a driver's call it was asked to run.
    #[error("the run queue has stopped")]
    Stopped,
    /// A port the queue reads through is not registered yet.
    #[error(transparent)]
    Port(#[from] PortRegistrationError),
    /// The idle sleep could not hold the session's process up for a compaction.
    #[error("the session's process could not be held up for the compaction")]
    NotAwake(#[source] Arc<IdleSleepError>),
    /// A queue's items could not be read as their rows, with their messages' files.
    #[error("the queue's rows could not be read")]
    Summaries(#[from] QueueItemSummaryReadError),
    /// A send's session has lost its working folder, or the check could not read whether it has.
    #[error(transparent)]
    LostFolder(#[from] LostFolderError),
    /// The person's messages of a turn too long for the context window could not be read.
    #[error("the messages of a turn too long for the context window could not be read")]
    RefusedTurn(#[source] Box<ConversationCutError>),
    /// A change failed, and putting back what it had taken failed too; each failure is kept.
    #[error(transparent)]
    Unsettled(Box<CleanupFailures<QueueError>>),
}

impl QueueError {
    /// Refuse further dispatch preparation when the original caller has left.
    pub(crate) fn check_admission(cancel: Option<&AppendCancellation>) -> Result<(), Self> {
        if cancel.is_some_and(AppendCancellation::is_canceled) {
            return Err(Self::Canceled);
        }
        Ok(())
    }

    /// The original caller lost authority before the writer accepted this send.
    pub fn is_canceled(&self) -> bool {
        matches!(
            self,
            Self::Canceled
                | Self::Record(QueueRecordError::Append(SessionEventAppendError::Append(
                    EventAppendError::Canceled
                )))
        )
    }
}

impl From<RunRefusal> for QueueError {
    fn from(refusal: RunRefusal) -> Self {
        Self::Engine(refusal.into())
    }
}

impl From<DriverError> for QueueError {
    /// A selection may disappear between queue admission and the provider's first write.
    fn from(error: DriverError) -> Self {
        match error {
            DriverError::SkillNotListed(pick) => {
                Self::Refused(crate::refusals::skill_not_listed(&pick))
            }
            other => Self::Driver(other),
        }
    }
}

impl From<QueueError> for HandlerError {
    /// A refusal answers the call by its code, a driver's as `driver_failure_answer` says, and a
    /// process the idle sleep could not hold up or wake as `not_awake_answer` says; anything else
    /// is a fault inside the daemon.
    fn from(error: QueueError) -> Self {
        match error {
            QueueError::Canceled => Self::Canceled,
            QueueError::Refused(refusal) => Self::Refused(refusal),
            QueueError::Child(error) => (*error).into(),
            QueueError::Driver(driver) => driver_failure_answer(driver),
            QueueError::RunDriver(run_driver) => run_driver.into(),
            QueueError::ProviderSession(provider_session) => provider_session.into(),
            QueueError::NotAwake(failure) => not_awake_answer(&failure),
            QueueError::LostFolder(lost_folder) => lost_folder.into(),
            QueueError::Unsettled(failures) => {
                let (failure, put_backs, operation) = failures.into_parts();
                for put_back in &put_backs {
                    tracing::error!(
                        error = put_back as &(dyn Error + 'static),
                        "putting back what {operation} had taken failed"
                    );
                }
                failure.into()
            }
            fault @ (QueueError::Read(_)
            | QueueError::Pool(_)
            | QueueError::EventRead(_)
            | QueueError::EventParse(_)
            | QueueError::Delivery(_)
            | QueueError::Write(_)
            | QueueError::Record(_)
            | QueueError::Engine(_)
            | QueueError::Agent(_)
            | QueueError::AgentStart(_)
            | QueueError::Switch(_)
            | QueueError::Gate(_)
            | QueueError::DrainEnded
            | QueueError::SettlementPending(_)
            | QueueError::Stopped
            | QueueError::Port(_)
            | QueueError::Summaries(_)
            | QueueError::RefusedTurn(_)) => {
                wake_failure_answer(&fault).unwrap_or_else(|| Self::Internal(Box::new(fault)))
            }
        }
    }
}

/// What a driver's failure answers: one that failed to wake the session's process as
/// `not_awake_answer` says, any other as the driver's own.
pub fn driver_failure_answer(driver: DriverError) -> HandlerError {
    wake_failure_answer(&driver).unwrap_or_else(|| driver.into())
}

/// The answer of a failure whose causes hold a failed wake of the session's process, as
/// `not_awake_answer` gives it; `None` when none of them is one.
pub fn wake_failure_answer(failure: &(dyn Error + 'static)) -> Option<HandlerError> {
    successors(Some(failure), |&cause| cause.source())
        .find_map(|cause| cause.downcast_ref::<Arc<IdleSleepError>>())
        .map(not_awake_answer)
}

// What a failed wake or hold of the session's process answers: the idle sleep's refusal as
// itself, a driver's failure as the driver's own, a process its resume did not bring up as that
// resume's failure answers everywhere, one the provider left asleep or the daemon's stop left
// down as a bare `provider.unavailable`, and a failed read or write of the idle sleep's own as a
// fault in the daemon. A fault, and a refusal whose own answer keeps a failure, keep the shared
// one.
fn not_awake_answer(failure: &Arc<IdleSleepError>) -> HandlerError {
    let underneath = || -> Box<dyn Error + Send + Sync> { Box::new(Arc::clone(failure)) };
    match &**failure {
        IdleSleepError::Refused(refusal) => {
            HandlerError::Refused(refusal.copy_with_source(underneath))
        }
        IdleSleepError::Driver(driver) => driver.copy_with_source(underneath).into(),
        IdleSleepError::ProcessNotWoken { cause, .. } => {
            match cause.downcast_ref::<ProviderSessionError>() {
                Some(not_woken) => not_woken.answer(underneath),
                None => HandlerError::Internal(underneath()),
            }
        }
        IdleSleepError::NotWoken { session_id } | IdleSleepError::WakeAbandoned { session_id } => {
            HandlerError::Refused(
                DomainError::new(
                    "The provider's process could not be woken",
                    RefusalCode::ProviderUnavailable,
                )
                .with_detail(json!({ "sessionId": session_id })),
            )
        }
        IdleSleepError::Database(_)
        | IdleSleepError::Pool(_)
        | IdleSleepError::Write(_)
        | IdleSleepError::Schedule(_) => HandlerError::Internal(underneath()),
    }
}
