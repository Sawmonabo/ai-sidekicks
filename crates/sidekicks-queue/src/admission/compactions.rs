//! The held compactions run before anything else of a run. A run's start or continue runs each
//! compaction first among the lead's items waiting for it, one after another. One the driver
//! refuses, sending nothing to the provider, while a newer lead run, a turn its provider started,
//! holds the session's turn waits: the run gives way to that run, and the compaction goes on with
//! what waits for it, asked again at that run's end. One refused with no such run is asked again
//! once something it waits on changes: the driver's turn (a hold let go, a run's end, a command of
//! its own settled), a run of the session or its provider process, or the compaction's own place
//! as first. A held compaction has no time limit of the queue's own: the person can remove it, and
//! the daemon's stop ends the wait. A run that enters a wait on the person asks each compaction
//! first once, and one refused waits, first, for the run's next wait or its end.

use std::sync::Arc;

use futures::future::BoxFuture;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::queue::QueueItemId;
use sidekicks_contracts::run::state::RunState;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_session::queue_store::{QueueItemBody, QueueItemRecord};
use sidekicks_session::run::read::read_turn_taken_through;
use tracing::Instrument as _;

use super::{QueueAdmission, log_failure};
use crate::changes::QueueKey;
use crate::error::QueueError;
use crate::read;

/// Runs the held compactions of the lead's queue, which the queue's own service owns.
pub(crate) trait QueuedCompactions: Send + Sync {
    /// Runs the compaction first among the lead's items waiting for `run_id`, if one is, once no
    /// other hold on the session's lead stands, under the hold on the session's lead, its end
    /// written; one the driver refuses for now stays waiting, first. Never called under the
    /// session's queue lock. Fails as the reads or the end's write fail.
    fn run_first(
        &self,
        session_id: SessionId,
        run_id: RunId,
        continue_version: Option<i64>,
    ) -> BoxFuture<'_, Result<FirstCompaction, QueueError>>;
}

/// What a run of the first waiting compaction found.
pub(crate) enum FirstCompaction {
    /// No compaction is first.
    NothingToRun,
    /// The compaction ran and its end is written.
    Ended,
    /// Another writer took the conversation before dispatch. The item stays first.
    WriterBlocked,
    /// The driver refused `compaction_id`, sending nothing to the provider, for a turn in flight
    /// or a process down, starting or ending; it waits, still first.
    RefusedForNow {
        /// The compaction refused.
        compaction_id: QueueItemId,
        /// Answers once what refused it changes after the ask began: the driver's turn of the
        /// session, or its process settling.
        turn_changed: BoxFuture<'static, ()>,
    },
    /// The queue stopped or the originating interruption can no longer continue.
    Stopped,
}

/// How a run's held compactions went.
pub(super) enum CompactionsRun {
    /// Each ran or waits; `has_ended` when any ended.
    Ran { has_ended: bool },
    /// The daemon stopped or permission to continue expired during the wait.
    Stopped,
}

impl QueueAdmission {
    /// Runs each compaction first among the lead's items waiting for `run_id`, one after another,
    /// while the run stays in the state it was read in. One the driver refuses for now while a
    /// newer lead run counts as current is left first and answered at once, for the run to give
    /// that run the turn; with none, it is asked again once the driver's turn, a run or the
    /// process of the session, or its own place as first changes, with no timer. Each ask takes
    /// the session's queue lock, its reads, a lead hold and its release, and one driver call that
    /// sends nothing to the provider. Never called under the session's queue lock; fails as a read
    /// or an end's write fails.
    pub(super) async fn run_first_compactions(
        &self,
        session_id: SessionId,
        run_id: RunId,
        continue_version: Option<i64>,
    ) -> Result<CompactionsRun, QueueError> {
        let Some(state) = read::run_state(&self.deps.pool, run_id).await? else {
            return Ok(CompactionsRun::Ran { has_ended: false });
        };
        let mut has_ended = false;
        loop {
            // Followed before the ask, so a change while it runs still wakes the wait.
            let mut run_changes = self.run_changes.follow(session_id);
            match self
                .deps
                .compactions
                .run_first(session_id, run_id, continue_version)
                .await?
            {
                FirstCompaction::NothingToRun => return Ok(CompactionsRun::Ran { has_ended }),
                FirstCompaction::Stopped => return Ok(CompactionsRun::Stopped),
                FirstCompaction::Ended => has_ended = true,
                FirstCompaction::WriterBlocked => {
                    // The queue and lead holds have both been released. Use the
                    // usual admission wait so cancellation and shutdown still win.
                    let mut spend = self.watch_spend(session_id);
                    if !self.wait_for_lead(session_id, run_id, &mut spend).await? {
                        return Ok(CompactionsRun::Stopped);
                    }
                }
                FirstCompaction::RefusedForNow {
                    compaction_id,
                    mut turn_changed,
                } => {
                    // A turn its provider started holds the session's turn: that run's end asks
                    // again.
                    if read_turn_taken_through::<QueueError>(&self.deps.pool, run_id).await? {
                        return Ok(CompactionsRun::Ran { has_ended });
                    }
                    let mut queue_changes = self.deps.signals.change_count(&QueueKey {
                        session_id,
                        child_handle: None,
                    });
                    let mut stopping = self.stopping.subscribe();
                    // Read after following the queue, so a change before the follow is seen here.
                    while self.is_first_waiting(run_id, compaction_id).await? {
                        if continue_version.is_some()
                            && self.continue_version(session_id, run_id).await? != continue_version
                        {
                            return Ok(CompactionsRun::Stopped);
                        }
                        tokio::select! {
                            _ = stopping.wait_for(|is_stopping| *is_stopping) => {
                                return Ok(CompactionsRun::Stopped);
                            }
                            () = &mut turn_changed => break,
                            _ = run_changes.changed() => break,
                            // Recheck first place and any grant lost to cancellation.
                            _ = queue_changes.changed() => {}
                        }
                    }
                }
            }
            if read::run_state(&self.deps.pool, run_id).await? != Some(state) {
                return Ok(CompactionsRun::Ran { has_ended });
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
        while read::run_state(&self.deps.pool, run_id).await? == Some(RunState::WaitingForInput) {
            match self
                .deps
                .compactions
                .run_first(session_id, run_id, None)
                .await?
            {
                FirstCompaction::Ended => {}
                FirstCompaction::NothingToRun
                | FirstCompaction::WriterBlocked
                | FirstCompaction::RefusedForNow { .. }
                | FirstCompaction::Stopped => break,
            }
        }
        Ok(())
    }

    /// Whether a held compaction is the first of the lead's items waiting for `run_id`, which
    /// then waits at the gate with no limit, as the compaction waits for the turn. Fails as the
    /// read fails.
    pub(super) async fn is_held_compaction_first(&self, run_id: RunId) -> Result<bool, QueueError> {
        Ok(self
            .read_first_lead_waiting(run_id)
            .await?
            .is_some_and(|item| matches!(item.body, QueueItemBody::Compaction {})))
    }

    /// The held compactions among the lead's items waiting for `run_id`, and the rest of what
    /// waits for it. Fails as the read fails.
    pub(super) async fn partition_held_compactions(
        &self,
        run_id: RunId,
    ) -> Result<(Vec<QueueItemRecord>, Vec<QueueItemRecord>), QueueError> {
        Ok(self
            .read_waiting(run_id)
            .await?
            .into_iter()
            .partition(|item| {
                item.child_handle.is_none() && matches!(item.body, QueueItemBody::Compaction {})
            }))
    }

    // Whether `compaction_id` is still the first of the lead's items waiting for `run_id`.
    async fn is_first_waiting(
        &self,
        run_id: RunId,
        compaction_id: QueueItemId,
    ) -> Result<bool, QueueError> {
        Ok(self
            .read_first_lead_waiting(run_id)
            .await?
            .is_some_and(|item| item.id == compaction_id))
    }

    // The first of the lead's items waiting for `run_id` that no hand holds.
    async fn read_first_lead_waiting(
        &self,
        run_id: RunId,
    ) -> Result<Option<QueueItemRecord>, QueueError> {
        Ok(self
            .read_waiting(run_id)
            .await?
            .into_iter()
            .find(|item| item.child_handle.is_none() && !self.deps.delivery.is_handed(&item.id)))
    }
}
