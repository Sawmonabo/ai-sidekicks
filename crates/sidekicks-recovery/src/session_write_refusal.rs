//! The one refusal a session with damaged history, or one the restart's pass is still rebuilding,
//! gives each write: at the wire for a call that names it, and at the append for every event of
//! it, whoever writes and however the writer found the session, until the pass comes to settle the
//! session's runs.

use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::recovery::SessionHistoryDamagedRecovery;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_store::events::log_service::{SessionAppendRefusal, SessionWrite};
use sidekicks_store::events::session::skipped_ranges::DAMAGED_EVENTS_SKIPPED_TYPE;

use crate::status::{RecoveryStatusTracker, SessionWriteRefusal};

/// Refuses a call naming the session with `session.rebuilding` while the restart's pass is still
/// rebuilding it, or `session.history.damaged` once its history is damaged; `method` names the
/// call refused.
pub(crate) fn refuse_call_naming_session(
    tracker: &RecoveryStatusTracker,
    session_id: &SessionId,
    method: &str,
) -> Result<(), DomainError> {
    refuse_session_write(tracker, session_id, SessionWrite::Call(method)).map_err(Into::into)
}

/// Calls are refused until recovery ends. The pass can append its own settlement
/// events after rebuilding. Only the skip itself can write through damaged history.
pub fn refuse_session_write(
    tracker: &RecoveryStatusTracker,
    session_id: &SessionId,
    write: SessionWrite<'_>,
) -> Result<(), SessionAppendRefusal> {
    let (name, refusal) = match write {
        SessionWrite::Call(method) => (method, tracker.read_session_call_refusal(session_id)),
        SessionWrite::Append(event) if event == DAMAGED_EVENTS_SKIPPED_TYPE.as_str() => {
            return Ok(());
        }
        SessionWrite::Append(event) => (event, tracker.read_session_append_refusal(session_id)),
    };
    refusal.map_or(Ok(()), |reason| Err(session_write_refusal(reason, name)))
}

fn session_write_refusal(refusal: SessionWriteRefusal, write: &str) -> SessionAppendRefusal {
    match refusal {
        SessionWriteRefusal::Rebuilding(details) => SessionAppendRefusal::Rebuilding {
            message: format!(
                "Session {} is not taking {write}: the restart's recovery is rebuilding it",
                details.session_id
            ),
            details,
        },
        SessionWriteRefusal::HistoryDamaged(details) => {
            let damage = match details.recovery {
                SessionHistoryDamagedRecovery::Degraded => "degraded",
                SessionHistoryDamagedRecovery::Damaged => "damaged",
            };
            SessionAppendRefusal::HistoryDamaged {
                message: format!(
                    "Session {} is not taking {write}: its history is damaged ({damage})",
                    details.session_id
                ),
                details,
            }
        }
    }
}
