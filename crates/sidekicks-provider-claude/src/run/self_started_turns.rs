//! A turn Claude Code starts by itself, with a message a turn ended without taking, when a
//! background command it ran ends or when a job it keeps comes due: no run holds the session's turn
//! when its `system/init` arrives, so the session's own run opens for it, awaited on the session's
//! task so no later arrival reaches the run engine before the run exists. The turn is held for that
//! opening from its `system/init`, so a start of the daemon's waits for the run to hold it, then
//! gives way to it, what it opens with going to that run. A command waiting for its own turn keeps
//! its hold under that run, and the command's own turn opens no run. A paused lead run takes the
//! turn itself, since its pause stops that turn again. A turn whose run cannot open, as one Claude
//! Code starts while a lead run of the session waits on the person, is interrupted, so no turn
//! runs with no run; a run of the daemon's that has not reached Claude Code gives way to the turn
//! instead, so it is never the reason for the interrupt.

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
use crate::hooks::pause::ClaudeRunPauses;
use crate::intervention::send_claude_interrupt;
use crate::run::routes::{ClaudeRunRoutes, ClaudeTurnOpener};
use crate::run::start::{ClaudeDaemonTurnOpening, ClaudeRunStart};
use crate::session::state::LiveClaudeSession;

// The frame that starts each turn.
const CLAUDE_TURN_START_FRAME_KIND: &str = "system/init";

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
    /// Reads one frame on the session's task: a turn's `system/init` that no run held the
    /// session's turn for, as it was read and now (a helper's aside), and that `stream` does not
    /// read as opening the session's own `/compact`'s turn, gets its run before the frame goes on,
    /// over the hold of a command waiting for its own turn, the turn held for it while that run
    /// opens; only a fork's predecessor whose hold on the turn the fork already let go takes no
    /// turn, and a run of the daemon's that took the turn first takes its frames. An open that ends
    /// or is dropped with its run not holding the turn lets that hold go, to the command waiting
    /// under it. A run that cannot open, as while a lead run of the session waits on the person,
    /// is recorded, and the turn interrupted unless a run started meanwhile holds it or the process
    /// is not the session's live one, the interrupt's failure recorded too.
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
        if frame_kind != CLAUDE_TURN_START_FRAME_KIND
            || self.start.slots.is_released_predecessor(live)
            || is_run_held_at_read
            || routes.is_turn_held_by_run(session_id)
        {
            return;
        }
        let frame = serde_json::from_str::<TurnStartFrame>(text).unwrap_or_default();
        if frame
            .parent_tool_use_id
            .is_some_and(|parent| !parent.is_empty())
            || stream.is_compaction_command_init(text)
        {
            return;
        }
        let paused = lock(&self.pauses).reported_lead_pause(&session_id).copied();
        if paused.is_some_and(|run_id| {
            routes
                .hold_turn_again(run_id, ClaudeTurnOpener::ClaudeCode)
                .is_ok()
        }) {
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
        let cause = describe_error(&error);
        report(
            live,
            CLAUDE_TURN_START_FRAME_KIND,
            "no run could open for it",
            &cause,
        );
        // A run that started meanwhile holds the turn and takes its frames; a command's hold alone
        // leaves the turn running with no run, so it is interrupted. A process that is not the
        // session's live one is left to the transition that holds its slot.
        if routes.is_turn_held_by_run(session_id) || !self.start.is_live(live) {
            return;
        }
        if let Err(error) = send_claude_interrupt(live, false).await {
            let cause = describe_error(&error);
            report(
                live,
                CLAUDE_TURN_START_FRAME_KIND,
                "its interrupt failed",
                &cause,
            );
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
