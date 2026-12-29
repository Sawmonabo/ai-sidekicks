//! The main transcript can record an input even when Claude Code omits its replay.

use std::collections::HashSet;

use uuid::Uuid;

use super::{ClaudeOwnDelivery, ClaudeSessionArrival, ClaudeSessionListener, MirrorEntry};
use crate::session::conversation_file::record::recorded_prompt_inputs;

impl ClaudeSessionListener {
    // Require an outstanding write at read time. The session task will spend
    // its receipt in arrival order, once, alongside native echoes and drops.
    pub(super) fn take_mirrored_prompt(&self, entry: &MirrorEntry<'_>) {
        if !self
            .stream
            .lock_prompts()
            .has_unreported_prompts(self.session_id)
        {
            return;
        }
        let Some(inputs) = recorded_prompt_inputs(entry.raw) else {
            return;
        };
        let mut seen = HashSet::new();
        for id in inputs {
            if self
                .stream
                .lock_prompts()
                .awaits_recording(self.session_id, &id)
                && let Ok(uuid) = Uuid::parse_str(&id)
                && seen.insert(uuid)
            {
                self.arrivals.push(ClaudeSessionArrival::Deliver(
                    ClaudeOwnDelivery::RecordedPrompt(uuid),
                ));
            }
        }
    }
}
