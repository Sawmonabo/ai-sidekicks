//! Start a queue-admitted approval on the agent's resumed conversation.

use std::sync::Arc;

use sidekicks_contracts::run::id::RunId;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::run_control::DaemonTurnBinding;
use sidekicks_provider::outbound_text::OutboundText;

use super::{ClaudeNarrationTarget, ClaudeRunStart, OpeningSource};
use crate::run::routes::ClaudeBoundRun;
use crate::session::state::LiveClaudeSession;

impl ClaudeRunStart {
    /// The queue already opened and bound this independent turn. A process move before
    /// the input reaches its writer invalidates the guarded narration.
    pub(crate) async fn open_approved_turn(
        &self,
        live: &Arc<LiveClaudeSession>,
        run_id: RunId,
        binding: &DaemonTurnBinding,
        target: ClaudeNarrationTarget,
        text: &OutboundText,
        uuid: String,
    ) -> Result<(), DriverError> {
        self.open_turn(
            live,
            ClaudeBoundRun {
                run_id,
                binding_id: binding.binding_id.clone(),
            },
            text,
            uuid,
            Vec::new(),
            OpeningSource::Narration(target, &binding.delivery),
        )
        .await
        .map(drop)
    }
}
