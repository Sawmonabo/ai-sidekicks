//! Why a session's process could not be brought up and adopted, the recovery a failed resume
//! leaves the session in, and the refusal or internal failure each failure answers a caller as.

use std::error::Error;
use std::io;

use sidekicks_contracts::canonical_json::CanonicalizationRefusal;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::provider::driver::recovery::RecoveryCondition;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::error_causes::{ProviderAxisInvalid, provider_failure_refusal};
use sidekicks_provider::port::in_process_tool_servers::ToolServerSecretError;
use sidekicks_std::port_registration::PortRegistrationError;

use super::context::ClaudeSpawnContextError;
use crate::DESCRIPTOR;
use crate::session::errors::ClaudeSessionError;
use crate::spawn::launch::ClaudeLaunchError;
use crate::spawn::legs::ClaudeSpawnLegsError;

/// Why a session's process could not be brought up and adopted.
#[derive(Debug, thiserror::Error)]
pub(crate) enum ClaudeEstablishmentError {
    /// The session refused the operation, or its process failed a request.
    #[error(transparent)]
    Session(#[from] ClaudeSessionError),
    /// The process could not be started or brought up.
    #[error(transparent)]
    Launch(#[from] ClaudeLaunchError),
    /// The session's spawn context could not be resolved.
    #[error(transparent)]
    Context(#[from] ClaudeSpawnContextError),
    /// The legs the process starts with could not be built.
    #[error(transparent)]
    Legs(#[from] ClaudeSpawnLegsError),
    /// The session's standing rules could not be read.
    #[error("the session's standing rules could not be read")]
    SessionRules(#[source] Box<dyn Error + Send + Sync>),
    /// The tool calls the session's log holds in the background could not be read.
    #[error("the session's held tool calls could not be read")]
    HeldToolCalls(#[source] Box<dyn Error + Send + Sync>),
    /// The advisor Claude Code resolved could not be kept as the session's own.
    #[error("the session's resolved advisor could not be kept")]
    AdvisorRecord(#[source] Box<dyn Error + Send + Sync>),
    /// The output schema has no canonical form to bind.
    #[error("the session's output schema has no canonical form")]
    OutputSchema(#[from] CanonicalizationRefusal),
    /// A handle the daemon registers after the drivers is not registered yet.
    #[error(transparent)]
    Port(#[from] PortRegistrationError),
    /// The session's binding could not be pointed at the conversation it moved onto.
    #[error("the session's binding could not be pointed at its new conversation")]
    Rebind(#[source] Box<dyn Error + Send + Sync>),
    /// The resumed conversation's file could not be found or read.
    #[error("the conversation {resume_handle} could not be read")]
    ConversationUnreadable {
        /// Claude Code's id of the conversation.
        resume_handle: String,
        /// The read that failed.
        #[source]
        source: io::Error,
    },
    /// A close took the session's slot while its process came up, so the process was ended.
    #[error("the session was closed while its Claude Code process came up")]
    Closed,
    /// Claude Code cannot run the session at its level on its model or this system
    /// (`session.permissionLevel.notOffered`), so the process was ended.
    #[error(transparent)]
    LevelNotOffered(DomainError),
    /// The lead asked for a value on a provider axis the started process does not offer
    /// (`agent.providerAxisInvalid`), so the process was ended.
    #[error(transparent)]
    AxisNotOffered(ProviderAxisInvalid),
    /// The session's command channel could not be opened.
    #[error("the session's command channel could not be opened")]
    CommandChannel(#[source] io::Error),
    /// The repository of the session's working folder, which places its project settings, could
    /// not be read (`repoMount.rootResolutionFailed` with the read's reason).
    #[error(transparent)]
    RepositoryUnreadable(DomainError),
    /// The secret the process reaches the daemon's tool servers with could not be minted.
    #[error(transparent)]
    ToolServerSecret(#[from] ToolServerSecretError),
}

impl ClaudeEstablishmentError {
    // Whether the process the establishment brought up ended before it answered.
    pub(super) fn has_process_ended(&self) -> bool {
        match self {
            Self::Session(error) | Self::Launch(ClaudeLaunchError::Session(error)) => {
                error.has_process_ended()
            }
            Self::Launch(_)
            | Self::Context(_)
            | Self::Legs(_)
            | Self::SessionRules(_)
            | Self::HeldToolCalls(_)
            | Self::AdvisorRecord(_)
            | Self::OutputSchema(_)
            | Self::Port(_)
            | Self::Rebind(_)
            | Self::ConversationUnreadable { .. }
            | Self::Closed
            | Self::LevelNotOffered(_)
            | Self::AxisNotOffered(_)
            | Self::CommandChannel(_)
            | Self::RepositoryUnreadable(_)
            | Self::ToolServerSecret(_) => false,
        }
    }

    // A refused sign-in needs a sign-in again; anything else needs recovering.
    pub(super) fn recovery_condition(&self) -> RecoveryCondition {
        match self {
            Self::Session(error) | Self::Launch(ClaudeLaunchError::Session(error)) => {
                error.recovery_condition()
            }
            Self::Launch(_)
            | Self::Context(_)
            | Self::Legs(_)
            | Self::SessionRules(_)
            | Self::HeldToolCalls(_)
            | Self::AdvisorRecord(_)
            | Self::OutputSchema(_)
            | Self::Port(_)
            | Self::Rebind(_)
            | Self::ConversationUnreadable { .. }
            | Self::Closed
            | Self::LevelNotOffered(_)
            | Self::AxisNotOffered(_)
            | Self::CommandChannel(_)
            | Self::RepositoryUnreadable(_)
            | Self::ToolServerSecret(_) => RecoveryCondition::RecoveryNeeded,
        }
    }
}

impl From<ClaudeEstablishmentError> for DriverError {
    /// A session's refusal or a launch failure answers as its own, a level the session cannot run
    /// as `session.permissionLevel.notOffered`, an axis value the process does not offer as
    /// `agent.providerAxisInvalid`, a port not registered yet as `provider.unavailable` with the
    /// port's words; anything else is internal.
    fn from(error: ClaudeEstablishmentError) -> Self {
        match error {
            ClaudeEstablishmentError::Session(error) => error.into(),
            ClaudeEstablishmentError::Launch(error) => error.into(),
            ClaudeEstablishmentError::LevelNotOffered(refusal)
            | ClaudeEstablishmentError::RepositoryUnreadable(refusal) => Self::from(refusal),
            ClaudeEstablishmentError::AxisNotOffered(invalid) => Self::from(invalid),
            error @ ClaudeEstablishmentError::Port(PortRegistrationError::NotRegistered(_)) => {
                Self::from(provider_failure_refusal(
                    &DESCRIPTOR.provider_id(),
                    "A service the Claude Code process needs is not ready",
                    RefusalCode::ProviderUnavailable,
                    error,
                ))
            }
            error @ (ClaudeEstablishmentError::Context(_)
            | ClaudeEstablishmentError::Legs(_)
            | ClaudeEstablishmentError::SessionRules(_)
            | ClaudeEstablishmentError::HeldToolCalls(_)
            | ClaudeEstablishmentError::AdvisorRecord(_)
            | ClaudeEstablishmentError::OutputSchema(_)
            | ClaudeEstablishmentError::Port(PortRegistrationError::AlreadyRegistered(
                _,
            ))
            | ClaudeEstablishmentError::Rebind(_)
            | ClaudeEstablishmentError::ConversationUnreadable { .. }
            | ClaudeEstablishmentError::Closed
            | ClaudeEstablishmentError::CommandChannel(_)
            | ClaudeEstablishmentError::ToolServerSecret(_)) => Self::Internal(Box::new(error)),
        }
    }
}
