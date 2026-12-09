//! A Claude Code turn that settled on its terminal frame: the output speed it ran at is settled,
//! the session's own `/compact`'s turn ends its compaction's wait uncompacted with Claude Code's
//! words for why where its compaction did not already apply it (a drop of that command before its
//! turn started, which no turn follows, ends the wait on the stream instead), and helper starts
//! the turn held are let go. It releases no turn hold: the process's reader released the lead's
//! at the `result` that ended the turn, and a run another caller started since keeps the hold it
//! took. Whether a pending relaunch may go is read from the hold afterwards.

use std::sync::{Arc, Mutex};

use sidekicks_provider::compaction_wait::{CompactionTurnEnd, PendingCompactionRegistry};
use sidekicks_provider::port::run_host::RunHost;
use sidekicks_std::mutex_lock::lock;

use crate::handshake_register::ClaudeHandshakeRegister;
use crate::hooks::helper_limit::{ClaudeHelperLimit, answer_admitted_starts};
use crate::run::routes::ClaudeRunRoutes;
use crate::session::state::LiveClaudeSession;

/// What a turn's settlement settles through.
pub(crate) struct ClaudeTurnSettlement {
    /// Each process's handshake, which holds the output speed a run's turn ran at.
    pub(crate) handshakes: Arc<ClaudeHandshakeRegister>,
    /// The run engine, which records that output speed.
    pub(crate) engine: Arc<dyn RunHost>,
    /// The runs bound to each session.
    pub(crate) routes: Arc<ClaudeRunRoutes>,
    /// Each session's helper limit and the starts it holds.
    pub(crate) helpers: Arc<Mutex<ClaudeHelperLimit>>,
    /// The compaction waits, which the end of a compaction's own turn settles.
    pub(crate) pending_compactions: PendingCompactionRegistry,
}

impl ClaudeTurnSettlement {
    /// Settles the live session's turn on the session's task, the compaction's wait ending as
    /// `compaction_end` reads the turn where that turn is the session's own `/compact`'s, and
    /// answers whether nothing holds the session's turn now, so a relaunch that waited may go.
    pub(crate) async fn settle_turn(
        &self,
        live: &LiveClaudeSession,
        compaction_end: Option<CompactionTurnEnd>,
    ) -> bool {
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
        // Only the command's own turn ends the wait, whose boundary came first if it compacted; a
        // turn that ended as the command was written is another's.
        if let Some(compaction_end) = compaction_end {
            self.pending_compactions
                .observe_turn_end(&session_id.to_string(), compaction_end);
        }
        let admitted = lock(&self.helpers).turn_ended(&session_id);
        answer_admitted_starts(&session_id, admitted).await;
        !self.routes.is_turn_held(session_id)
    }
}
