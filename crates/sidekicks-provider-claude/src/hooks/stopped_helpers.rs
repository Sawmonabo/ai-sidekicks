//! The helpers stopped at their token limit, refused by the daemon after they started, or stopped
//! from the console with every other agent: each one's next tool use is denied with the sentence
//! its reason carries, so it reports what it did and finishes. A stop that is not final clears as
//! the helper's new own run starts; a message aimed at a helper whose stop is final is denied with
//! the same sentence, so it is never woken again.

use std::collections::HashMap;
use std::sync::{Arc, OnceLock};

use sidekicks_contracts::session::id::SessionId;
use sidekicks_provider::driver::run_control::HelperStopReason;

use crate::hooks::pause::ClaudeHookAnswer;

struct StoppedHelper {
    reason: HelperStopReason,
    // A final stop can be retried or overlap another stop after the pause ends.
    report: Option<Arc<OnceLock<()>>>,
}

/// The stopped helpers, by session and agent id, each with why it was stopped.
#[derive(Default)]
pub(crate) struct ClaudeStoppedHelpers {
    stopped: HashMap<(SessionId, String), StoppedHelper>,
}

impl ClaudeStoppedHelpers {
    /// A delayed token limit or setup refusal must not turn a final stop into
    /// one that clears when the helper starts again.
    pub(crate) fn stop(
        &mut self,
        session_id: SessionId,
        agent_id: &str,
        reason: HelperStopReason,
        held: Option<&Arc<OnceLock<()>>>,
    ) {
        if matches!(
            self.stop_reason_of(session_id, agent_id),
            Some(HelperStopReason::StopAll)
        ) {
            return;
        }
        let report =
            matches!(reason, HelperStopReason::StopAll).then(|| held.cloned().unwrap_or_default());
        self.stopped.insert(
            (session_id, agent_id.to_owned()),
            StoppedHelper { reason, report },
        );
    }

    /// The same report for every attempt at this helper's final stop.
    pub(crate) fn interrupt_report(
        &self,
        session_id: SessionId,
        agent_id: &str,
    ) -> Option<Arc<OnceLock<()>>> {
        self.stopped
            .get(&(session_id, agent_id.to_owned()))?
            .report
            .clone()
    }

    /// The denial a stopped helper's tool use gets, `None` for any other helper and the lead.
    /// The helper stays stopped until its stop clears, so a tool use after the denial is denied
    /// too.
    pub(crate) fn answer_before_tool(
        &self,
        session_id: SessionId,
        agent_id: Option<&str>,
    ) -> Option<ClaudeHookAnswer> {
        let agent_id = agent_id?;
        self.stop_reason_of(session_id, agent_id)
            .map(|reason| ClaudeHookAnswer::Deny {
                reason: reason.sentence(),
            })
    }

    /// Clears the helper `agent_id`'s stop when it is not final, as the helper's new own run
    /// starts; a stop-all stop stays.
    pub(crate) fn release(&mut self, session_id: SessionId, agent_id: &str) {
        let is_kept = match self.stop_reason_of(session_id, agent_id) {
            Some(HelperStopReason::TokenLimit | HelperStopReason::SetupRefused { .. }) => false,
            Some(HelperStopReason::StopAll) | None => true,
        };
        if !is_kept {
            self.stopped.remove(&(session_id, agent_id.to_owned()));
        }
    }

    /// Why the helper `agent_id` is stopped, `None` while it is not.
    pub(crate) fn stop_reason_of(
        &self,
        session_id: SessionId,
        agent_id: &str,
    ) -> Option<&HelperStopReason> {
        self.stopped
            .get(&(session_id, agent_id.to_owned()))
            .map(|stopped| &stopped.reason)
    }

    /// Forgets a session whose process is gone, its helpers with it.
    pub(crate) fn forget_session(&mut self, session_id: &SessionId) {
        self.stopped
            .retain(|(stopped_session, _), _| stopped_session != session_id);
    }
}
