//! A compaction the person asks for on Claude Code: its own `/compact` command, which Claude Code
//! runs as a turn of its own, so the command holds the session's turn, under the uuid it was
//! written with, until the `result` naming that uuid, its drop before its turn started, a write of
//! it that never left or the process's end; a cut of the conversation in place keeps it. It is
//! applied only on the typed compaction frame of the command's own turn, which proves it ran. A
//! queued run the compaction runs first for is routed to the session until the call ends, so the
//! steers handed to it follow the command once it is written.

use std::sync::Arc;

use serde_json::{Map, Value, json};
use sidekicks_contracts::provider::driver::compaction::{
    CompactionAnswer, CompactionFailure, CompactionRefusal,
};
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_provider::compaction_wait::PendingCompactionRegistry;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::diagnostics::{
    DriverDiagnosticKind, DriverDiagnosticRecord, emit_driver_diagnostic,
};
use sidekicks_provider::driver::error_causes::session_process_unavailable;
use sidekicks_provider::outbound_text::{OutboundText, OutboundTextOrigin};
use sidekicks_std::error_description::describe_error;
use sidekicks_std::mutex_lock::lock;
use uuid::Uuid;

use crate::DESCRIPTOR;
use crate::run::start::{ClaudeRunStart, claude_session_unavailable};
use crate::session::errors::ClaudeSessionUnavailableReason;
use crate::session::restart::ClaudeSessionRestarts;
use crate::session::state::LiveClaudeSession;
use crate::session::transport::user_message::{
    ClaudeWriteAttempt, ClaudeWriteDelivery, compose_claude_user_frame,
};

pub(crate) mod bound;
pub(crate) mod summary;

/// Claude Code's compaction command, bare, as `system/init` lists `slash_commands`.
pub(crate) const CLAUDE_COMPACTION_COMMAND_NAME: &str = "compact";

/// Whether `named`, a message uuid as Claude Code wrote it in a frame, is `command_uuid`, the
/// uuid the session's own `/compact` was written under.
pub(crate) fn names_compaction_command(named: &str, command_uuid: Uuid) -> bool {
    Uuid::parse_str(named).is_ok_and(|named| named == command_uuid)
}

/// Sends `/compact` on a live session whose handshake lists it and answers `applied` only on the
/// typed compaction frame of the command's own turn, recording every other end as a diagnostic;
/// `run_id`, the queued run it runs first for, is routed to the session until the answer.
/// Fails, nothing sent, with the provider-neutral process-unavailable refusal while the session has
/// no stream of its process (that process starting or ending), and
/// `DriverError::SessionTurnInFlight` while a turn of the session is held or the session's own last
/// `/compact` is still outstanding. A write that never left
/// answers `failed` at once and lets the command's hold go, `restarts` starting a move parked for
/// the turn as a settled turn does; a write that may have left waits for Claude Code's own end of
/// the command, as a sent one does.
pub(crate) async fn compact_claude_context(
    live: &Arc<LiveClaudeSession>,
    start: &ClaudeRunStart,
    restarts: &Arc<ClaudeSessionRestarts>,
    pending_compactions: &PendingCompactionRegistry,
    run_id: Option<RunId>,
) -> Result<CompactionAnswer, DriverError> {
    let session_id = live.session_id;
    let routes = &*start.routes;
    if !start.lists_command(live, CLAUDE_COMPACTION_COMMAND_NAME) {
        return Ok(CompactionAnswer::Refused {
            reason: CompactionRefusal::CommandAbsent,
        });
    }
    // A relaunch can replace the process after the queue checked the saved binding.
    restarts.check_live_writer(live).await?;
    // Only the stream reads the command's turn and its boundary, so a session without one is
    // refused.
    let Some(stream) = start.streams.get(session_id) else {
        let unavailable = claude_session_unavailable(
            ClaudeSessionUnavailableReason::NoLiveSession,
            session_id,
            None,
        );
        return Err(session_process_unavailable(session_id)
            .with_source(unavailable)
            .into());
    };
    // Claude Code names the command's turn by the uuid it was written under, so the hold and the
    // stream know it before Claude Code can start that turn.
    let command_uuid = mint_uuid_v7();
    // Routed before the turn's hold, the change the queue hands behind the command on.
    let compaction_run = run_id.map(|run_id| routes.keep_compaction_run(session_id, run_id));
    // Held before the write, so no run starts into the command's turn, and refused while a run or
    // a command holds it; a command whose `result` freed the hold before its own turn settled
    // still counts.
    if stream.is_compaction_command_outstanding()
        || routes
            .hold_turn_for_command(session_id, command_uuid)
            .is_err()
    {
        return Err(DriverError::SessionTurnInFlight { session_id });
    }
    // Armed before the write so a fast compaction is not lost; dropped, it is withdrawn.
    let wait = pending_compactions.arm(&session_id.to_string());
    stream.expect_compaction_command(command_uuid);
    // Newest before the write, since Claude Code may take it first and refuses a cut naming an
    // older message as the last one seen.
    lock(&start.prompts).record_written_command(session_id, &command_uuid.to_string());
    let mut frame = compose_claude_user_frame(
        &OutboundText {
            text: format!("/{CLAUDE_COMPACTION_COMMAND_NAME}"),
            origin: OutboundTextOrigin::DriverCommand,
        },
        command_uuid.to_string(),
        Vec::new(),
    );
    frame.continuation = crate::run::start::ClaudeCommandCheck::Builtin(
        CLAUDE_COMPACTION_COMMAND_NAME,
    )
    .guard(start, live, None, |_| {});
    let write_error = match start.write_follow_up(live, frame).await {
        ClaudeWriteAttempt::Failed {
            delivery: ClaudeWriteDelivery::Unsent,
            cause,
        } => {
            // Text that never left starts no turn, so its hold goes at once.
            routes.release_command_turn(session_id, command_uuid);
            lock(&start.prompts).record_dropped(session_id, &command_uuid.to_string());
            stream.forget_compaction_command();
            restarts.start_moves_waiting_for_turn(live);
            drop(wait);
            // A lost writer or replaced process refused dispatch. Keep the
            // original refusal so the queue can wait with the same item.
            let cause = match cause.downcast::<DriverError>() {
                Ok(refusal) => return Err(refusal),
                Err(cause) => cause,
            };
            record_wait_end(
                live,
                describe_error(&cause),
                CompactionFailure::ProviderError,
                Some("unsent"),
                None,
            );
            return Ok(CompactionAnswer::Failed {
                reason: CompactionFailure::ProviderError,
                detail: None,
            });
        }
        // Bytes that may have been taken keep the hold, the uuid and the wait: a line the writer
        // finishes is Claude Code's, which ends the command itself, and a line cut short closes the
        // process's input, which ends the process.
        ClaudeWriteAttempt::Failed {
            delivery: ClaudeWriteDelivery::Indeterminate,
            cause,
        } => Some(describe_error(&cause)),
        ClaudeWriteAttempt::Written => {
            if let Some(compaction_run) = &compaction_run {
                compaction_run.note_written();
            }
            None
        }
    };
    let terminal = wait.settled().await;
    let failure_detail = terminal.failure_detail();
    let answer = terminal.into_answer();
    if let (Some(failure_detail), CompactionAnswer::Failed { reason, .. }) =
        (failure_detail, &answer)
    {
        let delivery = write_error.is_some().then_some("indeterminate");
        record_wait_end(
            live,
            failure_detail.to_owned(),
            *reason,
            delivery,
            write_error,
        );
    }
    Ok(answer)
}

// An applied compaction is ordinary success; every other end is recorded under its failure's wire
// word, a failed write with how far it got and, where Claude Code's own end came after it, the
// write's error: `unsent` never reached Claude Code, `indeterminate` may have.
fn record_wait_end(
    live: &LiveClaudeSession,
    reason: String,
    failure: CompactionFailure,
    delivery: Option<&str>,
    write_error: Option<String>,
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
    if let Some(write_error) = write_error {
        details.insert("writeError".to_owned(), Value::from(write_error));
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
