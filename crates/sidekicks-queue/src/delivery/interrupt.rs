//! An interrupt's hold on its run and its end's writes: while an interrupt of a run is under way
//! nothing more is handed to that run, a hand already inside its driver call is waited out, and at
//! the interrupt's end the messages waiting for the run are returned, placed or left as the
//! interrupt's choice says.

use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::intervention::InterventionId;
use sidekicks_contracts::run::queue::QueueItemId;
use sidekicks_contracts::run::state::RunState;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_provider::driver::run_control::InterruptPendingChoice;
use sidekicks_session::interventions::interrupt_queue::InterruptChoice;
use sidekicks_session::interventions::store::UnreleasedInterrupt;
use sidekicks_session::queue_store::{QueueItemReader, QueueItemRecord, placement_statements};
use sidekicks_session::run::read::RunStateReader;
use sidekicks_std::keyed_lock::KeyHold;
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::database::statement::WriteStatement;
use sidekicks_store::events::session::appender::SessionEventDraft;

use crate::delivery::run_end::stop_message_ends;
use crate::delivery::state::{DeliveryState, InterruptHold};
use crate::delivery::{DeliveryError, QueueDelivery, reordered_of};
use crate::recorder::QueueRecordError;

/// What one interrupt's release did to its run's hold.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum InterruptHoldRelease {
    /// The interrupt held nothing: it was released before, or never held.
    NotHeld,
    /// Another interrupt still holds the run.
    StillHeld,
    /// The run's last hold went; its messages may be handed again.
    Released,
}

/// The interrupt's end writes for the messages waiting for its run.
#[derive(Default)]
pub(crate) struct InterruptEndWrites {
    /// A choice to record with the end until the provider settles a prior write.
    pub(crate) deferred: Option<InterruptChoice>,
    /// The row moves and any draft write, committed with the run's end.
    pub(crate) statements: Vec<WriteStatement>,
    /// The item events, committed before the run's end event.
    pub(crate) preceding_events: Vec<SessionEventDraft>,
    /// The items the writes change, which the caller forgets (a return to the draft) and raises
    /// once they commit.
    pub(crate) changed: Vec<QueueItemRecord>,
    /// Whether no item event records the change (a placement), as `raise_committed` takes it.
    pub(crate) moves_order: bool,
}

impl QueueDelivery {
    /// The public queue for this turn excludes messages sent by another agent. A
    /// forwarded helper message never acquires the lead's place in that queue.
    pub(crate) fn is_send_now_target(run_id: RunId, child: bool, item: &QueueItemRecord) -> bool {
        item.target_run_id == Some(run_id)
            && child == item.child_handle.is_some()
            && (!child
                || (item.person_message().is_some()
                    && item.body.transcript_run_id(item.target_run_id) == Some(run_id)))
    }

    /// Orders positions in one public queue only. Forwarded helper messages may wait for
    /// the lead's run but keep their own positions and their original sender.
    pub(crate) fn send_now_waiting(
        &self,
        run_id: RunId,
        child: bool,
        first_id: QueueItemId,
        mut waiting: Vec<QueueItemRecord>,
    ) -> Vec<QueueItemRecord> {
        let Some(first) = waiting.iter().find(|item| item.id == first_id) else {
            return Vec::new();
        };
        let handle = first.child_handle.clone();
        waiting.retain(|item| {
            item.child_handle == handle
                && Self::is_send_now_target(run_id, child, item)
                && !self.is_opening(item)
                && !self.is_handed(&item.id)
        });
        waiting
    }

    /// The interrupt's end writes for the lead messages waiting for `run_id`, called on the
    /// session's chain: `canceled` is given back first, then the messages not handed and not an
    /// opening (a starting run's opening goes with the rest) are returned for `ReturnToDraft` as
    /// the Stop returns them, those canceled put back into the draft whole, placed with
    /// `deliver_first` first for `NextTurn`, and left for `KeepWaiting`. Writes nothing itself.
    /// Fails when a read fails or an event cannot be drafted.
    pub(crate) async fn interrupt_end_writes(
        &self,
        run_id: RunId,
        pending: InterruptPendingChoice,
        deliver_first: Option<QueueItemId>,
        canceled: &[QueueItemId],
    ) -> Result<InterruptEndWrites, DeliveryError> {
        self.give_back(run_id, canceled);
        let choice = InterruptChoice {
            pending,
            deliver_first,
        };
        if choice.changes_queue() && self.has_pending_receipt(run_id) {
            return Ok(InterruptEndWrites {
                deferred: Some(choice),
                ..InterruptEndWrites::default()
            });
        }
        let (run, waiting) = self
            .shared
            .deps
            .pool
            .read(ReadLength::Short, move |reader| {
                let run = RunStateReader::new(reader).read_run_parentage(&run_id)?;
                let waiting = QueueItemReader::new(reader).public_waiting_for_run(&run_id)?;
                Ok::<_, DeliveryError>((run, waiting))
            })
            .await?;
        let is_starting = run.is_some_and(|run| run.state == RunState::Starting);
        let now = WireInstant::now();
        match pending {
            InterruptPendingChoice::ReturnToDraft => {
                let lead_waiting = self.lead_waiting(waiting, is_starting);
                let kept: Vec<QueueItemRecord> = {
                    let state = self.lock_state();
                    lead_waiting
                        .into_iter()
                        .filter(|item| state.hand_of(&item.id).is_none())
                        .collect()
                };
                let ends = stop_message_ends(&kept, &now).map_err(QueueRecordError::from)?;
                Ok(InterruptEndWrites {
                    deferred: None,
                    statements: ends.statements,
                    preceding_events: ends.preceding_events,
                    changed: kept,
                    moves_order: false,
                })
            }
            InterruptPendingChoice::NextTurn => {
                let ordered = run.and_then(|run| {
                    let first = deliver_first?;
                    let waiting =
                        self.send_now_waiting(run_id, run.parent_run_id.is_some(), first, waiting);
                    reordered_of(&waiting, deliver_first)
                });
                let (statements, changed) = match ordered {
                    Some(ordered) => (placement_statements(&ordered, &now), ordered),
                    None => (Vec::new(), Vec::new()),
                };
                Ok(InterruptEndWrites {
                    deferred: None,
                    statements,
                    preceding_events: Vec::new(),
                    changed,
                    moves_order: true,
                })
            }
            InterruptPendingChoice::KeepWaiting => Ok(InterruptEndWrites::default()),
        }
    }

    /// Protect queued work during reattachment without taking the session's queue lock.
    pub(crate) fn restore_interrupt_hold(
        &self,
        session_id: SessionId,
        run_id: RunId,
        intervention_id: InterventionId,
        choice: InterruptChoice,
        is_accepted: bool,
    ) {
        let mut state = self.lock_state();
        let held = state.hold_interrupt(session_id, run_id, intervention_id, choice);
        if is_accepted && choice.deliver_first.is_some() {
            held.is_selected = true;
        }
    }

    /// Holds back every hand to `run_id` for the interrupt `intervention_id` until its
    /// [`QueueDelivery::release_interrupt_hold`], a tool boundary's included, but a hand for the
    /// run's next turn that the person's `choice` leaves the provider to run after the stopped
    /// turn, and waits out a hand to it already inside its driver call, never the jobs queued on
    /// the chain. Called under `hold`.
    pub(crate) async fn hold_for_interrupt(
        &self,
        hold: &KeyHold<'_, SessionId>,
        run_id: RunId,
        intervention_id: InterventionId,
        choice: InterruptChoice,
    ) {
        self.hold_and_wait_out(
            hold,
            |state| {
                state.hold_interrupt(*hold.key(), run_id, intervention_id, choice);
            },
            |in_flight| *in_flight != Some(run_id),
        )
        .await;
    }

    /// Ends the hold the interrupt `intervention_id` took on `run_id`, answering what became of
    /// the run's hold; a second release of one interrupt changes nothing.
    pub(crate) fn release_interrupt_hold(
        &self,
        run_id: RunId,
        intervention_id: InterventionId,
    ) -> InterruptHoldRelease {
        let mut state = self.lock_state();
        let Some(holders) = state.interrupt_holds.get_mut(&run_id) else {
            return InterruptHoldRelease::NotHeld;
        };
        if holders.remove(&intervention_id).is_none() {
            return InterruptHoldRelease::NotHeld;
        }
        if !holders.is_empty() {
            return InterruptHoldRelease::StillHeld;
        }
        state.interrupt_holds.remove(&run_id);
        InterruptHoldRelease::Released
    }

    /// Whether an interrupt of `run_id` is under way.
    pub(crate) fn is_held_for_interrupt(&self, run_id: RunId) -> bool {
        self.lock_state().interrupt_holds.contains_key(&run_id)
    }

    /// A receipt can settle independently of an interrupt's release.
    pub(crate) fn deferred_resumes(&self, session_id: SessionId) -> Vec<RunId> {
        let state = self.lock_state();
        state
            .deferred_resumes
            .iter()
            .filter_map(|(&run, &(owner, _))| (owner == session_id).then_some(run))
            .collect()
    }

    /// The version a deferred resume is owed to, once the last hold leaves.
    pub(crate) fn take_deferred_resume(&self, run_id: RunId) -> Option<i64> {
        let mut state = self.lock_state();
        if state.interrupt_holds.contains_key(&run_id) || state.holds_followers(run_id) {
            return None;
        }
        state
            .deferred_resumes
            .remove(&run_id)
            .map(|(_, version)| version)
    }

    /// Send now keeps its selected item through dispatch and, if unanswered, until settlement.
    pub(super) fn has_send_now_hold(
        &self,
        item: &QueueItemRecord,
        own: Option<InterventionId>,
    ) -> bool {
        let Some(run_id) = item.target_run_id else {
            return false;
        };
        self.lock_state()
            .interrupt_holds
            .get(&run_id)
            .is_some_and(|holds| {
                holds.iter().any(|(id, hold)| {
                    Some(*id) != own
                        && hold.is_selected
                        && hold.choice.deliver_first == Some(item.id)
                })
            })
    }

    /// A new selection cannot overtake any interrupt, including one leaving the
    /// provider's next turn in place. Recovery keeps a selection already admitted.
    pub(crate) fn has_other_choice(&self, run_id: RunId, id: InterventionId) -> bool {
        let state = self.lock_state();
        state.awaits_priority(run_id)
            || state.interrupt_holds.get(&run_id).is_some_and(|holds| {
                !holds.get(&id).is_some_and(|own| own.is_selected)
                    && holds.keys().any(|other| *other != id)
            })
    }

    /// Admit only this item's original interrupt, once. Another pending Send now on
    /// the run might still take effect and must keep its place.
    pub(crate) fn select_for_interrupt(
        &self,
        run_id: RunId,
        intervention_id: InterventionId,
        first: QueueItemId,
    ) -> bool {
        let mut state = self.lock_state();
        let Some(holds) = state.interrupt_holds.get_mut(&run_id) else {
            return false;
        };
        let has_other = holds.len() > 1;
        let Some(hold) = holds.get_mut(&intervention_id) else {
            return false;
        };
        if hold.needs_settlement || (has_other && !hold.is_selected) {
            return false;
        }
        hold.is_selected = hold.choice.deliver_first == Some(first);
        hold.is_selected
    }

    /// The exact hold owner. Resolve it without a database read, including on the failure path.
    pub(crate) fn interrupt_session(
        &self,
        run_id: RunId,
        intervention_id: InterventionId,
    ) -> Option<SessionId> {
        Some(
            self.lock_state()
                .interrupt_holds
                .get(&run_id)?
                .get(&intervention_id)?
                .session_id,
        )
    }

    /// Only an admitted Send now can place a message on a concurrent run end.
    pub(crate) fn release_choice(
        &self,
        run_id: RunId,
        intervention_id: InterventionId,
        choice: InterruptChoice,
    ) -> Option<InterruptChoice> {
        let state = self.lock_state();
        let held = state.interrupt_holds.get(&run_id)?.get(&intervention_id)?;
        if held.needs_settlement {
            return None;
        }
        Some(if choice.deliver_first.is_some() && !held.is_selected {
            InterruptChoice::KEEP_WAITING
        } else {
            choice
        })
    }

    /// Keep the reservation and a retry in memory even if the store cannot record it.
    pub(crate) fn defer_release(&self, release: UnreleasedInterrupt) {
        let mut state = self.lock_state();
        if let Some(hold) = state
            .interrupt_holds
            .get_mut(&release.run_id)
            .and_then(|holds| holds.get_mut(&release.intervention_id))
        {
            hold.choice = release.choice;
            hold.needs_settlement = true;
        }
    }

    /// Failed releases missing from the durable rows are retried at the same checkpoint.
    pub(crate) fn include_deferred(
        &self,
        session_id: SessionId,
        pending: &mut Vec<UnreleasedInterrupt>,
    ) {
        for (&run_id, holds) in &self.lock_state().interrupt_holds {
            for (&intervention_id, held) in holds {
                if held.session_id == session_id
                    && held.needs_settlement
                    && !pending
                        .iter()
                        .any(|row| row.intervention_id == intervention_id)
                {
                    pending.push(UnreleasedInterrupt {
                        run_id,
                        intervention_id,
                        choice: held.choice,
                    });
                }
            }
        }
    }
}

impl DeliveryState {
    fn hold_interrupt(
        &mut self,
        session_id: SessionId,
        run_id: RunId,
        intervention_id: InterventionId,
        choice: InterruptChoice,
    ) -> &mut InterruptHold {
        self.interrupt_holds
            .entry(run_id)
            .or_default()
            .entry(intervention_id)
            .or_insert(InterruptHold {
                released: tokio::sync::watch::Sender::default(),
                session_id,
                choice,
                is_selected: false,
                needs_settlement: false,
            })
    }
}
