//! The errors the Codex driver raises: transport, size, unanswered, provider, rewind-boundary,
//! slot, turn-in-flight, withdrawn-turn, larger-window, port, driver-shaped and configuration
//! failures, and how each reaches the daemon as a driver error, a daemon turn's refused admission
//! and held start among them; and the readers of Codex's active-writer, closing and restart
//! refusals.

use std::error::Error;
use std::time::Duration;

use serde_json::{Value, json};
use sidekicks_contracts::jsonrpc::error_code::JsonRpcErrorCode;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::provider::driver::length_limits::PROVIDER_FAILURE_DETAIL_MAX_LEN;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::inspector::SessionAutoMemoryFailure;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_provider::driver::capabilities::DriverCapabilityFlag;
use sidekicks_provider::driver::contract::error::{
    DriverError, PROVIDER_CAPABILITY_UNSUPPORTED_MESSAGE, read_provider_words,
    session_turn_in_flight_refusal,
};
use sidekicks_provider::driver::error_causes::{
    ProviderFailureWords, RequestUnanswered, provider_failure_refusal, read_provider_failure_words,
};
use sidekicks_provider::driver::registry::provider_capability_refused;
use sidekicks_provider::driver::run_control::DaemonTurnBindingError;
use sidekicks_provider::port::run_host::DaemonTurnHeld;

use crate::DESCRIPTOR;
use crate::app_server_protocol::{ACCOUNT_LOGIN_START_METHOD, THREAD_FORK_METHOD};
use crate::capability_probe::rejects_method;
use crate::config_read::CodexConfigFileError;
use crate::server_requests::CODEX_OUTBOUND_ANSWER_TOO_LARGE_REASON;

/// The fork's boundary member, the turn the fork keeps up to.
const REWIND_BOUNDARY_FIELD: &str = "lastTurnId";

/// A missing or undeclared field names a parameter. An unknown variant can name a method
/// or a value within a parameter.
const FIELD_LEVEL_REFUSAL_PHRASES: &[&str] = &["missing field", "unknown field"];

/// The error code the service answers a request with when its inbound queue is full: the request
/// never reached it, and the connection stays.
const CODEX_OVERLOADED_CODE: i64 = -32001;

/// JSON-RPC's invalid-request code, which the service's draining answer carries, and its refusal of
/// an interrupt of no running turn, of a turn not the one running or of a conversation not loaded.
pub(crate) const CODEX_INVALID_REQUEST_CODE: i64 = -32600;

/// The `data.reason` of the service's answer while it drains toward its exit.
pub(crate) const CODEX_DRAINING_REASON: &str = "serverShuttingDown";

/// The words of the service's answer while it drains toward its exit, which a release that sends
/// no `data.reason` gives alone.
const CODEX_DRAINING_MESSAGE: &str = "Server is draining";

/// The words of Codex's refusal to resume a conversation another runtime still writes.
pub(crate) const CODEX_ACTIVE_WRITER_MESSAGE: &str = "active writer";

/// The words of Codex's refusal to resume a loaded conversation it is closing.
const CODEX_CLOSING_MESSAGE: &str = "is closing; retry thread/resume";

/// The words of Codex's refusal of a catalog read that asks for the service to restart first.
const CODEX_RESTART_REQUESTED_MESSAGE: &str = "Restart Codex";

/// The words of Codex's refusal of a request on a conversation it does not hold loaded and cannot
/// find.
const CODEX_THREAD_NOT_FOUND_MESSAGE: &str = "thread not found";

/// The words of Codex's refusal of a `thread/revert` before a turn its own record of the
/// conversation does not hold, followed by the turn's id.
const CODEX_TURN_NOT_FOUND_MESSAGE: &str = "turn not found: ";

/// The words of Codex's refusal to read a thread it holds neither loaded nor stored: an internal
/// worker's, or an ephemeral one's once it is unloaded.
const CODEX_THREAD_NOT_LOADED_MESSAGE: &str = "thread not loaded";

/// Which state holds a session's slot when a create is refused; a create is refused in all three,
/// since a second start would orphan a process.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CodexSessionSlotState {
    /// A live session holds the slot.
    Live,
    /// A create or resume is in flight.
    Establishing,
    /// The session is still being torn down.
    Closing,
}

/// A failure of the Codex driver, keeping its cause; `DriverError::from` turns each into the
/// refusal a client reads or an internal failure.
#[derive(Debug, thiserror::Error)]
pub(crate) enum CodexError {
    /// The service's socket or process failed, or the service refused the session.
    #[error("{detail}")]
    Transport {
        /// What failed, in words.
        detail: String,
        /// The failure underneath, when there is one.
        #[source]
        cause: Option<Box<dyn Error + Send + Sync>>,
    },
    /// A request larger than the service takes in one message, refused before it was sent, since
    /// Codex closes the socket on a message past that limit; nothing reached the provider.
    #[error(
        "The \"{method}\" request is {encoded_bytes} bytes, past the {limit} the Codex service \
         takes in one message, so it was not sent."
    )]
    RequestTooLarge {
        /// The request's method.
        method: String,
        /// The encoded request's size, in bytes.
        encoded_bytes: usize,
        /// The most the service takes in one message, in bytes.
        limit: usize,
    },
    /// The service may have acted on a request whose answer was lost or unusable.
    #[error("The Codex service did not confirm \"{method}\" because {cause}")]
    Unanswered {
        /// The request's method.
        method: String,
        /// Why the answer is uncertain.
        cause: CodexUnansweredCause,
    },
    /// The service answered a request with a JSON-RPC error.
    #[error("Codex app-server rejected \"{method}\": {message}")]
    ProviderRequest {
        /// The request's method.
        method: String,
        /// The error answer's code.
        code: i64,
        /// The error answer's message, as the service wrote it.
        message: String,
        /// The `reason` member of the error answer's `data`, when it sent one as text.
        reason: Option<String>,
        /// The error answer's `data`, as the service sent it, boxed so the error stays small.
        data: Option<Box<Value>>,
    },
    /// The build takes `thread/fork` but refuses its boundary member, which the static rollback
    /// flag cannot see, since a build the driver admits may predate it.
    #[error("{}", PROVIDER_CAPABILITY_UNSUPPORTED_MESSAGE)]
    RewindBoundaryUnsupported {
        /// The service's refusal in its own words, where it gave any.
        provider_failure_detail: Option<FreeFormText<PROVIDER_FAILURE_DETAIL_MAX_LEN>>,
    },
    /// A wait on a session's turns that the session's close ended: none of its turns will end
    /// now.
    #[error("Codex session \"{session_id}\" closed while a request waited on its turns.")]
    SessionClosed {
        /// The session that closed.
        session_id: SessionId,
    },
    /// A create for a session whose slot is already held: a caller-sequencing defect.
    #[error("{}", .holder_state.create_refusal(.session_id))]
    SessionAlreadyLive {
        /// The session.
        session_id: SessionId,
        /// The state the slot is held in.
        holder_state: CodexSessionSlotState,
    },
    /// A turn the daemon would start found another of the session's turns running, starting or
    /// still ending, which the turn would fold into.
    #[error("A turn of Codex session \"{session_id}\" is still in flight, so this turn waits.")]
    SessionTurnInFlight {
        /// The session.
        session_id: SessionId,
    },
    /// A turn's start its run withdrew before the turn went; nothing was sent.
    #[error("The run \"{run_id}\" withdrew its turn before it was sent.")]
    TurnWithdrawn {
        /// The run.
        run_id: RunId,
    },
    /// A conversation rejected its new memory mode.
    #[error("Codex could not set the conversation's memory mode")]
    MemoryModeNotSet(#[source] Box<DriverError>),
    /// At least one conversation also failed to restore the old mode.
    #[error("The memory change failed ({change}) and Codex could not restore the old mode")]
    MemoryModeNotMovedBack {
        /// The first failure.
        change: Box<DriverError>,
        /// The first failed restoration.
        #[source]
        moved_back: Box<DriverError>,
    },
    /// A port the daemon wired, which the driver reads or hands work to, failed.
    #[error("the {port} port failed")]
    PortFailed {
        /// The port, as its registration names it.
        port: &'static str,
        /// Its failure.
        #[source]
        cause: Box<dyn Error + Send + Sync>,
    },
    /// A step that fails in the daemon's driver shape already, a catalog read among them, passed
    /// on as it failed.
    #[error(transparent)]
    Driver(DriverError),
    /// The folder of a `config.toml` of the person's Codex cannot be resolved through its links,
    /// so the layer Codex reports for that file cannot be matched to it.
    #[error(transparent)]
    ConfigUnreadable(CodexConfigFileError),
    /// The request is settled. The service received a refusal in place of the answer.
    #[error("{CODEX_OUTBOUND_ANSWER_TOO_LARGE_REASON}")]
    AnswerSubstituted,
    /// The driver's configuration lacks the shape the driver needs: a wiring defect.
    #[error("the Codex driver's {field} configuration is unusable: {detail}")]
    DriverConfig {
        /// The configuration field at fault.
        field: String,
        /// What is wrong with it.
        detail: String,
        /// The failure underneath, when one was read.
        #[source]
        cause: Option<Box<dyn Error + Send + Sync>>,
    },
}

/// Why a written request got no usable answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum CodexUnansweredCause {
    /// A reply did not confirm the operation that may already have taken effect.
    InvalidReply,
    /// Its deadline passed.
    Deadline {
        /// How long the request waited.
        timeout: Duration,
    },
    /// The connection closed before the answer.
    ConnectionClosed {
        /// How the connection closed, in words.
        reason: String,
    },
}

/// Codex's own words from its reply or the error chain. An unknown method's diagnostic
/// can contain the entire method catalog and belongs only in the service.
pub(crate) fn read_codex_failure_words(
    error: &CodexError,
) -> Option<FreeFormText<PROVIDER_FAILURE_DETAIL_MAX_LEN>> {
    if error.unsupported_method().is_some() {
        return None;
    }
    if let CodexError::ProviderRequest { message, .. } = error {
        return read_provider_words(message);
    }
    read_provider_failure_words(error).cloned()
}

/// Turns a refused `thread/fork` that names the rewind boundary member into
/// `RewindBoundaryUnsupported`, with the service's words; any other error is returned unchanged.
pub(crate) fn classify_rewind_fork_failure(error: CodexError) -> CodexError {
    if let CodexError::ProviderRequest {
        method, message, ..
    } = &error
        && method == THREAD_FORK_METHOD
        && refusal_names_rewind_boundary_field(message)
    {
        return CodexError::RewindBoundaryUnsupported {
            provider_failure_detail: read_provider_words(message),
        };
    }
    error
}

/// An approval decision went out. A failure carrying the rest of the answer must never
/// authorize sending another decision on the same request.
pub(crate) fn answer_delivery_failure(
    message: &str,
    failure: impl Error + Send + Sync + 'static,
) -> DriverError {
    DriverError::from(RequestUnanswered {
        refusal: provider_failure_refusal(
            &DESCRIPTOR.provider_id(),
            message,
            RefusalCode::ProviderUnavailable,
            None,
            failure,
        ),
    })
}

impl CodexError {
    /// Keep the transport failure behind its public description.
    pub(crate) fn transport_failure(
        detail: impl Into<String>,
        error: impl Into<Box<dyn Error + Send + Sync>>,
    ) -> Self {
        Self::Transport {
            detail: detail.into(),
            cause: Some(error.into()),
        }
    }

    /// A daemon turn's admission or binding that failed: its refusal as the refusal a client
    /// reads, and any other failure the binding port's.
    pub(crate) fn from_daemon_turn_binding(error: DaemonTurnBindingError) -> Self {
        match error {
            DaemonTurnBindingError::Refused { refusal, .. } => {
                Self::Driver(DriverError::Refused(refusal))
            }
            failure @ (DaemonTurnBindingError::NoProviderSession { .. }
            | DaemonTurnBindingError::NotAdmitted { .. }
            | DaemonTurnBindingError::BindingNotRecorded { .. }) => Self::PortFailed {
                port: "daemon turn bindings",
                cause: Box::new(failure),
            },
        }
    }

    /// A daemon turn on `session_id` the run engine did not start: held for another run's turn
    /// as `SessionTurnInFlight`, its binding's failure as [`Self::from_daemon_turn_binding`]
    /// answers it, and any other failure as the engine's.
    pub(crate) fn from_daemon_turn_start(
        session_id: SessionId,
        error: Box<dyn Error + Send + Sync>,
    ) -> Self {
        if error.downcast_ref::<DaemonTurnHeld>().is_some() {
            return Self::SessionTurnInFlight { session_id };
        }
        match error.downcast::<DaemonTurnBindingError>() {
            Ok(binding) => Self::from_daemon_turn_binding(*binding),
            Err(error) => Self::Driver(DriverError::from_daemon_turn(error)),
        }
    }

    /// The exact operation Codex cannot serve on this request, if it said so.
    pub(crate) fn unsupported_method(&self) -> Option<&str> {
        if let Self::ProviderRequest {
            method,
            code,
            message,
            ..
        } = self
            && !self.is_service_draining()
            && rejects_method(*code, message, method)
        {
            return Some(method);
        }
        None
    }

    /// Whether this is Codex's refusal to resume a conversation another runtime still writes.
    pub(crate) fn is_active_writer_refusal(&self) -> bool {
        self.is_invalid_request_saying(CODEX_ACTIVE_WRITER_MESSAGE)
    }

    /// Whether this is Codex's refusal to resume a loaded conversation while it closes it; the
    /// resume goes through once the conversation is closed.
    pub(crate) fn is_closing_refusal(&self) -> bool {
        self.is_invalid_request_saying(CODEX_CLOSING_MESSAGE)
    }

    /// Whether this request's deadline passed before its answer came.
    pub(crate) fn is_past_deadline(&self) -> bool {
        matches!(
            self,
            Self::Unanswered {
                cause: CodexUnansweredCause::Deadline { .. },
                ..
            }
        )
    }

    /// Whether the connection closed before this request's answer came.
    pub(crate) fn is_connection_closed(&self) -> bool {
        matches!(
            self,
            Self::Unanswered {
                cause: CodexUnansweredCause::ConnectionClosed { .. },
                ..
            }
        )
    }

    /// Whether this is Codex's refusal of a catalog read that asks for the service to restart
    /// before it answers.
    pub(crate) fn asks_for_restart(&self) -> bool {
        self.is_invalid_request_saying(CODEX_RESTART_REQUESTED_MESSAGE)
    }

    /// Whether this is Codex's refusal of a request on a conversation it does not hold, `thread
    /// not found: <id>`.
    pub(crate) fn is_thread_not_found(&self) -> bool {
        self.is_invalid_request_saying(CODEX_THREAD_NOT_FOUND_MESSAGE)
    }

    /// Codex could not find this thread. The refusal alone does not prove deletion.
    pub(crate) fn is_missing_thread(&self, thread_id: &str) -> bool {
        matches!(self, Self::ProviderRequest { code: CODEX_INVALID_REQUEST_CODE, message, .. }
            if message == &format!("{CODEX_THREAD_NOT_FOUND_MESSAGE}: {thread_id}"))
    }

    /// A metadata update can lose the active rollout before or after writing its index.
    pub(crate) fn is_missing_metadata_target(&self, thread_id: &str) -> bool {
        self.is_missing_thread(thread_id)
            || matches!(
                self,
                Self::ProviderRequest { code: CODEX_INVALID_REQUEST_CODE, message, .. }
                    if message == &format!("no rollout found for thread id {thread_id}")
            )
    }

    /// The exact thread/read refusal after looking in both the active and archived stores.
    pub(crate) fn is_absent_thread(&self, thread_id: &str) -> bool {
        matches!(self, Self::ProviderRequest { code: CODEX_INVALID_REQUEST_CODE, message, .. }
            if message == &format!("{CODEX_THREAD_NOT_LOADED_MESSAGE}: {thread_id}"))
    }

    /// Whether this history must be cut by forking before the turn.
    pub(crate) fn needs_fork_for_revert(&self) -> bool {
        self.is_invalid_request_saying("thread/revert only supports paginated threads")
    }

    /// Whether Codex found no such turn when cutting in place or by fork.
    pub(crate) fn is_turn_not_found(&self, turn_id: &str) -> bool {
        matches!(
            self,
            Self::ProviderRequest { code: CODEX_INVALID_REQUEST_CODE, message, .. }
                if message.strip_prefix(CODEX_TURN_NOT_FOUND_MESSAGE) == Some(turn_id)
                    || message == &format!(
                        "beforeTurnId '{turn_id}' was not found in the source thread"
                    )
        )
    }

    // A `-32600` answer whose message holds `words`.
    fn is_invalid_request_saying(&self, words: &str) -> bool {
        matches!(
            self,
            Self::ProviderRequest { code: CODEX_INVALID_REQUEST_CODE, message, .. }
                if message.contains(words)
        )
    }

    /// Classify a private refusal before discarding all provider-controlled
    /// detail. The daemon can still retire a service that is draining.
    pub(crate) fn remove_private_detail(&mut self, is_sign_in: bool) {
        let draining = self.is_service_draining();
        if let Self::ProviderRequest {
            method,
            code,
            message,
            reason,
            data,
        } = self
        {
            *message = if draining {
                CODEX_DRAINING_MESSAGE.to_owned()
            } else if is_sign_in
                && method == ACCOUNT_LOGIN_START_METHOD
                && *code == i64::from(JsonRpcErrorCode::InternalError.code())
                && message
                    .strip_prefix("failed to start login server: Port 127.0.0.1:")
                    .and_then(|text| text.strip_suffix(" is already in use"))
                    .is_some_and(|port| port.parse::<u16>().is_ok())
            {
                "Another app is using the port Codex needs for browser sign-in.".to_owned()
            } else {
                "Codex refused the private request.".to_owned()
            };
            *reason = draining.then(|| CODEX_DRAINING_REASON.to_owned());
            *data = None;
        }
    }

    /// Whether this is the service's answer that it is draining toward its exit and takes no new
    /// work, while its running turns, reads and interrupts go on: read from its `data.reason`
    /// where it carries one, and from its words where it carries none.
    pub(crate) fn is_service_draining(&self) -> bool {
        matches!(
            self,
            Self::ProviderRequest { code: CODEX_INVALID_REQUEST_CODE, reason, message, .. }
                if match reason {
                    Some(reason) => reason == CODEX_DRAINING_REASON,
                    None => message.contains(CODEX_DRAINING_MESSAGE),
                }
        )
    }

    /// Whether this is the service's answer that its queue of incoming requests is full, which
    /// asks for the request to be sent again later.
    pub(crate) fn is_service_overloaded(&self) -> bool {
        matches!(
            self,
            Self::ProviderRequest {
                code: CODEX_OVERLOADED_CODE,
                ..
            }
        )
    }

    /// Codex's own words where this is its JSON-RPC error answer and the service neither
    /// overloaded nor draining toward its exit; `None` for every other failure, a connection's
    /// among them.
    pub(crate) fn provider_refusal_words(&self) -> Option<&str> {
        if let Self::ProviderRequest { message, .. } = self
            && !self.is_service_overloaded()
            && !self.is_service_draining()
        {
            return Some(message.as_str());
        }
        None
    }

    /// Whether this is a refusal that asking again cannot change: Codex's JSON-RPC error answer
    /// other than the overloaded, the draining and the internal-error one, which carries a store's
    /// read or write that failed and may pass.
    pub(crate) fn is_standing_refusal(&self) -> bool {
        if let Self::ProviderRequest { code, .. } = self
            && *code == i64::from(JsonRpcErrorCode::InternalError.code())
        {
            return false;
        }
        self.provider_refusal_words().is_some()
    }

    /// Only a supported operation can reject the requested value. Preserve a missing method
    /// or a temporary service failure as its own error.
    pub(crate) fn refused_as(self, code: RefusalCode, message: &str) -> Self {
        if self.unsupported_method().is_some() {
            return self;
        }
        let Some(words) = self.provider_refusal_words().map(str::to_owned) else {
            return self;
        };
        Self::Driver(DriverError::from(provider_failure_refusal(
            &DESCRIPTOR.provider_id(),
            message,
            code,
            Some(&words),
            self,
        )))
    }
}

impl CodexSessionSlotState {
    // The words of a create refused while the slot is in this state.
    fn create_refusal(self, session_id: &SessionId) -> String {
        match self {
            Self::Live => format!(
                "A live Codex session is already bound to \"{session_id}\"; create would orphan \
                 it."
            ),
            Self::Establishing => format!(
                "A create or resume for Codex session \"{session_id}\" is already in flight; \
                 create would orphan whichever process loses."
            ),
            Self::Closing => format!(
                "Codex session \"{session_id}\" is still being torn down; create would start a \
                 replacement beside a process that is still exiting."
            ),
        }
    }
}

impl std::fmt::Display for CodexUnansweredCause {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidReply => formatter.write_str("the reply was invalid"),
            Self::Deadline { timeout } => write!(formatter, "no answer came within {timeout:?}"),
            Self::ConnectionClosed { reason } => {
                write!(
                    formatter,
                    "the connection closed before the answer: {reason}"
                )
            }
        }
    }
}

impl From<CodexError> for DriverError {
    /// An unavailable method refuses only that operation. Overload and draining leave the
    /// service temporarily unavailable. Keep requests with uncertain delivery unanswered
    /// so callers cannot mistake them for a refusal and repeat the work.
    fn from(error: CodexError) -> Self {
        if let CodexError::Driver(error) = error {
            return error;
        }
        match &error {
            CodexError::MemoryModeNotSet(_) | CodexError::MemoryModeNotMovedBack { .. } => {
                let words = read_codex_failure_words(&error);
                let incomplete = matches!(error, CodexError::MemoryModeNotMovedBack { .. });
                let message = if incomplete {
                    "Codex could not change memory or restore the previous setting."
                } else {
                    "Codex could not change memory."
                };
                let mut refusal = provider_failure_refusal(
                    &DESCRIPTOR.provider_id(),
                    message,
                    RefusalCode::SessionChangeRefused,
                    words.as_ref().map(FreeFormText::as_str),
                    error,
                );
                if incomplete {
                    refusal.detail.get_or_insert_with(Default::default).insert(
                        "reason".into(),
                        json!(SessionAutoMemoryFailure::MemoryRestoreUnconfirmed),
                    );
                }
                Self::from(refusal)
            }
            CodexError::Transport { .. } => Self::from(provider_failure_refusal(
                &DESCRIPTOR.provider_id(),
                "The Codex service failed",
                RefusalCode::ProviderUnavailable,
                None,
                error,
            )),
            CodexError::ConfigUnreadable(_) => Self::from(provider_failure_refusal(
                &DESCRIPTOR.provider_id(),
                "Codex's configuration folder cannot be read",
                RefusalCode::ProviderUnavailable,
                None,
                error,
            )),
            CodexError::AnswerSubstituted => answer_delivery_failure(
                "The answer was too large, so Codex received a refusal",
                error,
            ),
            CodexError::RequestTooLarge { .. } => Self::from(provider_failure_refusal(
                &DESCRIPTOR.provider_id(),
                "The request is larger than the Codex service takes in one message",
                RefusalCode::ProviderUnavailable,
                None,
                error,
            )),
            CodexError::Unanswered { cause, .. } => {
                let (message, code) = match cause {
                    CodexUnansweredCause::InvalidReply => (
                        "The Codex service did not confirm the request",
                        RefusalCode::ProviderUnavailable,
                    ),
                    CodexUnansweredCause::Deadline { .. } => (
                        "The Codex service did not answer in time",
                        RefusalCode::ProviderTimeout,
                    ),
                    CodexUnansweredCause::ConnectionClosed { .. } => (
                        "The Codex service's connection closed before it answered",
                        RefusalCode::ProviderUnavailable,
                    ),
                };
                Self::from(RequestUnanswered {
                    refusal: provider_failure_refusal(
                        &DESCRIPTOR.provider_id(),
                        message,
                        code,
                        None,
                        error,
                    ),
                })
            }
            CodexError::ProviderRequest {
                code: CODEX_OVERLOADED_CODE,
                message: words,
                ..
            } => {
                let words = words.clone();
                Self::from(provider_failure_refusal(
                    &DESCRIPTOR.provider_id(),
                    "The Codex service is overloaded and did not take the request",
                    RefusalCode::ProviderUnavailable,
                    Some(&words),
                    error,
                ))
            }
            CodexError::ProviderRequest { message: words, .. } if error.is_service_draining() => {
                let words = words.clone();
                Self::from(provider_failure_refusal(
                    &DESCRIPTOR.provider_id(),
                    "The Codex service is shutting down and takes no new work",
                    RefusalCode::ProviderUnavailable,
                    Some(&words),
                    error,
                ))
            }
            CodexError::RewindBoundaryUnsupported {
                provider_failure_detail,
            } => {
                let refusal = provider_capability_refused(
                    &DESCRIPTOR.provider_id(),
                    DriverCapabilityFlag::Rollback,
                    provider_failure_detail.as_ref(),
                );
                Self::from(refusal.with_source(error))
            }
            CodexError::SessionClosed { session_id } => {
                let session_id = *session_id;
                Self::from(
                    DomainError::new(error.to_string(), RefusalCode::SessionAlreadyClosed)
                        .with_detail(json!({ "sessionId": session_id }))
                        .with_source(error),
                )
            }
            CodexError::SessionTurnInFlight { session_id } => {
                let session_id = *session_id;
                Self::from(
                    session_turn_in_flight_refusal(error.to_string(), session_id)
                        .with_source(error),
                )
            }
            CodexError::ProviderRequest { message, .. } => {
                if error.unsupported_method().is_some() {
                    return Self::from(provider_failure_refusal(
                        &DESCRIPTOR.provider_id(),
                        PROVIDER_CAPABILITY_UNSUPPORTED_MESSAGE,
                        RefusalCode::ProviderCapabilityUnsupported,
                        None,
                        error,
                    ));
                }
                let words = message.clone();
                Self::Internal(ProviderFailureWords::over(&words, error))
            }
            CodexError::SessionAlreadyLive { .. }
            | CodexError::TurnWithdrawn { .. }
            | CodexError::PortFailed { .. }
            | CodexError::Driver(_)
            | CodexError::DriverConfig { .. } => Self::Internal(Box::new(error)),
        }
    }
}

// Whether the service's refusal names the boundary member as missing or undeclared.
fn refusal_names_rewind_boundary_field(provider_message: &str) -> bool {
    FIELD_LEVEL_REFUSAL_PHRASES
        .iter()
        .any(|phrase| provider_message.contains(&format!("{phrase} `{REWIND_BOUNDARY_FIELD}`")))
}
