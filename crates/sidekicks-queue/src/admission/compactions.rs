//! The held compactions run before anything else of a run. A run's start or continue runs each
//! compaction first among the lead's items waiting for it, one after another. One the driver
//! refuses, sending nothing to the provider, while a newer lead run, a turn its provider started,
//! holds the session's turn waits with no pause and no timeout: the run gives way to that run, and
//! the compaction goes on with what waits for it, asked again at that run's end. One refused with
//! no such run is asked again with a growing pause: the turn that ended may not yet be let go, a
//! turn no run holds may be ending, or the session's process is out of reach while it starts or
//! ends; one still refused at the delivery timeout ends not delivered, timed out, and what waits
//! behind it goes on. A run that enters a wait on the person asks each compaction first once, with
//! no pause, and one refused waits, first, for the run's next wait or its end.

use std::sync::Arc;
use std::time::Duration;

use futures::future::BoxFuture;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::state::RunState;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_session::run::read::{read_run_through, read_turn_taken_through};
use tokio::time::Instant;
use tracing::Instrument as _;

use super::{QueueAdmission, log_failure};
use crate::error::QueueError;

// The first pause before a compaction refused for now is asked again.
const FIRST_PAUSE: Duration = Duration::from_millis(100);

// The longest pause between two asks.
const LONGEST_PAUSE: Duration = Duration::from_secs(2);

/// Runs the held compactions of the lead's queue, which the queue's own service owns.
pub(crate) trait QueuedCompactions: Send + Sync {
    /// Runs the compaction first among the lead's items waiting for `run_id`, if one is, once no
    /// other hold on the session's lead stands, under the hold on the session's lead, its end
    /// written. One the driver refuses for now ends not delivered, timed out, when
    /// `is_last_ask`, and otherwise waits, first. Never called under the session's queue lock.
    /// Fails as the reads or the end's write fail.
    fn run_first(
        &self,
        session_id: SessionId,
        run_id: RunId,
        is_last_ask: bool,
    ) -> BoxFuture<'_, Result<FirstCompaction, QueueError>>;
}

/// What a run of the first waiting compaction found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FirstCompaction {
    /// No compaction is first.
    NothingToRun,
    /// The compaction ran, or timed out on its last ask, and its end is written.
    Ended,
    /// The driver refused it, sending nothing to the provider, for a turn in flight or a process
    /// out of reach while it starts or ends; it waits, still first.
    RefusedForNow,
}

impl QueueAdmission {
    /// Runs each compaction first among the lead's items waiting for `run_id`, one after another,
    /// while the run stays in the state it was read in, and answers whether any ended. One the
    /// driver refuses for now while a newer lead run counts as current is left first and answered
    /// at once, for the run to give that run the turn; with none, it is asked again after a pause
    /// that doubles up to two seconds, its last ask at the delivery timeout ending it timed out.
    /// Each ask takes the session's queue lock, about eight database reads, a lead hold and its
    /// release, and one driver call that sends nothing to the provider. Never called under the
    /// session's queue lock; fails as a read or an end's write fails.
    pub(super) async fn run_first_compactions(
        &self,
        session_id: SessionId,
        run_id: RunId,
    ) -> Result<bool, QueueError> {
        let Some(state) = self.read_run_state(run_id).await? else {
            return Ok(false);
        };
        let mut deadline = Instant::now() + self.deps.delivery_timeout;
        let mut pause = FIRST_PAUSE;
        let mut has_ended = false;
        loop {
            let is_last_ask = Instant::now() >= deadline;
            match self
                .deps
                .compactions
                .run_first(session_id, run_id, is_last_ask)
                .await?
            {
                FirstCompaction::NothingToRun => return Ok(has_ended),
                // Each compaction is asked over its own delivery timeout.
                FirstCompaction::Ended => {
                    has_ended = true;
                    deadline = Instant::now() + self.deps.delivery_timeout;
                    pause = FIRST_PAUSE;
                }
                FirstCompaction::RefusedForNow => {
                    // A turn its provider started holds the session's turn: that run's end asks
                    // again.
                    if read_turn_taken_through::<QueueError>(&self.deps.pool, run_id).await? {
                        return Ok(has_ended);
                    }
                    // The last ask lands at the deadline.
                    let left = deadline.saturating_duration_since(Instant::now());
                    tokio::time::sleep(pause.min(left)).await;
                    pause = (pause * 2).min(LONGEST_PAUSE);
                }
            }
            if self.read_run_state(run_id).await? != Some(state) {
                return Ok(has_ended);
            }
        }
    }

    /// Asks, on a task of its own, each compaction first among the lead's items waiting for
    /// `run_id`, a live run that has just entered a wait on the person, once and with no pause,
    /// while the run still waits. A refusal for now sends nothing to the provider (a provider that
    /// refuses while a run holds the session's turn makes a dialog open mid-turn cost one ask),
    /// and leaves the compaction first for the run's next wait or its end.
    pub(crate) fn compact_while_waiting(self: &Arc<Self>, session_id: SessionId, run_id: RunId) {
        let admission = Arc::clone(self);
        self.tasks.spawn(
            async move {
                if let Err(error) = admission
                    .ask_first_compactions_once(session_id, run_id)
                    .await
                {
                    log_failure(
                        session_id,
                        run_id,
                        &error,
                        "a held compaction of a run waiting on the person could not run",
                    );
                }
            }
            .instrument(tracing::Span::current()),
        );
    }

    // `compact_while_waiting`'s asks, each compaction first asked once while the run waits.
    async fn ask_first_compactions_once(
        &self,
        session_id: SessionId,
        run_id: RunId,
    ) -> Result<(), QueueError> {
        while self.read_run_state(run_id).await? == Some(RunState::WaitingForInput) {
            match self
                .deps
                .compactions
                .run_first(session_id, run_id, false)
                .await?
            {
                FirstCompaction::Ended => {}
                FirstCompaction::NothingToRun | FirstCompaction::RefusedForNow => break,
            }
        }
        Ok(())
    }

    async fn read_run_state(&self, run_id: RunId) -> Result<Option<RunState>, QueueError> {
        Ok(read_run_through::<QueueError>(&self.deps.pool, run_id)
            .await?
            .map(|run| run.state))
    }
}
