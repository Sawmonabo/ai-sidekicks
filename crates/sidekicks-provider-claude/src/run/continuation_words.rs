//! The words a Claude lead's continue owes once the daemon's restart cut its pause: Claude Code's
//! own continuation text, sent as the lead's first user message, so the lead picks up its cut work
//! as Claude Code itself resumes a conversation.

use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::outbound_text::{OutboundText, OutboundTextOrigin};

use crate::run::controls::ClaudeRunControls;
use crate::session::state::LiveClaudeSession;

/// Claude Code's own continuation text, the message it sends a resumed conversation by default.
pub(crate) const CLAUDE_CONTINUATION_TEXT: &str = "Continue from where you left off.";

impl ClaudeRunControls {
    /// Writes Claude Code's continuation words to `run_id` on `live` as the daemon's own message,
    /// never drawn as the person's. Fails as the write fails.
    pub(super) async fn write_continuation_words(
        &self,
        live: &LiveClaudeSession,
        run_id: RunId,
    ) -> Result<(), DriverError> {
        let words = OutboundText {
            text: CLAUDE_CONTINUATION_TEXT.to_owned(),
            origin: OutboundTextOrigin::SystemNarration,
        };
        self.write_message(
            live,
            run_id,
            &words,
            mint_uuid_v7().to_string(),
            Vec::new(),
            false,
        )
        .await
        .map_err(DriverError::from)
    }
}
