//! A compaction the person asks for on Claude Code: its own `/compact` command, which Claude Code
//! runs as a turn of its own, so the command holds the session's turn until that turn settles or
//! Claude Code drops the command before its turn started. It is applied only on the typed
//! compaction frame that proves it ran.

use serde_json::{Map, Value, json};
use sidekicks_contracts::provider::driver::compaction::{
    CompactionFailure, CompactionRefusal, SessionContextCompactResponse,
};
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_provider::compaction_wait::PendingCompactionRegistry;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::diagnostics::{
    DriverDiagnosticKind, DriverDiagnosticRecord, emit_driver_diagnostic,
};
use sidekicks_provider::outbound_text::{OutboundText, OutboundTextOrigin};
use sidekicks_std::error_description::describe_error;

use crate::DESCRIPTOR;
use crate::run::start::ClaudeRunStart;
use crate::session::state::LiveClaudeSession;
use crate::session::transport::user_message::{
    ClaudeWriteAttempt, ClaudeWriteDelivery, compose_claude_user_frame,
};

pub(crate) mod summary;

/// Claude Code's compaction command, bare, as `system/init` lists `slash_commands`.
pub(crate) const CLAUDE_COMPACTION_COMMAND_NAME: &str = "compact";

/// Sends `/compact` on a live session whose handshake lists it and answers `applied` only on the
/// typed compaction frame, recording every other end as a diagnostic. Fails with
/// `DriverError::SessionTurnInFlight`, nothing sent, while a turn of the session is held or the
/// session's own last `/compact` is still outstanding.
pub(crate) async fn compact_claude_context(
    live: &LiveClaudeSession,
    start: &ClaudeRunStart,
    pending_compactions: &PendingCompactionRegistry,
) -> Result<SessionContextCompactResponse, DriverError> {
    let session_id = live.session_id;
    let routes = &*start.routes;
    if !start.lists_command(live, CLAUDE_COMPACTION_COMMAND_NAME) {
        return Ok(SessionContextCompactResponse::Refused {
            reason: CompactionRefusal::CommandAbsent,
        });
    }
    let stream = start.streams.get(session_id);
    // Held before the write, so no run starts into the command's turn, whose `result` would end
    // it; a command whose `result` freed the hold before its own turn settled still counts.
    if routes.is_turn_held(session_id)
        || stream
            .as_ref()
            .is_some_and(|stream| stream.is_compaction_command_outstanding())
        || routes.hold_turn_for_command(session_id).is_err()
    {
        return Err(DriverError::SessionTurnInFlight { session_id });
    }
    // Armed before the write so a fast compaction is not lost; dropped, it is withdrawn.
    let wait = pending_compactions.arm(&session_id.to_string());
    let command_uuid = mint_uuid_v7().to_string();
    // Claude Code names the command's turn by the uuid it was written under, which the stream
    // knows before Claude Code can start it.
    if let Some(stream) = &stream {
        stream.expect_compaction_command(&command_uuid);
    }
    let frame = compose_claude_user_frame(
        &OutboundText {
            text: format!("/{CLAUDE_COMPACTION_COMMAND_NAME}"),
            origin: OutboundTextOrigin::DriverCommand,
        },
        command_uuid,
        Vec::new(),
    );
    if let ClaudeWriteAttempt::Failed { delivery, cause } =
        live.channel.write_user_frame(frame).await
    {
        // Text that never left starts no turn to release the hold; bytes that may have been taken
        // can still start one, whose end releases it.
        if delivery == ClaudeWriteDelivery::Unsent {
            routes.release_command_turn(session_id);
            if let Some(stream) = &stream {
                stream.forget_compaction_command();
            }
        }
        drop(wait);
        record_wait_end(
            live,
            describe_error(&cause),
            CompactionFailure::ProviderError,
            Some(match delivery {
                ClaudeWriteDelivery::Unsent => "unsent",
                ClaudeWriteDelivery::Indeterminate => "indeterminate",
            }),
        );
        return Ok(SessionContextCompactResponse::Failed {
            reason: CompactionFailure::ProviderError,
            detail: None,
        });
    }
    let terminal = wait.settled().await;
    let failure_detail = terminal.failure_detail();
    let answer = terminal.into_response();
    if let (Some(failure_detail), SessionContextCompactResponse::Failed { reason, .. }) =
        (failure_detail, &answer)
    {
        record_wait_end(live, failure_detail.to_owned(), *reason, None);
    }
    Ok(answer)
}

// An applied compaction is ordinary success; every other end is recorded under its failure's wire
// word, a failed write with how far it got: `unsent` never reached Claude Code, `indeterminate`
// may have run with its answer lost.
fn record_wait_end(
    live: &LiveClaudeSession,
    reason: String,
    failure: CompactionFailure,
    delivery: Option<&str>,
) {
    let mut details = Map::from_iter([
        (
            "sessionId".to_owned(),
            Value::from(live.session_id.to_string()),
        ),
        ("terminal".to_owned(), json!(failure)),
    ]);
    if let Some(delivery) = delivery {
        details.insert("delivery".to_owned(), Value::from(delivery));
    }
    emit_driver_diagnostic(&DriverDiagnosticRecord {
        provider: DESCRIPTOR.provider_id(),
        provider_account_id: Some(live.admitted_provider_account_id()),
        kind: DriverDiagnosticKind::CompactionWaitTerminal,
        raw_wire_type: None,
        disposition_reason: reason,
        details,
    });
}
