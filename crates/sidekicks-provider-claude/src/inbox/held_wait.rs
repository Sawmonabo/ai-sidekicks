//! What a session wait answers on Claude Code, where the call is held until an awaited session
//! finishes its turn, needs the person or fails: that session's answer, its question or the
//! failure's cause.

use sidekicks_provider::driver::session_messages::{
    SessionWaitEnd, SessionWaitWording, compose_waiting_on_text,
};

/// Claude Code holds a wait open until its end and offers a listing while it waits.
pub(crate) fn compose_claude_wait_text(wording: SessionWaitWording) -> Option<String> {
    match wording {
        SessionWaitWording::Called { .. } => None,
        SessionWaitWording::Ended { name, end } => Some(compose_claude_wait_end_text(&name, &end)),
        SessionWaitWording::Pending { awaited, now } => {
            Some(compose_waiting_on_text(&awaited, now))
        }
    }
}

/// The text a held wait on `name` answers with once it ends as `end`.
pub(crate) fn compose_claude_wait_end_text(name: &str, end: &SessionWaitEnd) -> String {
    match end {
        SessionWaitEnd::Deleted {} => format!("@{name} deleted"),
        SessionWaitEnd::NotFound {} => format!("@{name} not found"),
        SessionWaitEnd::Finished { answer } => format!("{name} finished: {answer}"),
        SessionWaitEnd::NeedsPerson { what } => format!("{name} needs the person: {what}"),
        SessionWaitEnd::Failed { notice } => format!("{name} failed · {notice}"),
    }
}
