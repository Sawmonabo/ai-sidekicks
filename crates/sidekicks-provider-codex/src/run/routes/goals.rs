//! Pending goal turn claims and replacement receipts on the session's routes.

use std::pin::pin;

use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::id::SessionId;

use super::{CodexGoalReplace, CodexGoalReplaceEnd, CodexRunRoutes, HeldGoal};

impl CodexRunRoutes {
    /// Claims the next turn Codex starts by itself on `session_id` for `run_id`, a goal's run
    /// whose turn Codex starts on its own once it took the goal.
    pub(crate) fn claim_goal_turn(&self, session_id: SessionId, run_id: RunId) {
        self.lock().goal_turn_claims.insert(session_id, run_id);
    }

    /// The next turn takes its claim. The goal takes it back if no turn arrived.
    pub(crate) fn take_goal_turn_claim(&self, session_id: SessionId) -> Option<RunId> {
        let taken = self.lock().goal_turn_claims.remove(&session_id);
        self.goal_turn_claims_taken.notify_waiters();
        taken
    }

    /// Answers once `session_id`'s next turn holds no goal's claim.
    pub(crate) async fn when_goal_turn_unclaimed(&self, session_id: SessionId) {
        loop {
            let mut taken = pin!(self.goal_turn_claims_taken.notified());
            // Armed before the read, so a claim let go between the two is never missed.
            taken.as_mut().enable();
            if !self.has_goal_turn_claim(session_id) {
                return;
            }
            taken.await;
        }
    }

    /// Whether a goal's run of `session_id` holds its claim on the next turn Codex starts by
    /// itself.
    pub(crate) fn has_goal_turn_claim(&self, session_id: SessionId) -> bool {
        self.lock().goal_turn_claims.contains_key(&session_id)
    }

    /// Marks `session_id`'s goal as being replaced, as `replace` says, in place of any replace
    /// marked before.
    pub(crate) fn begin_goal_replace(&self, session_id: SessionId, replace: CodexGoalReplace) {
        self.lock().goal_replaces.insert(session_id, replace);
    }

    /// Records `goal`, the goal a replace's set or put-back answered, as the update that ends
    /// `session_id`'s replace.
    pub(crate) fn await_goal_replace_update(&self, session_id: SessionId, goal: HeldGoal) {
        if let Some(replace) = self.lock().goal_replaces.get_mut(&session_id) {
            replace.awaited_goal = Some(goal);
        }
    }

    /// Settles an update of `session_id`'s goal carrying `goal` against its replace: `None` when
    /// it is not the awaited goal's, else whether it draws its row, ending the replace unless the
    /// replace holds for its turn.
    pub(crate) fn settle_awaited_goal_update(
        &self,
        session_id: SessionId,
        goal: &HeldGoal,
    ) -> Option<bool> {
        let mut routes = self.lock();
        let replace = routes.goal_replaces.get_mut(&session_id)?;
        if replace.awaited_goal.as_ref() != Some(goal) {
            return None;
        }
        let end = replace.end;
        if end == CodexGoalReplaceEnd::HeldForTurn {
            replace.awaited_goal = None;
        } else {
            routes.goal_replaces.remove(&session_id);
        }
        Some(end == CodexGoalReplaceEnd::Drawn)
    }

    /// Lets `session_id`'s set draw its row once its turn started: the update carrying `goal`
    /// ends the change and draws. `true` when Codex's own update of it already went by, so the
    /// caller hands the update to the session again.
    pub(crate) fn draw_goal_set_at_turn(&self, session_id: SessionId, goal: HeldGoal) -> bool {
        let mut routes = self.lock();
        let Some(replace) = routes.goal_replaces.get_mut(&session_id) else {
            return false;
        };
        let is_gone_by = replace.awaited_goal.is_none();
        replace.awaited_goal = Some(goal);
        replace.end = CodexGoalReplaceEnd::Drawn;
        is_gone_by
    }

    /// The replace of `session_id`'s goal the driver is making, if any.
    pub(crate) fn goal_replace(&self, session_id: SessionId) -> Option<CodexGoalReplace> {
        self.lock().goal_replaces.get(&session_id).cloned()
    }

    /// Ends `session_id`'s goal replace: the awaited goal reported its update, or the replace could
    /// wait for none.
    pub(crate) fn end_goal_replace(&self, session_id: SessionId) {
        self.lock().goal_replaces.remove(&session_id);
    }
}
