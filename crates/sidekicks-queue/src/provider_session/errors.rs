//! Why a session's provider session was not opened, a run's binding not recorded, or a level or
//! mode not moved, and the refusal or fault each failure answers a caller with.

use std::error::Error;
use std::sync::Arc;

use serde_json::json;
use sidekicks_contracts::agent::tree::AgentTreeMember;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::provider::driver::length_limits::PROVIDER_FAILURE_DETAIL_MAX_LEN;
use sidekicks_contracts::provider::driver::recovery::RecoveryCondition;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::provider::tool_call::ToolCallId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::inspector::SessionAutoMemoryFailure;
use sidekicks_contracts::session::methods::SessionState;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_ipc::registry::HandlerError;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::run::posture::ExecutionPostureRejection;
use sidekicks_provider::runtime_binding::resume::RuntimeBindingNotResumable;
use sidekicks_provider::runtime_binding::store::RuntimeBindingStoreError;
use sidekicks_session::agent_tree::sweep::AgentTreeSweepError;
use sidekicks_session::changes::refuse_unchangeable_session;
use sidekicks_session::directory::lookups::SessionWriteError;
use sidekicks_session::run::agent::RunAgentReadError;
use sidekicks_session::run::binding_cursors::RunBindingCursorError;
use sidekicks_session::run::start_request::DaemonStopRefusal;
use sidekicks_std::port_registration::PortRegistrationError;
use sidekicks_store::database::connection::read_pool::DatabaseReadError;

use crate::provider_session::controls::NoticeWriteError;

/// Why a session's provider session was not opened, a run's binding not recorded, or a level or
/// mode not moved; nothing of an opening that failed is left live.
#[derive(Debug, thiserror::Error)]
pub enum ProviderSessionError {
    /// The session's opening could not be composed.
    #[error("the provider session of session {session_id} could not be composed")]
    Compose {
        /// The session.
        session_id: SessionId,
        /// Why.
        #[source]
        cause: Box<dyn Error + Send + Sync>,
    },
    /// The account the session's first run was admitted against could not be read.
    #[error(transparent)]
    AdmittedAccount(#[from] RunAgentReadError),
    /// The session's lead runs at no posture.
    #[error("the lead of session {session_id} runs at no posture")]
    NoPosture {
        /// The session.
        session_id: SessionId,
    },
    /// The provider's driver has recorded no capabilities yet, so no contract version.
    #[error("the driver of {} declares no contract version yet", .provider.as_str())]
    NoContractVersion {
        /// The provider.
        provider: ProviderId,
    },
    /// No driver answers the session's provider.
    #[error(transparent)]
    Provider(#[from] DomainError),
    /// The driver failed the create, the resume, the level or mode move, or the end of the turns a
    /// restart kept.
    #[error(transparent)]
    Driver(#[from] DriverError),
    /// The provider refused to resume the session's conversation.
    #[error(
        "the provider could not resume session {session_id} ({recovery_condition:?}): {failure}"
    )]
    ResumeRefused {
        /// The session.
        session_id: SessionId,
        /// The provider that refused.
        provider: ProviderId,
        /// Why the resume needs recovery.
        recovery_condition: RecoveryCondition,
        /// Why the resume failed, in the daemon's words.
        failure: String,
        /// The provider's own words, where it gave any.
        provider_failure_detail: Option<FreeFormText<PROVIDER_FAILURE_DETAIL_MAX_LEN>>,
    },
    /// The session's newest binding holds no conversation to resume.
    #[error(transparent)]
    NotResumable(#[from] RuntimeBindingNotResumable),
    /// The session closed, so no process opens for it.
    #[error("session {session_id} is closed")]
    Closed {
        /// The session.
        session_id: SessionId,
    },
    /// The session is being deleted, so no process opens for it.
    #[error("session {session_id} is being deleted")]
    BeingDeleted {
        /// The session.
        session_id: SessionId,
    },
    /// The daemon's stop has begun, so no provider process starts for the session.
    #[error("no process starts for session {session_id}")]
    DaemonStopping {
        /// The session.
        session_id: SessionId,
        /// The stop's refusal, which the run engine reads to leave a run whose start it refused
        /// unended.
        #[source]
        refusal: DaemonStopRefusal,
    },
    /// The session has no provider session open in this daemon.
    #[error("session {session_id} has no provider session open")]
    NotOpen {
        /// The session.
        session_id: SessionId,
    },
    /// The session has no conversation to run on.
    #[error("session {session_id} has no conversation to run on")]
    NoConversation {
        /// The session.
        session_id: SessionId,
    },
    /// Calls an undo's settle named are still open in the session's log after its provider
    /// answered, so the turns they were made in are not cut.
    #[error("session {session_id} still holds cut tool calls open after their settle")]
    HeldCallsOpen {
        /// The session.
        session_id: SessionId,
        /// The calls still open.
        tool_call_ids: Vec<ToolCallId>,
    },
    /// The binding or its cursor was not recorded.
    #[error(transparent)]
    Cursor(#[from] RunBindingCursorError),
    /// The runs a resume named were not settled as the provider answered for them, so its binding
    /// was not recorded.
    #[error("the runs the resume of session {session_id} named were not settled")]
    ResumedRuns {
        /// The session.
        session_id: SessionId,
        /// Why.
        #[source]
        cause: Box<dyn Error + Send + Sync>,
    },
    /// The orphaned answers of the session's held lead could not be read, or a continue mark of
    /// one could not be claimed.
    #[error("session {session_id}'s orphaned answers could not be read or claimed")]
    OrphanedAnswers {
        /// The session.
        session_id: SessionId,
        /// Why.
        #[source]
        cause: Box<dyn Error + Send + Sync>,
    },
    /// A relaunch that carried a held lead's continue failed, and a continue mark it claimed could
    /// not be given back, so the next continue misses that answer.
    #[error(
        "the relaunch of session {session_id} failed ({failed}), and a continue mark it claimed \
             could not be given back"
    )]
    ContinueNotReleased {
        /// The session.
        session_id: SessionId,
        /// Why the relaunch failed.
        failed: Box<ProviderSessionError>,
        /// Why the mark was not given back.
        #[source]
        released: Box<dyn Error + Send + Sync>,
    },
    /// A relaunch whose provider carried the held lead's continue failed after, on the daemon's
    /// side; the lead runs on with the person's answers, which stay claimed.
    #[error(
        "the relaunch of session {session_id} failed after its provider carried the held lead's \
             continue"
    )]
    AfterCarriedContinue {
        /// The session.
        session_id: SessionId,
        /// Why the relaunch failed.
        #[source]
        failed: Box<ProviderSessionError>,
    },
    /// A port the provider sessions call is not registered yet.
    #[error(transparent)]
    Port(#[from] PortRegistrationError),
    /// The binding of a process the driver opened was not recorded, and the process could not be
    /// closed.
    #[error(
        "the binding of session {session_id}'s process was not recorded ({recorded}), and the \
             process could not be closed"
    )]
    UnrecordedNotClosed {
        /// The session.
        session_id: SessionId,
        /// Why the binding was not recorded: its record failed, or the runs its resume named were
        /// not settled.
        recorded: Box<ProviderSessionError>,
        /// Why the close failed.
        #[source]
        closed: DriverError,
    },
    /// A fork an undo's cut moved the session onto, which the daemon did not record, still runs
    /// because its close failed, so no process opens for the session and nothing is handed to it.
    #[error("the unrecorded fork of session {session_id}'s undo could not be closed")]
    UnclosedFork {
        /// The session.
        session_id: SessionId,
        /// Why the close failed.
        #[source]
        closed: DriverError,
    },
    /// A start failed because the session's provider is missing, and the notice that says so was
    /// not posted: reading where the session runs failed, or the notice's write did not run.
    #[error(
        "the start of session {session_id} failed ({start}), and its provider-missing notice was \
             not posted"
    )]
    ProviderMissingNotPosted {
        /// The session.
        session_id: SessionId,
        /// Why the start failed: no driver answers the provider, or it is not installed.
        start: Box<ProviderSessionError>,
        /// Why the notice was not posted.
        #[source]
        posted: Box<dyn Error + Send + Sync>,
    },
    /// The session's leg could not be read.
    #[error(transparent)]
    Store(#[from] RuntimeBindingStoreError),
    /// The live helpers a provider move stops first could not be read, so the old process stays.
    #[error(transparent)]
    Sweep(#[from] AgentTreeSweepError),
    /// A live helper's stop failed, so the process its end would go unrecorded under stays and no
    /// process opens on the other provider.
    #[error("helpers of session {session_id} did not stop, so its process did not move")]
    HelpersNotStopped {
        /// The session.
        session_id: SessionId,
        /// Each helper whose stop failed.
        helpers: Vec<AgentTreeMember>,
    },
    /// The agent a run is for, or the binding it runs on now, could not be read.
    #[error("the agent of a run of session {session_id} could not be read")]
    RunAgent {
        /// The session.
        session_id: SessionId,
        /// Why.
        #[source]
        cause: RunAgentReadError,
    },
    /// The posture of the level the session was to move to did not resolve, or the folder it names
    /// is unavailable, so neither its process nor its record moved.
    #[error("the posture of the level session {session_id} was to move to was refused")]
    PostureRefused {
        /// The session.
        session_id: SessionId,
        /// Why the posture was refused.
        #[source]
        cause: ExecutionPostureRejection,
    },
    /// The git folder the posture of the session's level is built on could not be read.
    #[error("the git folder of session {session_id} could not be read")]
    GitFolder {
        /// The session.
        session_id: SessionId,
        /// Why.
        #[source]
        cause: Box<dyn Error + Send + Sync>,
    },
    /// The level the session moved to was not stored, and a process it runs moved back.
    #[error("the level session {session_id} moved to was not stored")]
    LevelNotStored {
        /// The session.
        session_id: SessionId,
        /// Why the store failed: a refusal for a session gone meanwhile or whose history takes no
        /// write, else a fault.
        #[source]
        cause: NoticeWriteError,
    },
    /// The level was not stored, and the process could not move back to the one stored.
    #[error(
        "the level session {session_id} moved to was not stored ({stored}), and its process \
             could not move back"
    )]
    LevelNotMovedBack {
        /// The session.
        session_id: SessionId,
        /// Why the store failed.
        stored: NoticeWriteError,
        /// Why the move back failed.
        #[source]
        moved_back: DriverError,
    },
    /// The mode the session moved to was not stored, and a process it runs moved back.
    #[error("the mode session {session_id} moved to was not stored")]
    ModeNotStored {
        /// The session.
        session_id: SessionId,
        /// Why the store failed: a refusal for a session gone meanwhile or whose history takes no
        /// write, else a fault.
        #[source]
        cause: NoticeWriteError,
    },
    /// The mode was not stored, and the process could not move back to the one stored.
    #[error(
        "the mode session {session_id} moved to was not stored ({stored}), and its process \
             could not move back"
    )]
    ModeNotMovedBack {
        /// The session.
        session_id: SessionId,
        /// Why the store failed.
        stored: NoticeWriteError,
        /// Why the move back failed.
        #[source]
        moved_back: DriverError,
    },
    /// The caller withdrew the press before any provider or storage mutation.
    #[error("Auto memory change canceled")]
    AutoMemoryCanceled,
    /// The saved preference did not reach the live process.
    #[error("the saved Auto memory choice did not reach session {session_id}")]
    AutoMemoryNotApplied {
        /// The session.
        session_id: SessionId,
        /// Why the running process missed the handoff.
        #[source]
        cause: DriverError,
    },
    /// The provider restored its previous switch after the store failed.
    #[error("the auto memory switch for session {session_id} was not stored")]
    AutoMemoryNotStored {
        /// The session.
        session_id: SessionId,
        /// Why the store failed.
        #[source]
        cause: SessionWriteError,
    },
    /// The store failed and the provider could not restore its switch.
    #[error(
        "the auto memory switch for session {session_id} was not stored ({stored}) or restored"
    )]
    AutoMemoryNotMovedBack {
        /// The session.
        session_id: SessionId,
        /// Why the store failed.
        stored: Box<SessionWriteError>,
        /// Why the move back failed.
        #[source]
        moved_back: DriverError,
    },
    /// SQLite refused a read, or a stored value does not read as its type.
    #[error("a read of the session's bindings, mode, level or kept schedules failed")]
    Read(#[from] rusqlite::Error),
    /// The read pool did not run a read.
    #[error("a read of the session's bindings, mode or level did not reach the database")]
    Pool(#[from] DatabaseReadError),
}

impl ProviderSessionError {
    /// The daemon stopped before the driver could start. The run stays open for recovery.
    pub(super) fn daemon_stopping(session_id: SessionId) -> Self {
        Self::DaemonStopping {
            session_id,
            refusal: DaemonStopRefusal,
        }
    }

    /// How a caller is answered for this failure, built by reference so a failure several callers
    /// share answers each alike: no driver for the session's provider answers its refusal, a
    /// driver's failure answers as the driver's own, a closed or purging session answers
    /// `session.alreadyClosed` or `session.changeRefused`, a level or mode store refused for a
    /// session gone meanwhile answers `session.notFound`, or by its history's own code while that
    /// is rebuilt or damaged, a level whose posture's folder does not resolve answers
    /// `workspace.rootUnavailable`, and anything else, a resume refused among them, is a fault.
    /// `underneath` makes the failure a fault, the posture refusal and a refusal that kept a
    /// failure of its own keep; every other refusal goes out bare.
    pub fn answer(&self, underneath: impl Fn() -> Box<dyn Error + Send + Sync>) -> HandlerError {
        let refusal = match self {
            Self::Provider(refusal)
            | Self::AutoMemoryNotStored {
                cause: SessionWriteError::Refused(refusal),
                ..
            } => refusal.copy_with_source(underneath),
            Self::LevelNotStored {
                cause: NoticeWriteError::Refused(refusal),
                ..
            }
            | Self::ModeNotStored {
                cause: NoticeWriteError::Refused(refusal),
                ..
            } => refusal.copy_with_source(underneath),
            Self::AutoMemoryCanceled => return HandlerError::Canceled,
            Self::AutoMemoryNotApplied {session_id, ..} => DomainError::new(
                "The Auto memory choice was saved but did not reach the live session.",
                RefusalCode::SessionChangeRefused,
            ).with_detail(json!({"sessionId":session_id, "reason":SessionAutoMemoryFailure::MemoryHandoffFailed}))
             .with_source(underneath()),
            Self::AutoMemoryNotMovedBack {session_id, ..} => DomainError::new(
                "Auto memory could not be saved or restored.",
                RefusalCode::SessionChangeRefused,
            ).with_detail(json!({"sessionId":session_id, "reason":SessionAutoMemoryFailure::MemoryRestoreUnconfirmed}))
             .with_source(underneath()),
            Self::Driver(driver) => return driver.copy_with_source(underneath).into(),
            Self::Closed { session_id } => {
                unchangeable_session_refusal(session_id, SessionState::Closed)
            }
            Self::BeingDeleted { session_id } => {
                unchangeable_session_refusal(session_id, SessionState::PurgeRequested)
            }
            Self::PostureRefused { session_id, .. } => {
                posture_refusal(session_id).with_source(underneath())
            }
            Self::Compose { .. }
            | Self::GitFolder { .. }
            | Self::AdmittedAccount(_)
            | Self::NoPosture { .. }
            | Self::NoContractVersion { .. }
            | Self::ResumeRefused { .. }
            | Self::NotResumable(_)
            | Self::DaemonStopping { .. }
            | Self::NotOpen { .. }
            | Self::HeldCallsOpen { .. }
            | Self::NoConversation { .. }
            | Self::Cursor(_)
            | Self::ResumedRuns { .. }
            | Self::OrphanedAnswers { .. }
            | Self::ContinueNotReleased { .. }
            | Self::AfterCarriedContinue { .. }
            | Self::Port(_)
            | Self::UnrecordedNotClosed { .. }
            | Self::UnclosedFork { .. }
            | Self::ProviderMissingNotPosted { .. }
            | Self::Store(_)
            | Self::Sweep(_)
            | Self::HelpersNotStopped { .. }
            | Self::RunAgent { .. }
            | Self::LevelNotStored {
                cause: NoticeWriteError::Emit(_),
                ..
            }
            | Self::LevelNotMovedBack { .. }
            | Self::ModeNotStored {
                cause: NoticeWriteError::Emit(_),
                ..
            }
            | Self::ModeNotMovedBack { .. }
            | Self::AutoMemoryNotStored {
                cause: SessionWriteError::Write(_),
                ..
            }
            | Self::Read(_)
            | Self::Pool(_) => return HandlerError::Internal(underneath()),
        };
        HandlerError::Refused(refusal)
    }
}

impl From<ProviderSessionError> for HandlerError {
    /// Answered as [`ProviderSessionError::answer`] answers it, the failure kept as its source
    /// wherever that answer keeps one.
    fn from(error: ProviderSessionError) -> Self {
        let failure = Arc::new(error);
        failure.answer(|| -> Box<dyn Error + Send + Sync> { Box::new(Arc::clone(&failure)) })
    }
}

// The refusal a closed or purging session answers a control with.
fn unchangeable_session_refusal(session_id: &SessionId, state: SessionState) -> DomainError {
    refuse_unchangeable_session(session_id, state)
        .expect_err("a closed or purging session takes no change")
}

// The refusal a level move answers whose posture's folder no longer resolves; its message names
// no path, since a refusal can reach a remote caller.
fn posture_refusal(session_id: &SessionId) -> DomainError {
    DomainError::new(
        "The folder this level lets the session write to is unreachable, so the level did not \
         move.",
        RefusalCode::WorkspaceRootUnavailable,
    )
    .with_detail(json!({ "sessionId": session_id }))
}
