//! What the delivery remembers between calls, all behind its one mutex: the messages handed to a
//! provider and not yet settled, the messages kept for a run's next turn, the runs holding a
//! credits choice or held for an interrupt, the sessions whose lead an undo or a compaction holds
//! with the signal each one's release sends, and each session's chain; with the rules that read
//! it.

use std::borrow::Borrow;
use std::collections::{HashMap, HashSet};

use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::intervention::InterventionId;
use sidekicks_contracts::run::queue::QueueItemId;
use sidekicks_contracts::run::state::RunState;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_provider::driver::message_handing::{HandMoment, MessageHanding, NextTurnHandMoment};
use sidekicks_provider::driver::run_control::{InterruptPendingChoice, SteerRank};
use sidekicks_provider::process_identity::ProviderProcessIdentity;
use sidekicks_session::agent_tree::child_queue_agent;
use sidekicks_session::interventions::interrupt_queue::InterruptChoice;
use sidekicks_session::queue_store::QueueItemRecord;

use tokio::sync::watch;

use crate::delivery::chain::SessionChain;

/// How a message reached its provider: by the driver, which answered how it takes messages at the
/// hand, or by the continue of a paused run, which delivers the messages that waited for it.
#[derive(Clone, Copy, Debug)]
pub(super) enum HandRoute {
    /// Handed by the driver.
    Driver(MessageHanding),
    /// Read by a paused run's continue.
    Continue {
        /// Kept by a resume whose outcome is unknown: no later continue reads it until that
        /// outcome is settled.
        is_kept: bool,
        /// The provider confirms a native helper's messages when the hook reads its reply.
        waits_for_hook: bool,
        /// How the provider the resume went to takes messages.
        handing: MessageHanding,
    },
}

/// A message the provider has been handed and not yet confirmed taking.
#[derive(Clone, Copy, Debug)]
pub(super) struct HandedMessage {
    /// The run it was handed for.
    pub(super) run_id: RunId,
    /// How it was handed.
    pub(super) route: HandRoute,
    /// The provider process it went to, or `None` while none ran.
    pub(super) process: Option<ProviderProcessIdentity>,
    /// Unique for the delivery's life, so a late answer settles only the hand it was asked for.
    pub(super) hand_number: u64,
}

/// One hold of a session's lead, an undo's or a compaction's, unique for the delivery's life, so a
/// late release of a hold that was let go never lets go a newer hold the same work took.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct LeadHoldId(u64);

/// The holds on one session's lead, the runs whose resume they held back, and the signal their
/// last release closes.
#[derive(Default)]
pub(super) struct LeadHolders {
    /// Each hold on the session's lead.
    pub(super) holds: HashSet<LeadHoldId>,
    /// The runs a resume read while the session was held, each owed one resume at the last
    /// release, in the order their resumes came and each once.
    pub(super) owed_resumes: Vec<RunId>,
    /// Sends nothing and closes as the session's last hold lets go; a start waiting to read its
    /// opening waits on it.
    pub(super) released: watch::Sender<()>,
    /// How many of the holds' compactions are inside their provider calls, which an undo's hold
    /// waits to read zero.
    pub(super) compactions_in_call: watch::Sender<usize>,
}

/// Everything the delivery keeps, guarded by one `std::sync::Mutex` never held across an await.
#[derive(Default)]
pub(super) struct DeliveryState {
    // The handed messages, by item; a hand leaves only through `forget_hand` or `retain_hands`.
    handed: HashMap<QueueItemId, HandedMessage>,
    // Moves on with every hand forgotten, so a reader of the waiting messages that read them
    // before taking this state's lock learns that one it read as waiting may have settled since.
    forgotten_hands: u64,
    // The signal each followed item's hand sends as it is forgotten, so a start waiting out its
    // handed opening wakes for that item alone; an entry no receiver follows is dropped at the
    // next follow or forget.
    hand_ends: HashMap<QueueItemId, watch::Sender<()>>,
    /// Messages sent while their run waited on input, which go as its next turn, by item.
    pub(super) next_turn_runs: HashMap<QueueItemId, RunId>,
    /// Runs whose provider holds a credits choice that a message settles.
    pub(super) credits_choice_runs: HashSet<RunId>,
    /// Runs an interrupt is under way on, with each interrupt holding it and the person's choice
    /// for the waiting messages; a run is handed nothing until every one of them settles, but for
    /// its next turn where every choice leaves what the provider holds to run next.
    pub(super) interrupt_holds: HashMap<RunId, HashMap<InterventionId, InterruptChoice>>,
    /// Sessions whose lead an undo or a compaction holds, with each hold and the signal that closes
    /// once the last of them lets go; nothing of the session is handed until then.
    pub(super) lead_holds: HashMap<SessionId, LeadHolders>,
    /// Each session's chain, present only while its drain runs.
    pub(super) chains: HashMap<SessionId, SessionChain>,
    next_hand_number: u64,
    next_lead_hold_id: u64,
}

impl DeliveryState {
    /// The hand of `item_id`, while the provider holds it.
    pub(super) fn hand_of(&self, item_id: &QueueItemId) -> Option<&HandedMessage> {
        self.handed.get(item_id)
    }

    /// Every hand the provider holds, by item.
    pub(super) fn hands(&self) -> impl Iterator<Item = (&QueueItemId, &HandedMessage)> {
        self.handed.iter()
    }

    /// Every hand the provider holds, to change its route.
    pub(super) fn hands_mut(&mut self) -> impl Iterator<Item = &mut HandedMessage> {
        self.handed.values_mut()
    }

    /// Forgets the hand of `item_id`, a message never handed left as it is.
    pub(super) fn forget_hand(&mut self, item_id: &QueueItemId) {
        if self.handed.remove(item_id).is_some() {
            self.forgotten_hands += 1;
            self.tell_hand_end(item_id);
        }
    }

    /// Forgets every hand `keep` refuses.
    pub(super) fn retain_hands(&mut self, mut keep: impl FnMut(&HandedMessage) -> bool) {
        let mut forgotten = Vec::new();
        self.handed.retain(|item_id, handed| {
            let is_kept = keep(handed);
            if !is_kept {
                forgotten.push(*item_id);
            }
            is_kept
        });
        if !forgotten.is_empty() {
            self.forgotten_hands += 1;
            for item_id in &forgotten {
                self.tell_hand_end(item_id);
            }
        }
    }

    /// How many times a hand was forgotten: a reader of the waiting messages compares it from
    /// before its read to under the lock, and reads again when it moved.
    pub(super) fn forgotten_hands(&self) -> u64 {
        self.forgotten_hands
    }

    /// A receiver whose `changed` answers once the hand of `item_id` is forgotten; its sender
    /// stays while the receiver lives, so `changed` never fails.
    pub(super) fn follow_hand_end(&mut self, item_id: QueueItemId) -> watch::Receiver<()> {
        self.hand_ends
            .retain(|_, hand_end| hand_end.receiver_count() > 0);
        self.hand_ends
            .entry(item_id)
            .or_insert_with(|| watch::Sender::new(()))
            .subscribe()
    }

    // Wakes whoever follows the hand of `item_id`, and drops its signal once none follows it.
    fn tell_hand_end(&mut self, item_id: &QueueItemId) {
        if let Some(hand_end) = self.hand_ends.get(item_id) {
            hand_end.send_replace(());
            if hand_end.receiver_count() == 0 {
                self.hand_ends.remove(item_id);
            }
        }
    }

    /// Marks each of `items` handed for `run_id` by `route` to the process `process`, each under a
    /// fresh hand number.
    pub(super) fn mark_handed<Item: Borrow<QueueItemRecord>>(
        &mut self,
        items: &[Item],
        run_id: RunId,
        route: HandRoute,
        process: Option<ProviderProcessIdentity>,
    ) {
        for item in items {
            self.next_hand_number += 1;
            let item = Borrow::<QueueItemRecord>::borrow(item);
            // Native helper messages wait in a driver hook. They can be withdrawn until the
            // callback takes them, and never survive as part of the lead process's next turn.
            let route = if item
                .body
                .as_message()
                .is_some_and(|message| message.followup.is_none())
                && item
                    .child_handle
                    .as_ref()
                    .is_some_and(|handle| child_queue_agent(handle).is_none())
            {
                let handing = match route {
                    HandRoute::Driver(handing) | HandRoute::Continue { handing, .. } => {
                        MessageHanding {
                            can_withdraw: true,
                            kept_by_process: false,
                            ..handing
                        }
                    }
                };
                match route {
                    HandRoute::Driver(_) => HandRoute::Driver(handing),
                    HandRoute::Continue { is_kept, .. } => HandRoute::Continue {
                        is_kept,
                        handing,
                        waits_for_hook: true,
                    },
                }
            } else {
                route
            };
            self.handed.insert(
                item.id,
                HandedMessage {
                    run_id,
                    route,
                    process,
                    hand_number: self.next_hand_number,
                },
            );
        }
    }

    /// Records `run_id` as owed a resume at the release of the holds on `session_id`'s lead, once,
    /// and answers whether any holds it; nothing is recorded when none does.
    pub(super) fn owe_resume_after_hold(&mut self, session_id: SessionId, run_id: RunId) -> bool {
        let Some(holders) = self.lead_holds.get_mut(&session_id) else {
            return false;
        };
        if !holders.owed_resumes.contains(&run_id) {
            holders.owed_resumes.push(run_id);
        }
        true
    }

    /// Whether a hold on `session_id`'s lead stands other than `own`, a compaction's own hold that
    /// the items handed behind it go under.
    pub(super) fn is_lead_held_beyond(
        &self,
        session_id: SessionId,
        own: Option<LeadHoldId>,
    ) -> bool {
        self.lead_holds
            .get(&session_id)
            .is_some_and(|holders| holders.holds.iter().any(|hold| Some(*hold) != own))
    }

    /// A fresh lead hold's id, no other hold's.
    pub(super) fn mint_lead_hold_id(&mut self) -> LeadHoldId {
        self.next_lead_hold_id += 1;
        LeadHoldId(self.next_lead_hold_id)
    }

    /// The messages of `lead_waiting` that go now: not handed, except by a continue no resume
    /// keeps when `rereads_continue` (a continue that did not go delivered nothing), not kept for
    /// a next turn, and none of a session whose lead an undo or a compaction holds.
    pub(super) fn unhanded_of<Item: Borrow<QueueItemRecord>>(
        &self,
        lead_waiting: Vec<Item>,
        rereads_continue: bool,
    ) -> Vec<Item> {
        lead_waiting
            .into_iter()
            .filter(|item| {
                let item = Borrow::<QueueItemRecord>::borrow(item);
                let is_free = match self.handed.get(&item.id) {
                    None => true,
                    Some(handed) => match handed.route {
                        HandRoute::Continue { is_kept, .. } => rereads_continue && !is_kept,
                        HandRoute::Driver(_) => false,
                    },
                };
                is_free
                    && !self.next_turn_runs.contains_key(&item.id)
                    && (!item.goes_to_lead() || !self.lead_holds.contains_key(&item.session_id))
            })
            .collect()
    }

    /// The ids of the messages the continue of `run_id` holds, kept by an earlier resume or not as
    /// `is_kept` says.
    pub(super) fn continued_of(&self, run_id: RunId, is_kept: bool) -> Vec<QueueItemId> {
        self.handed
            .iter()
            .filter(|(_, handed)| {
                let is_continue_kept = match handed.route {
                    HandRoute::Continue { is_kept, .. } => Some(is_kept),
                    HandRoute::Driver(_) => None,
                };
                handed.run_id == run_id && is_continue_kept == Some(is_kept)
            })
            .map(|(item_id, _)| *item_id)
            .collect()
    }

    /// Where a hand puts a message for `run_id`, in `state`, its provider taking messages as
    /// `handing` says: at the turn's next step while the run takes messages at once; for its next
    /// turn while it waits on the person and its provider takes such a message during the turn,
    /// or while its turn runs held by interrupts that each send the waiting messages on as the next
    /// turn with no message put first, which leave what the provider holds to run right after the
    /// stopped turn; `None` while it takes neither or another interrupt holds it.
    pub(super) fn hand_rank(
        &self,
        state: RunState,
        run_id: RunId,
        handing: MessageHanding,
    ) -> Option<SteerRank> {
        let takes_next_turn_now = match handing.hands_next_turn_at {
            NextTurnHandMoment::DuringTurn => true,
            NextTurnHandMoment::AtTurnEnd => false,
        };
        if let Some(holders) = self.interrupt_holds.get(&run_id) {
            let is_turn_live = matches!(
                state,
                RunState::Running | RunState::WaitingForApproval | RunState::WaitingForInput
            );
            return (takes_next_turn_now && keeps_provider_queue(holders) && is_turn_live)
                .then_some(SteerRank::AfterTurn);
        }
        let takes_at_once = match handing.hands_at {
            HandMoment::AtOnce => true,
            HandMoment::AtToolBoundary => false,
        };
        if takes_at_once && self.takes_messages_now(state, run_id) {
            return Some(SteerRank::NextStep);
        }
        (takes_next_turn_now && state == RunState::WaitingForInput).then_some(SteerRank::AfterTurn)
    }

    /// Whether an interrupt holding `run_id` stops a hand at `rank`: every hand but one for after
    /// the turn under holds that each leave what the provider holds to run next.
    pub(super) fn is_hand_stopped_by_interrupt(&self, run_id: RunId, rank: SteerRank) -> bool {
        self.interrupt_holds
            .get(&run_id)
            .is_some_and(|holders| rank != SteerRank::AfterTurn || !keeps_provider_queue(holders))
    }

    /// Whether a run in `state` takes a message at once: while a turn runs or waits on an
    /// approval, and while it waits on input only when its provider holds a credits choice, which
    /// the message settles.
    fn takes_messages_now(&self, state: RunState, run_id: RunId) -> bool {
        match state {
            RunState::Running | RunState::WaitingForApproval => true,
            RunState::WaitingForInput => self.credits_choice_runs.contains(&run_id),
            RunState::Queued
            | RunState::Starting
            | RunState::Pausing
            | RunState::Paused
            | RunState::Completed
            | RunState::Interrupted
            | RunState::Stopped
            | RunState::Failed => false,
        }
    }
}

// Whether every interrupt in `holders` sends the waiting messages on as the next turn with none put
// first, which leaves what the provider holds to run right after the stopped turn.
fn keeps_provider_queue(holders: &HashMap<InterventionId, InterruptChoice>) -> bool {
    holders.values().all(|choice| {
        choice.pending == InterruptPendingChoice::NextTurn && choice.deliver_first.is_none()
    })
}

/// Whether `handed` is kept by the provider process it went to, which is still the session's
/// process `live_process`, for a turn that process starts with it: a driver's hand, or one a
/// resume kept, its outcome unknown. A new process that reuses the old one's id keeps nothing,
/// since its spawn sequence differs.
pub(super) fn is_kept_by_process(
    handed: &HandedMessage,
    live_process: Option<ProviderProcessIdentity>,
) -> bool {
    let handing = match handed.route {
        HandRoute::Driver(handing)
        | HandRoute::Continue {
            is_kept: true,
            handing,
            ..
        } => handing,
        HandRoute::Continue { is_kept: false, .. } => return false,
    };
    handing.kept_by_process && handed.process.is_some() && handed.process == live_process
}
