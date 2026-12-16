//! The words for each helper until its next tool finishes, it tries to finish, or a message
//! releases a held tool. A new run of the same helper starts with no messages.

use std::collections::HashMap;

use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::queue::QueueItemId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_provider::driver::native_helpers::{HelperMessage, HelperMessages};
use sidekicks_provider::driver::run_control::SteerRank;

use crate::run::routes::ClaudeChildRunRoute;

/// Each running helper's waiting words, by session and agent id.
#[derive(Default)]
pub(crate) struct ClaudeHelperSteers {
    waiting: HashMap<(SessionId, String), HelperMessages>,
}

impl ClaudeHelperSteers {
    /// Keeps the messages for this run only, in the order the next hook should read them.
    pub(crate) fn push(
        &mut self,
        route: &ClaudeChildRunRoute,
        run_id: RunId,
        messages: impl IntoIterator<Item = HelperMessage>,
        rank: SteerRank,
    ) -> &HelperMessages {
        let waiting = self
            .waiting
            .entry((route.session_id, route.agent_id.as_str().to_owned()))
            .or_insert_with(|| HelperMessages::new(route.session_id, run_id));
        if waiting.run_id != run_id {
            *waiting = HelperMessages::new(route.session_id, run_id);
        }
        for message in messages {
            waiting.push(message, rank);
        }
        waiting
    }

    /// Withdraws one queued message until a hook takes it.
    pub(crate) fn withdraw(&mut self, run_id: RunId, id: &QueueItemId) -> bool {
        self.waiting
            .values_mut()
            .any(|waiting| waiting.run_id == run_id && waiting.withdraw(id))
    }

    /// Takes the messages a hook is about to answer with.
    pub(crate) fn take(&mut self, session_id: SessionId, agent_id: &str) -> Option<HelperMessages> {
        self.waiting.remove(&(session_id, agent_id.to_owned()))
    }

    /// Forgets a session whose process is gone.
    pub(crate) fn forget_session(&mut self, session_id: SessionId) {
        self.waiting
            .retain(|(session, _), _| *session != session_id);
    }
}
