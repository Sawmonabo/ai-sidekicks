//! Stopping one Codex turn with `turn/interrupt`, which Codex answers once the turn aborted; the
//! turn's own `turn/completed` follows, which is when it has ended. A conversation's running turn
//! is found as its newest one and stopped the same way.

use crate::app_server_protocol::{TURN_INTERRUPT_METHOD, TurnInterruptParams};
use crate::session::errors::{CODEX_INVALID_REQUEST_CODE, CodexError};
use crate::session::history::read_codex_newest_turn;
use crate::session::owed_turn_ends::read_codex_listed_turn;
use crate::transport::connection::CodexAppServerConnection;
use crate::turn_evidence::CodexTurnStatus;

/// Codex's words when the conversation runs no turn, or the turn named is the one that just ended.
const NO_ACTIVE_TURN_MESSAGE: &str = "no active turn to interrupt";

/// How Codex answered an interrupt of a turn.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CodexTurnInterrupt {
    /// Codex stopped the turn; its `turn/completed` follows, ending `interrupted`.
    Stopped,
    /// The turn had already ended by itself; its `turn/completed` carries that end's own status.
    AlreadyEnded,
}

/// How a conversation's newest turn stood when its running turn's interrupt was asked for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum CodexRunningTurnInterrupt {
    /// No turn owned by this interrupt was found, so nothing was sent.
    NoTurn,
    /// Nothing was sent because the newest turn was not running. Holds the
    /// status it was listed with, `None` for a status Codex added.
    Untouched(Option<CodexTurnStatus>),
    /// The newest turn was running, and Codex answered its interrupt so.
    Running(CodexTurnInterrupt, String),
}

/// Asks Codex to stop the turn `turn_id` of the conversation `thread_id`, answering whether it
/// stopped it or the turn had already ended. A turn that is not the one running fails, as every
/// other failure of the request does.
pub(crate) async fn interrupt_codex_turn(
    connection: &CodexAppServerConnection,
    thread_id: &str,
    turn_id: &str,
) -> Result<CodexTurnInterrupt, CodexError> {
    // An empty id requests an untargeted startup interrupt in Codex.
    if turn_id.trim().is_empty() {
        return Err(CodexError::Transport {
            detail: "The turn to interrupt has no id.".to_owned(),
            cause: None,
        });
    }
    let interrupted = connection
        .request(
            TURN_INTERRUPT_METHOD,
            &TurnInterruptParams {
                thread_id: thread_id.to_owned(),
                turn_id: turn_id.to_owned(),
            },
        )
        .await;
    match interrupted {
        Ok(_reply) => Ok(CodexTurnInterrupt::Stopped),
        Err(CodexError::ProviderRequest { code, message, .. })
            if code == CODEX_INVALID_REQUEST_CODE && message.contains(NO_ACTIVE_TURN_MESSAGE) =>
        {
            Ok(CodexTurnInterrupt::AlreadyEnded)
        }
        Err(error) => Err(error),
    }
}

/// Interrupts the newest turn of `thread_id` only while it still belongs to this
/// request. Checks ownership after the read and immediately before the interrupt.
/// Fails as the read or the interrupt fails.
pub(crate) async fn interrupt_codex_running_turn(
    connection: &CodexAppServerConnection,
    thread_id: &str,
    owns_turn: impl FnOnce(&str) -> bool,
) -> Result<CodexRunningTurnInterrupt, CodexError> {
    let Some(newest) = read_codex_newest_turn(connection, thread_id).await? else {
        return Ok(CodexRunningTurnInterrupt::NoTurn);
    };
    let status = read_codex_listed_turn(&newest.turn).status;
    if !owns_turn(&newest.id) {
        return Ok(CodexRunningTurnInterrupt::NoTurn);
    }
    if status != Some(CodexTurnStatus::InProgress) {
        return Ok(CodexRunningTurnInterrupt::Untouched(status));
    }
    interrupt_codex_turn(connection, thread_id, &newest.id)
        .await
        .map(|answer| CodexRunningTurnInterrupt::Running(answer, newest.id))
}
