//! A turn too long for the context window whose cut did not land or is not known, cut once more
//! before its session's next lead turn is sent, through the undo's own cut, and the rollback a
//! landed cut still owes written then too. The cut is asked of the provider before the
//! queue item that opened the turn, or as an undo to the first it took where none opened it, or,
//! for a turn that took none, before the provider's own id of it that its refusal carries; a
//! refusal for a message the provider no longer holds is read as an undo reads it, and the run's
//! rollback to before the turn, or that item, written with the cut, every later lead run rolled
//! back whole, a run a continue goes on with among them, and each message of the person's the cut
//! takes that still reads taken handed back in the same write. The session's lead is held for the
//! cut as a compaction holds it, so an undo's cut and a compaction's never overlap it, and a
//! session whose process is not running is opened first, as an undo opens it. A cut that is
//! refused again or cannot be made changes nothing and the turn goes on.

use std::error::Error;
use std::sync::{Arc, Weak};

use futures::FutureExt as _;
use futures::future::BoxFuture;
use rusqlite::Connection;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::queue::QueueItemId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_session::queue_store::{QueueItemReader, QueueItemRecord, RecordedQueueItemState};
use sidekicks_session::run::engine::undo::{
    RollbackCheckError, RollbackCompanionCheck, RollbackCompanions,
};
use sidekicks_store::database::connection::read_pool::ReadLength;

use super::reach::ReachRead;
use super::reach::refused_turn::read_refused_turn_cut;
use super::{ConversationCut, ConversationCutError};
use crate::admission::refused_turn_cut::RefusedTurnCuts;
use crate::error::QueueError;
use crate::run_lifecycle::hand_back::companions_of;
use crate::run_lifecycle::hand_back::refused_runs::{RefusedRun, read_refused_runs};
use crate::service::RunQueue;

// The refused turn a cut is owed for: its run, the reach a cut of the whole turn goes back to
// before, `None` where nothing names the turn to the provider, and the person's messages the cut
// takes that still read taken.
struct OwedCut {
    run_id: RunId,
    reach: Option<ReachRead>,
    taken: Vec<QueueItemRecord>,
}

impl RunQueue {
    /// Before the next lead turn of `session_id` is sent: writes the rollback a landed cut of a
    /// turn its provider refused as too long for the context window still owes, with the hand-back
    /// of its messages that still read taken, and cuts once more the oldest such turn since the
    /// session's last completed lead turn whose cut did not land or is not known and that no
    /// rollback follows, from the turn's start, the run's rollback and the hand-back of the
    /// messages it takes written with the cut. Answers whether that cut rolled `continued_run_id`,
    /// the run a continue goes on with, back whole as a later run, so the continue does not go on.
    /// A write or a cut that fails or that the provider refuses again, and a turn that names
    /// nothing to the provider, are written to the service log, and nothing else changes.
    pub(crate) async fn cut_refused_turn(
        &self,
        session_id: SessionId,
        continued_run_id: Option<RunId>,
    ) -> bool {
        // Read first with no hold, so a start that owes nothing holds nothing.
        let refused = match self.read_owed_refusals(session_id).await {
            Ok(refused) => refused,
            Err(error) => {
                log_uncut(session_id, &error);
                return false;
            }
        };
        for owed in refused.iter().filter(|refused| refused.is_cut) {
            let hold = self.session_lock.hold_session(session_id).await;
            if let Err(error) = self.lifecycle.hand_back(&hold, owed.run_id).await {
                tracing::error!(
                    session_id = %session_id,
                    run_id = %owed.run_id,
                    error = &error as &(dyn Error + 'static),
                    "the rollback a landed cut of a turn too long for the context window owes \
                     was not written before the next turn"
                );
            }
        }
        if !refused.iter().any(|refused| !refused.is_cut) {
            return false;
        }
        match self.cut_held(session_id, continued_run_id).await {
            Ok(is_continued_cut) => is_continued_cut,
            Err(error) => {
                log_uncut(session_id, &error);
                false
            }
        }
    }

    // Holds the session's lead as a compaction holds it, once no other hold stands, cuts the turn
    // still owed under it and lets the hold go; a failed release is logged, the cut's own answer
    // returned.
    async fn cut_held(
        &self,
        session_id: SessionId,
        continued_run_id: Option<RunId>,
    ) -> Result<bool, ConversationCutError> {
        let hold = self
            .delivery
            .hold_session_with_lead_free(&self.session_lock, session_id)
            .await;
        let (lead, call) = self.hold_lead_for_compaction(&hold).await;
        // Never held across the provider's cut, which takes the session's queue lock itself.
        drop(hold);
        let cut = self.cut_owed_turn(session_id, continued_run_id).await;
        drop(call);
        let queue_hold = self.session_lock.hold_session(session_id).await;
        if let Err(error) = lead.release(self, queue_hold).await {
            tracing::error!(
                session_id = %session_id,
                error = &error as &(dyn Error + 'static),
                "opening the lead's next turn after a refused turn's cut failed; the session's \
                 next send opens it"
            );
        }
        cut
    }

    // Cuts the turn `cut_refused_turn` names, read again under the lead's hold so an undo that
    // cut it meanwhile is not cut over, answering whether the cut rolled `continued_run_id` back
    // whole, or why a cut it owed was not made.
    async fn cut_owed_turn(
        &self,
        session_id: SessionId,
        continued_run_id: Option<RunId>,
    ) -> Result<bool, ConversationCutError> {
        let Some(owed) = self.read_owed_cut(session_id).await? else {
            return Ok(false);
        };
        let Some(reach) = owed.reach else {
            tracing::error!(
                session_id = %session_id,
                run_id = %owed.run_id,
                "a turn too long for the context window names nothing its provider's cut could go \
                 back before, so the provider still holds it"
            );
            return Ok(false);
        };
        let is_continued_later = continued_run_id
            .is_some_and(|continued_run_id| reach.later_run_ids.contains(&continued_run_id));
        // The cut reaches the provider through the session's live process, as an undo's does, on
        // the refused run, whose binding the cut fences. The open reads whether a process runs
        // under the session's transition lock, so a process whose exit is being settled is opened
        // again once that settle ends rather than cut on its way out.
        self.provider_sessions
            .open(session_id, owed.run_id, None)
            .await
            .map_err(QueueError::from)?;
        let companions = RollbackCompanions {
            write: companions_of(&owed.taken, owed.run_id)?,
            check: taken_check(owed.taken.iter().map(|item| item.id).collect()),
        };
        let provider_cut = self.read_provider_cut(session_id, &reach).await?;
        match self
            .cut_and_record(
                session_id,
                None,
                false,
                &reach,
                companions,
                provider_cut,
                None,
            )
            .await?
        {
            ConversationCut::Applied { .. } => {
                self.recorder.raise_committed(&owed.taken, false);
                Ok(is_continued_later)
            }
            ConversationCut::Degraded { fallback_action } => {
                tracing::error!(
                    session_id = %session_id,
                    run_id = %owed.run_id,
                    cut_target = reach.cut_target.message_id.as_str(),
                    fallback_action = fallback_action.as_deref(),
                    "the provider refused again to cut a turn too long for the context window"
                );
                Ok(false)
            }
        }
    }

    // The refused runs of `session_id` that no rollback follows: each owes its rollback where its
    // cut landed, and a cut where it did not or is not known.
    async fn read_owed_refusals(
        &self,
        session_id: SessionId,
    ) -> Result<Vec<RefusedRun>, ConversationCutError> {
        let read_damaged = Arc::clone(&self.read_damaged_from_sequence);
        self.pool
            .read(ReadLength::Short, move |reader| {
                Ok::<_, ConversationCutError>(
                    read_refused_runs(reader, &*read_damaged, session_id)
                        .map_err(QueueError::from)?
                        .into_iter()
                        .filter(|refused| !refused.is_rolled_back)
                        .collect(),
                )
            })
            .await
    }

    // The refused turn of `session_id` a cut is owed for, `None` where none is.
    async fn read_owed_cut(
        &self,
        session_id: SessionId,
    ) -> Result<Option<OwedCut>, ConversationCutError> {
        let providers = Arc::clone(&self.providers);
        let read_damaged = Arc::clone(&self.read_damaged_from_sequence);
        self.pool
            .read(ReadLength::Short, move |reader| {
                let Some(run_id) = read_refused_runs(reader, &*read_damaged, session_id)
                    .map_err(QueueError::from)?
                    .into_iter()
                    .find(|refused| !refused.is_cut && !refused.is_rolled_back)
                    .map(|refused| refused.run_id)
                else {
                    return Ok(None);
                };
                let reach =
                    read_refused_turn_cut(reader, &providers, &*read_damaged, session_id, run_id)?;
                let items = QueueItemReader::new(reader);
                let mut taken = Vec::new();
                for message in reach.iter().flat_map(|reach| &reach.reach.cut_messages) {
                    if let Some(item) = items
                        .get(&message.queue_item_id)
                        .map_err(QueueError::from)?
                        .filter(|item| item.state == RecordedQueueItemState::Admitted)
                    {
                        taken.push(item);
                    }
                }
                // The refused run's own first, in the order the cut's companions hand them back.
                taken.sort_by_key(|item| item.target_run_id != Some(run_id));
                Ok(Some(OwedCut {
                    run_id,
                    reach,
                    taken,
                }))
            })
            .await
    }
}

// Writes why a cut owed before `session_id`'s next turn was not made.
fn log_uncut(session_id: SessionId, error: &ConversationCutError) {
    tracing::error!(
        session_id = %session_id,
        error = error as &(dyn Error + 'static),
        "a turn too long for the context window was not cut before the next turn"
    );
}

// Refuses the cut's write where a message it hands back no longer reads taken, at that message's
// move, so the provider is never asked to cut for a write that would be refused.
fn taken_check(item_ids: Vec<QueueItemId>) -> RollbackCompanionCheck {
    Arc::new(move |reader: &Connection| {
        let items = QueueItemReader::new(reader);
        for (companion_index, item_id) in item_ids.iter().enumerate() {
            let is_taken = items
                .get(item_id)?
                .is_some_and(|item| item.state == RecordedQueueItemState::Admitted);
            if !is_taken {
                return Err(RollbackCheckError::CompanionRefused { companion_index });
            }
        }
        Ok(())
    })
}

impl RefusedTurnCuts for Weak<RunQueue> {
    fn cut_refused_turn(
        &self,
        session_id: SessionId,
        continued_run_id: Option<RunId>,
    ) -> BoxFuture<'_, bool> {
        async move {
            // A queue gone with the daemon's stop cuts nothing.
            match self.upgrade() {
                Some(queue) => queue.cut_refused_turn(session_id, continued_run_id).await,
                None => false,
            }
        }
        .boxed()
    }
}
