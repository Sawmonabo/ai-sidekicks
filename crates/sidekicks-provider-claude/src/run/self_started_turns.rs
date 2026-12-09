//! A turn Claude Code starts by itself, with a message a turn ended without taking or when a
//! background command it ran ends: no run holds the session's turn when its `system/init` arrives,
//! so the session's own run opens for it, awaited on the session's task so no later arrival reaches
//! the run engine before the run exists. A command waiting for its own turn keeps its hold under
//! that run, and the command's own turn opens no run. A paused lead run takes the turn itself,
//! since its pause stops that turn again. A turn whose run cannot open is interrupted, so no turn
//! runs with no run.

use std::sync::{Arc, Mutex};

use serde::Deserialize;
use serde_json::{Map, Value};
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
use crate::run::routes::ClaudeTurnOpener;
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
    /// over the hold of a command waiting for its own turn; only a fork's predecessor whose hold
    /// on the turn the fork already let go takes no turn. A run that cannot open is recorded, and
    /// the turn interrupted unless a run started meanwhile holds it or the process is not the
    /// session's live one; the interrupt's failure is recorded too.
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
        let Err(error) = self
            .start
            .start_daemon_turn(session_id, ClaudeDaemonTurnOpening::Provider)
            .await
        else {
            return;
        };
        report(live, "no run could open for it", &describe_error(&error));
        // A run that started meanwhile holds the turn and takes its frames; a command's hold alone
        // leaves the turn running with no run, so it is interrupted. A process that is not the
        // session's live one is left to the transition that holds its slot.
        if routes.is_turn_held_by_run(session_id) || !self.start.is_live(live) {
            return;
        }
        if let Err(error) = send_claude_interrupt(live, false).await {
            report(live, "its interrupt failed", &describe_error(&error));
        }
    }
}

fn report(live: &LiveClaudeSession, what: &str, cause: &str) {
    emit_driver_diagnostic(&DriverDiagnosticRecord {
        provider: DESCRIPTOR.provider_id(),
        provider_account_id: Some(live.admitted_provider_account_id()),
        kind: DriverDiagnosticKind::UnmappedWireKind,
        raw_wire_type: Some(CLAUDE_TURN_START_FRAME_KIND.to_owned()),
        disposition_reason: format!("a turn Claude Code started by itself: {what}"),
        details: Map::from_iter([
            (
                "sessionId".to_owned(),
                Value::from(live.session_id.to_string()),
            ),
            ("cause".to_owned(), Value::from(cause)),
        ]),
    });
}
