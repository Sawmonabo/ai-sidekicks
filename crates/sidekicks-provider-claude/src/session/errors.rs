//! The errors a Claude session raises, the refusal each reaches a caller as, the recovery
//! condition a failure leaves the session in, and the record of a failure no caller hears.

use std::error::Error;
use std::io;

use serde_json::{Value, json};
use sidekicks_contracts::agent::definition::AgentId;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_provider::driver::capabilities::DriverCapabilityFlag;
use sidekicks_provider::driver::command_sandbox::{SandboxRefusal, sandbox_not_offered};
use sidekicks_provider::driver::contract::error::{
    DriverError, PROVIDER_CAPABILITY_UNSUPPORTED_MESSAGE, session_turn_in_flight_refusal,
};
use sidekicks_provider::driver::diagnostics::{
    DriverDiagnosticKind, DriverDiagnosticRecord, emit_driver_diagnostic,
};
use sidekicks_provider::driver::error_causes::{
    ProviderAxis, ProviderAxisInvalid, ProviderFailureWords, RequestUnanswered,
    incompatible_handshake, provider_failure_refusal, read_provider_failure_words,
};
use sidekicks_provider::driver::registry::provider_capability_refused;
use sidekicks_std::error_description::describe_error;

use crate::DESCRIPTOR;
use crate::capability_probe::UNSUPPORTED_REQUEST;
use crate::session::transport::control::ClaudeControlSubtype;

/// Why the driver cannot carry out a session or run operation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ClaudeSessionUnavailableReason {
    /// No live session is bound to the session.
    NoLiveSession,
    /// No live session is bound to the run.
    NoLiveRun,
    /// The run's turn is already dispatched and has not settled.
    RunAlreadyDispatched,
    /// Another run's turn is still in flight on the session.
    SessionTurnInFlight,
    /// The run's execution posture differs from the one the session was spawned with.
    ExecutionPostureMismatch,
    /// The independent agent's prepared root or memory storage changed.
    AgentFolderChanged,
    /// The run requires schema-constrained output and the session was spawned without a schema.
    OutputSchemaUnbound,
    /// The run's output schema differs from the one the session was spawned with.
    OutputSchemaMismatch,
    /// Two resolvers name different provider accounts for the session.
    ProviderAccountAmbiguous,
    /// The process exited before it answered.
    ProcessExited,
    /// The session holds no execution posture, so a turn the daemon starts has no level to run at.
    ExecutionPostureAbsent,
    /// The installed Claude Code lists no code-review skill for the session.
    ReviewSkillAbsent,
    /// The session's Claude Code process lists no such command.
    CommandAbsent,
    /// A folder the session's commands are kept from could not be resolved, so no process starts
    /// with it unprotected.
    CredentialFolderUnresolvable,
}

/// Which state holds a session's slot when a create or resume is refused, since a second process
/// would orphan the first; a resume waits out a bring-up, a close or work at rest in flight
/// instead.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ClaudeSessionSlotState {
    /// A create or resume is in flight.
    Establishing,
    /// Work on the conversation at rest, such as a rename, holds the slot.
    Resting,
    /// A live session holds the slot.
    Live,
    /// The session is still being torn down.
    Closing,
    /// The session's process refused to end; a close must take it down first.
    Quarantined,
}

/// Why a control request got no answer once anything of it was written.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ClaudeUnansweredCause {
    /// Its deadline passed.
    Deadline,
    /// A reply arrived without a usable outcome.
    MalformedReply,
    /// The process exited.
    ProcessExited,
    /// Its write failed after some bytes, so the process may have read it whole.
    WriteCut,
}

/// A failure of a Claude session, keeping its cause; `DriverError::from` turns each into the
/// refusal a client reads or an internal failure.
#[derive(Debug, thiserror::Error)]
pub(crate) enum ClaudeSessionError {
    /// The driver cannot carry out the operation now.
    #[error("{}{}", .reason.message(), detail_suffix(.detail.as_deref()))]
    Unavailable {
        /// Why.
        reason: ClaudeSessionUnavailableReason,
        /// More words, where the failure has them.
        detail: Option<String>,
        /// The session, where the operation names one.
        session_id: Option<SessionId>,
        /// The run, where the operation names one.
        run_id: Option<RunId>,
    },
    /// Nothing of a write reached the process: its input refused the first byte.
    #[error("nothing could be written to the Claude Code process")]
    InputUnwritable(#[source] io::Error),
    /// A control request went out and no answer came, so the process may still act on it.
    #[error("the Claude Code process did not answer the {} request", .subtype.as_str())]
    Unanswered {
        /// The request.
        subtype: ClaudeControlSubtype,
        /// Why no answer came.
        cause: ClaudeUnansweredCause,
    },
    /// Claude Code refused a control request.
    #[error("the Claude CLI refused the {} control request: {provider_error}", .subtype.as_str())]
    ControlRequestRefused {
        /// The request.
        subtype: ClaudeControlSubtype,
        /// Claude Code's words.
        provider_error: String,
        /// Native control error code, independent of its display text.
        provider_error_code: Option<String>,
    },
    /// The required command sandbox could not be started before initialize.
    #[error("Claude Code could not start its sandbox: {}", .reason.as_str())]
    SandboxUnavailable {
        /// The provider's bounded words for the picker.
        reason: SandboxRefusal,
        /// The same refusal and original control failure for run and resume reports.
        #[source]
        cause: Box<dyn Error + Send + Sync>,
    },
    /// Claude Code explicitly refused this model at startup or on a live change.
    #[error("Claude Code refused the model {model}")]
    ModelNotOffered {
        /// The session's lead, whose binding names the model.
        agent_id: AgentId,
        /// The model as the session asked for it.
        model: String,
        /// The original refusal, including its native code and bounded words.
        #[source]
        cause: Box<dyn Error + Send + Sync>,
    },
    /// A process already holds the session's slot.
    #[error("a Claude session already holds this session's slot ({holder_state:?})")]
    SessionAlreadyLive {
        /// The state the slot is in.
        holder_state: ClaudeSessionSlotState,
    },
}

impl ClaudeSessionUnavailableReason {
    // The words a refusal for this reason reads.
    fn message(self) -> &'static str {
        match self {
            Self::NoLiveSession => "No live Claude session is bound to this session.",
            Self::NoLiveRun => "No live Claude session is bound to this run.",
            Self::RunAlreadyDispatched => {
                "This run's turn is already dispatched and has not settled."
            }
            Self::SessionTurnInFlight => {
                "Another run's turn is still in flight on this Claude session; it has not settled."
            }
            Self::ExecutionPostureMismatch => {
                "The run's execution posture does not match the posture the Claude session runs at."
            }
            Self::AgentFolderChanged => {
                "This Sidekick’s working folder or memory location changed."
            }
            Self::OutputSchemaUnbound => {
                "The run requires schema-constrained output but the Claude session was spawned \
                 without a schema."
            }
            Self::OutputSchemaMismatch => {
                "The run's output schema differs from the schema the Claude session was spawned \
                 with."
            }
            Self::ProviderAccountAmbiguous => {
                "Two resolvers name different provider accounts for this Claude session."
            }
            Self::ProcessExited => "The Claude Code process exited before it answered.",
            Self::ExecutionPostureAbsent => {
                "The Claude session holds no execution posture, so a turn the daemon starts has \
                 no level to run at."
            }
            Self::ReviewSkillAbsent => {
                "The installed Claude Code lists no code-review skill for this session."
            }
            Self::CommandAbsent => {
                "The installed Claude Code lists no such command for this session."
            }
            Self::CredentialFolderUnresolvable => {
                "A folder the session's commands are kept from could not be resolved, so the \
                 Claude Code process was not started."
            }
        }
    }
}

impl ClaudeSessionError {
    /// The control this process explicitly said it does not support.
    pub(crate) fn unsupported_control(&self) -> Option<ClaudeControlSubtype> {
        if let Self::ControlRequestRefused {
            subtype,
            provider_error_code,
            ..
        } = self
            && provider_error_code.as_deref() == Some(UNSUPPORTED_REQUEST)
        {
            return Some(*subtype);
        }
        None
    }

    /// A supported control can reject a selection. Preserve a missing control as its own error.
    pub(crate) fn into_refusal_as(
        self,
        code: RefusalCode,
        message: &str,
    ) -> Result<DomainError, Self> {
        if self.unsupported_control().is_some() {
            return Err(self);
        }
        match self {
            Self::ControlRequestRefused {
                ref provider_error, ..
            } => {
                let words = provider_error.clone();
                Ok(provider_failure_refusal(
                    &DESCRIPTOR.provider_id(),
                    message,
                    code,
                    Some(&words),
                    self,
                ))
            }
            error @ (Self::Unavailable { .. }
            | Self::InputUnwritable(_)
            | Self::Unanswered { .. }
            | Self::ModelNotOffered { .. }
            | Self::SandboxUnavailable { .. }
            | Self::SessionAlreadyLive { .. }) => Err(error),
        }
    }

    /// Whether the request failed at stdin, potentially before stdout reported startup.
    pub(crate) fn input_failed(&self) -> bool {
        matches!(
            self,
            Self::InputUnwritable(_)
                | Self::Unanswered {
                    cause: ClaudeUnansweredCause::WriteCut,
                    ..
                }
        )
    }

    /// Whether the failure is the process ending: before it answered a request, or before a
    /// request was opened on it.
    pub(crate) fn has_process_ended(&self) -> bool {
        matches!(
            self,
            Self::Unanswered {
                cause: ClaudeUnansweredCause::ProcessExited | ClaudeUnansweredCause::WriteCut,
                ..
            } | Self::Unavailable {
                reason: ClaudeSessionUnavailableReason::ProcessExited,
                ..
            }
        )
    }
}

impl From<ClaudeSessionError> for DriverError {
    /// An unknown initialization request requires an app update. An unknown optional control
    /// refuses only its operation. A supported control can still refuse a particular request
    /// without losing its capability. Keep uncertain delivery separate from a refusal.
    fn from(error: ClaudeSessionError) -> Self {
        let provider = DESCRIPTOR.provider_id();
        match &error {
            ClaudeSessionError::Unavailable {
                reason: ClaudeSessionUnavailableReason::SessionTurnInFlight,
                session_id: Some(session_id),
                ..
            } => Self::from(
                session_turn_in_flight_refusal(error.to_string(), *session_id).with_source(error),
            ),
            ClaudeSessionError::Unavailable { .. } | ClaudeSessionError::InputUnwritable(_) => {
                Self::from(provider_failure_refusal(
                    &provider,
                    "The Claude Code process is unavailable",
                    RefusalCode::ProviderUnavailable,
                    None,
                    error,
                ))
            }
            ClaudeSessionError::Unanswered { cause, .. } => {
                let (message, code) = match cause {
                    ClaudeUnansweredCause::Deadline => (
                        "The Claude Code process did not answer in time",
                        RefusalCode::ProviderTimeout,
                    ),
                    ClaudeUnansweredCause::MalformedReply => (
                        "Claude Code did not confirm the result",
                        RefusalCode::ProviderUnavailable,
                    ),
                    ClaudeUnansweredCause::ProcessExited | ClaudeUnansweredCause::WriteCut => (
                        "The Claude Code process ended before it answered",
                        RefusalCode::ProviderUnavailable,
                    ),
                };
                Self::from(RequestUnanswered {
                    refusal: provider_failure_refusal(&provider, message, code, None, error),
                })
            }
            ClaudeSessionError::ControlRequestRefused {
                subtype,
                provider_error,
                ..
            } => {
                let words = provider_error.clone();
                match error.unsupported_control() {
                    Some(ClaudeControlSubtype::Initialize) => {
                        return incompatible_handshake(&DESCRIPTOR, error);
                    }
                    Some(control) => {
                        if let Some(flag) = control_capability(control) {
                            let failure = ProviderFailureWords::over(&words, error);
                            return Self::from(
                                provider_capability_refused(
                                    &provider,
                                    flag,
                                    read_provider_failure_words(&*failure),
                                )
                                .with_source(failure),
                            );
                        }
                        return Self::from(provider_failure_refusal(
                            &provider,
                            PROVIDER_CAPABILITY_UNSUPPORTED_MESSAGE,
                            RefusalCode::ProviderCapabilityUnsupported,
                            Some(&words),
                            error,
                        ));
                    }
                    None => {}
                }
                let message = if *subtype == ClaudeControlSubtype::BackgroundTasks {
                    "Claude Code refused the move to the background"
                } else if control_capability(*subtype).is_some() {
                    "Claude Code refused this request"
                } else {
                    return Self::Internal(ProviderFailureWords::over(&words, error));
                };
                Self::from(provider_failure_refusal(
                    &provider,
                    message,
                    RefusalCode::ProviderUnavailable,
                    Some(&words),
                    error,
                ))
            }
            ClaudeSessionError::SandboxUnavailable { reason, .. } => {
                Self::from(sandbox_not_offered(reason).with_source(error))
            }
            ClaudeSessionError::ModelNotOffered {
                agent_id, model, ..
            } => Self::from(ProviderAxisInvalid {
                agent_id: *agent_id,
                axis: ProviderAxis::ModelId,
                value: Value::String(model.clone()),
                cause: Some(Box::new(error)),
            }),
            ClaudeSessionError::SessionAlreadyLive { .. } => Self::Internal(Box::new(error)),
        }
    }
}

// A refusal's further words after its reason's, set off by a space.
fn detail_suffix(detail: Option<&str>) -> String {
    detail.map_or_default(|detail| format!(" {detail}"))
}

/// Whether `error` is, or was caused by, the refusal of a session that is unavailable for
/// `refused_reason`, whether the driver's own check or the run engine's refusal gave it.
pub(crate) fn is_unavailable_for(
    error: &DriverError,
    refused_reason: ClaudeSessionUnavailableReason,
) -> bool {
    std::iter::successors(Some(error as &(dyn Error + 'static)), |&error| {
        error.source()
    })
    .filter_map(|error| error.downcast_ref::<ClaudeSessionError>())
    .any(|error| {
        matches!(
            error,
            ClaudeSessionError::Unavailable { reason, .. } if *reason == refused_reason
        )
    })
}

// Only these controls have a corresponding capability flag for their refusal.
fn control_capability(subtype: ClaudeControlSubtype) -> Option<DriverCapabilityFlag> {
    match subtype {
        ClaudeControlSubtype::CancelAsyncMessage => Some(DriverCapabilityFlag::Steer),
        ClaudeControlSubtype::McpSetServers => Some(DriverCapabilityFlag::Mcp),
        ClaudeControlSubtype::RewindConversation => Some(DriverCapabilityFlag::Rollback),
        ClaudeControlSubtype::SetModel => Some(DriverCapabilityFlag::ModelMutation),
        ClaudeControlSubtype::Initialize
        | ClaudeControlSubtype::Interrupt
        | ClaudeControlSubtype::ApplyFlagSettings
        | ClaudeControlSubtype::SetPermissionMode
        | ClaudeControlSubtype::SetMaxThinkingTokens
        | ClaudeControlSubtype::ListModels
        | ClaudeControlSubtype::ListPermissionRules
        | ClaudeControlSubtype::GetSettings
        | ClaudeControlSubtype::GetHooksListing
        | ClaudeControlSubtype::GetMemoryDialog
        | ClaudeControlSubtype::McpStatus
        | ClaudeControlSubtype::McpReconnect
        | ClaudeControlSubtype::McpToggle
        | ClaudeControlSubtype::ReloadPlugins
        | ClaudeControlSubtype::GetContextUsage
        | ClaudeControlSubtype::StopTask
        | ClaudeControlSubtype::GetBinaryVersion
        | ClaudeControlSubtype::GetUsage
        | ClaudeControlSubtype::McpMessage
        | ClaudeControlSubtype::BackgroundTasks
        | ClaudeControlSubtype::GenerateSessionTitle
        | ClaudeControlSubtype::RenameSession
        | ClaudeControlSubtype::McpAuthenticate
        | ClaudeControlSubtype::McpOauthCallbackUrl
        | ClaudeControlSubtype::NegativeControl => None,
    }
}

/// Records a failure no caller hears, as `kind`'s diagnostic on `session_id` where one is named:
/// `step` names in plain words what failed, and the reason carries `error` with its causes.
pub(crate) fn record_unheard_claude_failure(
    kind: DriverDiagnosticKind,
    session_id: impl Into<Option<SessionId>>,
    step: &str,
    error: &(dyn Error + 'static),
) {
    emit_driver_diagnostic(&DriverDiagnosticRecord {
        provider: DESCRIPTOR.provider_id(),
        provider_account_id: None,
        kind,
        raw_wire_type: None,
        disposition_reason: format!("{step} failed: {}", describe_error(error)),
        details: session_id
            .into()
            .map(|session_id| ("sessionId".to_owned(), json!(session_id)))
            .into_iter()
            .collect(),
    });
}
