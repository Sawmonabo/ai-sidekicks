//! The one refusal a session with damaged history, or one the restart's pass is still rebuilding,
//! gives each write: at the wire for a call that names it, and at the append for every event of
//! it, whoever writes and however the writer found the session, until the pass comes to settle the
//! session's runs.

use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::recovery::SessionHistoryDamagedRecovery;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_store::events::log_service::SessionAppendRefusal;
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
    tracker
        .read_session_call_refusal(session_id)
        .map_or(Ok(()), |refusal| {
            Err(session_write_refusal(refusal, method).into())
        })
}

/// Refuses an event of a session whose history is damaged with `session.history.damaged`, except
/// the one event that continues it from its last good point, and an event of a session the
/// restart's pass is still rebuilding and has yet to settle the runs of with `session.rebuilding`.
pub fn refuse_session_event(
    tracker: &RecoveryStatusTracker,
    session_id: &SessionId,
    event_type: &str,
) -> Result<(), SessionAppendRefusal> {
    if event_type == DAMAGED_EVENTS_SKIPPED_TYPE.as_str() {
        return Ok(());
    }
    tracker
        .read_session_append_refusal(session_id)
        .map_or(Ok(()), |refusal| {
            Err(session_write_refusal(refusal, event_type))
        })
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
