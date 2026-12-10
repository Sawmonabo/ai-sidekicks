//! The cut a turn too long for the context window still owes, made once before the session's next
//! lead turn is sent.

use futures::future::BoxFuture;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::id::SessionId;

/// Cuts a turn too long for the context window whose cut did not land, which the queue's own
/// service owns.
pub(crate) trait RefusedTurnCuts: Send + Sync {
    /// Cuts once the oldest turn of `session_id` its provider refused as too long for the context
    /// window and still holds, where no lead turn has completed since, before the session's next
    /// lead turn is sent, and answers whether the cut rolled `continued_run_id`, the run a
    /// continue goes on with, back whole with the later runs, so that continue does not go on. A
    /// cut not made is written to the service log, and the turn goes on. Never called under the
    /// session's queue lock.
    fn cut_refused_turn(
        &self,
        session_id: SessionId,
        continued_run_id: Option<RunId>,
    ) -> BoxFuture<'_, bool>;
}
