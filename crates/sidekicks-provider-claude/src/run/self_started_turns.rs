//! A turn Claude Code starts by itself, with a message a turn ended without taking or one written
//! for the session's next turn, when a background command it ran ends or when a job it keeps comes
//! due: no run holds the session's turn when it starts, so the session's own run opens for it,
//! awaited on the session's task so no later arrival reaches the run engine before the run exists,
//! and a message written for the next turn is reported taken under that run. The turn starts at
//! the `command_lifecycle` `started` of a command the daemon did not write or wrote for the next
//! turn, which a due job sends before its turn's `system/init`, or at that `system/init`; it is
//! held for the opening from there, so a start of the daemon's waits for the run to hold it, then
//! gives way to it, what it opens with going to that run. A command waiting for its own turn keeps
//! its hold under that run, and the command's own turn opens no run. A paused lead run takes the
//! turn itself, since its pause stops that turn again. A turn whose run cannot open, as one Claude
//! Code starts while a lead run of the session waits on the person, is interrupted, so no turn
//! runs with no run; a run of the daemon's that has not reached Claude Code gives way to the turn
//! instead, so it is never the reason for the interrupt. A turn is interrupted once: its later
//! starting frames, as its `system/init` after a command's `started`, try no open until it ends.

use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};

use serde::Deserialize;
use serde_json::{Map, Value};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_provider::driver::diagnostics::{
    DriverDiagnosticKind, DriverDiagnosticRecord, emit_driver_diagnostic,
};
use sidekicks_provider::lenient_json::read_lenient;
use sidekicks_provider::lenient_object;
use sidekicks_std::error_description::describe_error;
use sidekicks_std::mutex_lock::lock;

use crate::DESCRIPTOR;
use crate::delivery::stream::ClaudeSessionStream;
use crate::delivery::system::{ClaudeCommandLifecycle, read_claude_command_lifecycle};
use crate::event_normalizer::is_claude_result_frame_kind;
use crate::hooks::pause::ClaudeRunPauses;
use crate::intervention::send_claude_interrupt;
use crate::run::routes::{ClaudeRunRoutes, ClaudeTurnOpener};
use crate::run::start::{ClaudeDaemonTurnOpening, ClaudeRunStart};
use crate::session::state::LiveClaudeSession;

// The frame that starts each turn.
const CLAUDE_TURN_START_FRAME_KIND: &str = "system/init";

// The frame that says Claude Code started a command, before that command's turn starts.
const CLAUDE_COMMAND_LIFECYCLE_FRAME_KIND: &str = "command_lifecycle";

#[derive(Default, Deserialize)]
struct TurnStartFrame {
    #[serde(default, deserialize_with = "read_lenient")]
    parent_tool_use_id: Option<String>,
}

lenient_object!(TurnStartFrame);

/// Opens the session's own run for each turn Claude Code starts by itself.
pub(crate) struct ClaudeSelfStartedTurns {
    /// Starts the session's own run.
    pub(crate) start: ClaudeRunStart,
    /// Every session's pauses, whose reported lead pause takes such a turn itself.
    pub(crate) pauses: Arc<Mutex<ClaudeRunPauses>>,
}

impl ClaudeSelfStartedTurns {
    /// Reads one frame on the session's task: the first frame of a turn that no run held the
    /// session's turn for, as it was read and now, gets its run before the frame goes on: the
    /// `started` of a command the daemon did not write or wrote for the next turn, or a
    /// `system/init` that is no helper's aside and that `stream` does not read as opening the
    /// session's own `/compact`'s turn, over the hold of a command waiting for its own turn, the
    /// turn held for it while that run opens; only a fork's predecessor whose hold on the turn the
    /// fork already let go takes no turn, and a run of the daemon's that took the turn first takes
    /// its frames. An open that ends or is dropped with its run not holding the turn lets that hold
    /// go, to the command waiting under it. A run that cannot open, as while a lead run of the
    /// session waits on the person, is recorded, and the turn interrupted unless a run started
    /// meanwhile holds it or the process is not the session's live one, the interrupt's failure
    /// recorded too; a turn so interrupted opens nothing more until its `result` or its command's
    /// end.
    pub(crate) async fn open_for_frame(
        &self,
        live: &Arc<LiveClaudeSession>,
        stream: &ClaudeSessionStream,
        frame_kind: &str,
        text: &str,
        is_run_held_at_read: bool,
    ) {
        let session_id = live.session_id;
        let routes = &self.start.routes;
        if is_claude_result_frame_kind(frame_kind) {
            live.is_self_started_turn_interrupted
                .store(false, Ordering::Relaxed);
            return;
        }
        if !self.is_turn_start(live, stream, frame_kind, text)
            || live
                .is_self_started_turn_interrupted
                .load(Ordering::Relaxed)
            || self.start.slots.is_released_predecessor(live)
            || is_run_held_at_read
            || routes.is_turn_held_by_run(session_id)
        {
            return;
        }
        if lock(&self.pauses)
            .reported_lead_pause(&session_id)
            .copied()
            .is_some_and(|run_id| {
                routes
                    .hold_turn_again(run_id, ClaudeTurnOpener::ClaudeCode)
                    .is_ok()
            })
        {
            return;
        }
        // Held from here until the run takes it, so no start of the daemon's writes into this turn
        // while its run opens; a run of the daemon's that took the turn since takes its frames.
        if routes.hold_turn_for_opening(session_id).is_err() {
            return;
        }
        let opening_hold = ClaudeOpeningHold { routes, session_id };
        let started = self
            .start
            .start_daemon_turn(session_id, ClaudeDaemonTurnOpening::Provider)
            .await;
        // Let go before the interrupt, to the command waiting under it.
        drop(opening_hold);
        let Err(error) = started else {
            return;
        };
        report(
            live,
            frame_kind,
            "no run could open for it",
            &describe_error(&error),
        );
        // A run that started meanwhile holds the turn and takes its frames; a command's hold alone
        // leaves the turn running with no run, so it is interrupted. A process that is not the
        // session's live one is left to the transition that holds its slot.
        let Some(current) = self.start.lead_control(live, None) else {
            return;
        };
        let hook = live.interrupt_hooks.capture(&self.start, live, None);
        match send_claude_interrupt(&self.start, live, false, current, None).await {
            Ok(outcome) => {
                if let Some(hook) = hook {
                    hook.notify(matches!(
                        outcome,
                        crate::intervention::ClaudeInterruptOutcome::Stopped
                    ));
                }
                live.is_self_started_turn_interrupted
                    .store(true, Ordering::Relaxed);
            }
            Err(error) => report(
                live,
                frame_kind,
                "its interrupt failed",
                &describe_error(&error),
            ),
        }
    }

    // Whether a lead frame starts a turn of Claude Code's: a command's `started` the daemon wrote
    // no message for, or one written for the next turn, or a `system/init` that is no helper's
    // aside and that `stream` does not read as opening the session's own `/compact`'s turn. A
    // review's `started` is noted as the opening of the turn it starts, whatever run takes it, and
    // a command's end clears the mark of a turn interrupted for want of a run.
    fn is_turn_start(
        &self,
        live: &LiveClaudeSession,
        stream: &ClaudeSessionStream,
        frame_kind: &str,
        text: &str,
    ) -> bool {
        match frame_kind {
            CLAUDE_COMMAND_LIFECYCLE_FRAME_KIND => {
                let members = serde_json::from_str::<Map<String, Value>>(text).unwrap_or_default();
                match read_claude_command_lifecycle(&members) {
                    Some(ClaudeCommandLifecycle::Started { command_uuid }) => {
                        let session_id = live.session_id;
                        let mut prompts = lock(&self.start.prompts);
                        // Whichever run takes the turn starting now, a review opens it.
                        prompts.note_review_turn_start(session_id, command_uuid);
                        !prompts.was_written(session_id, command_uuid)
                            || prompts.opens_turn_of_its_own(session_id, command_uuid)
                    }
                    Some(
                        ClaudeCommandLifecycle::Completed { .. }
                        | ClaudeCommandLifecycle::Dropped { .. },
                    ) => {
                        live.is_self_started_turn_interrupted
                            .store(false, Ordering::Relaxed);
                        false
                    }
                    None => false,
                }
            }
            CLAUDE_TURN_START_FRAME_KIND => {
                let frame = serde_json::from_str::<TurnStartFrame>(text).unwrap_or_default();
                frame
                    .parent_tool_use_id
                    .is_none_or(|parent| parent.is_empty())
                    && !stream.is_compaction_command_init(text)
            }
            _ => false,
        }
    }
}

// The turn held for a turn Claude Code started by itself while its run opens, let go when dropped,
// so an open that ends or is dropped part way never leaves it standing; a run that took the turn
// keeps it, as only the opening's own hold is let go.
struct ClaudeOpeningHold<'routes> {
    routes: &'routes ClaudeRunRoutes,
    session_id: SessionId,
}

impl Drop for ClaudeOpeningHold<'_> {
    fn drop(&mut self) {
        self.routes.release_opening_hold(self.session_id);
    }
}

/// Records `what` became of a turn no run of the daemon's held on `live`'s process, read off a
/// frame of `raw_wire_type`, and why: one Claude Code started by itself, or one a resumed process
/// ran on a conversation other than the one resumed.
pub(crate) fn report(live: &LiveClaudeSession, raw_wire_type: &str, what: &str, cause: &str) {
    emit_driver_diagnostic(&DriverDiagnosticRecord {
        provider: DESCRIPTOR.provider_id(),
        provider_account_id: Some(live.admitted_provider_account_id()),
        kind: DriverDiagnosticKind::UnmappedWireKind,
        raw_wire_type: Some(raw_wire_type.to_owned()),
        disposition_reason: format!("a turn no run of the daemon's held: {what}"),
        details: Map::from_iter([
            (
                "sessionId".to_owned(),
                Value::from(live.session_id.to_string()),
            ),
            ("cause".to_owned(), Value::from(cause)),
        ]),
    });
}
