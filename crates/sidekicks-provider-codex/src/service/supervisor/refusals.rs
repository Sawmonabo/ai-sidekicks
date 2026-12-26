//! What a caller waiting on a Codex service's start is refused with: a start's own typed refusal
//! passed through as it was raised, any other start failure as the service being unavailable.

use std::sync::Arc;

use sidekicks_ipc::domain_error::DomainError;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::error_causes::provider_process_ended;

use super::{CodexService, CodexServiceAvailability};
use crate::session::errors::CodexError;

impl CodexService {
    /// A failed launch or a crash loop must recover before accepting more work.
    /// An ordinary stopped service still waits for the run's own memory admission.
    pub(crate) fn needs_recovery(&self) -> Result<bool, CodexError> {
        match &*self.availability.borrow() {
            CodexServiceAvailability::CrashLoop(_) | CodexServiceAvailability::StartFailed(_) => {
                Ok(true)
            }
            CodexServiceAvailability::ShutDown => Err(shut_down_refusal()),
            CodexServiceAvailability::Up
            | CodexServiceAvailability::Stopped
            | CodexServiceAvailability::Starting
            | CodexServiceAvailability::Reconnecting
            | CodexServiceAvailability::Restarting
            | CodexServiceAvailability::Stopping => Ok(false),
        }
    }
}

/// A start's failure shared by every caller that waited on it.
#[derive(Debug, thiserror::Error)]
#[error(transparent)]
pub(crate) struct SharedCodexError(
    /// The failure, as the start raised it.
    pub(crate) Arc<CodexError>,
);

/// What a caller that waited on a start reads of its `failure`: a refusal a client reads by its
/// code, such as no account registered or an API key that could not be read, keeps its code, the
/// shared failure kept as its cause; every other failure reads as the service not starting.
pub(crate) fn start_failure(failure: Arc<CodexError>) -> CodexError {
    if let CodexError::Driver(DriverError::Refused(refusal)) = &*failure {
        return CodexError::Driver(DriverError::from(DomainError {
            message: refusal.message.clone(),
            code: refusal.code,
            detail: refusal.detail.clone(),
            source: Some(Box::new(SharedCodexError(Arc::clone(&failure)))),
        }));
    }
    CodexError::Transport {
        detail: "The Codex service could not be started.".to_owned(),
        cause: Some(Box::new(SharedCodexError(failure))),
    }
}

/// A start or restart this caller waited for ended in another process exit.
pub(super) fn process_ended() -> CodexError {
    CodexError::Driver(
        provider_process_ended(&crate::DESCRIPTOR.provider_id(), crash_loop_refusal()).into(),
    )
}

/// The refusal of a service that ended too many times in a short window.
pub(crate) fn crash_loop_refusal() -> CodexError {
    CodexError::Transport {
        detail: "The Codex service ended too many times in a short window and was not restarted."
            .to_owned(),
        cause: None,
    }
}

/// The refusal of a service shut down with the daemon.
pub(crate) fn shut_down_refusal() -> CodexError {
    CodexError::Transport {
        detail: "The Codex service was shut down with the daemon.".to_owned(),
        cause: None,
    }
}
