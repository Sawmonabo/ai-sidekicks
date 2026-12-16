//! Settles a turn's output speed and any pending compaction once its last frame arrives.

use std::sync::Arc;

use sidekicks_provider::compaction_wait::{CompactionTurnEnd, PendingCompactionRegistry};
use sidekicks_provider::port::run_host::RunHost;

use crate::handshake_register::ClaudeHandshakeRegister;
use crate::session::state::LiveClaudeSession;

/// What a turn's settlement settles through.
pub(crate) struct ClaudeTurnSettlement {
    /// Each process's handshake, which holds the output speed a run's turn ran at.
    pub(crate) handshakes: Arc<ClaudeHandshakeRegister>,
    /// The run engine, which records that output speed.
    pub(crate) engine: Arc<dyn RunHost>,
    /// The compaction waits, which the end of a compaction's own turn and the end of the session's
    /// own process settle.
    pub(crate) pending_compactions: PendingCompactionRegistry,
}

impl ClaudeTurnSettlement {
    /// Settles the live session's turn on the session's task, the compaction's wait ending as
    /// `compaction_end` reads the turn where that turn is the session's own `/compact`'s.
    pub(crate) async fn settle_turn(
        &self,
        live: &LiveClaudeSession,
        compaction_end: Option<CompactionTurnEnd>,
    ) {
        if let Some(servers) = &live.tool_servers {
            servers.refresh_browser_tools();
        }
        let session_id = live.session_id;
        // A turn that ended before its handshake reported settles on the state the process holds.
        if let Some(settled) = self
            .handshakes
            .settle_run_output_speed(session_id, &live.provider_session_id)
            && let Err(error) = self
                .engine
                .record_settled_output_speed(session_id, settled.run_id, settled.state)
                .await
        {
            tracing::warn!(
                session_id = %session_id,
                error = &*error as &(dyn std::error::Error + 'static),
                "the run engine could not record the output speed a Claude Code turn ran at"
            );
        }
        // Only the command's own turn ends the wait, whose boundary came first if it compacted.
        if let Some(compaction_end) = compaction_end {
            self.pending_compactions
                .observe_turn_end(&session_id.to_string(), compaction_end);
        }
    }
}
