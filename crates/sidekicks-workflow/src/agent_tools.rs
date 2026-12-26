//! The workflow tools an agent calls from its session: the inputs of those whose input is not their
//! method's request.

use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_store::events::log_service::admission::AppendCancellation;

pub mod callback;
pub mod inputs;

mod library;
mod runs;

/// Keep callback withdrawal distinct from a failed write or a stopped service.
pub(crate) fn expired() -> DomainError {
    DomainError::new(
        "The caller or its permissions changed. Request this action again.",
        RefusalCode::AuthCallerRefused,
    )
}

/// Refuse an unissued effect when the invoking run or its authority has changed.
pub(crate) fn admit(cancel: Option<&AppendCancellation>) -> Result<(), DomainError> {
    if cancel.is_some_and(AppendCancellation::is_canceled) {
        return Err(expired());
    }
    Ok(())
}
