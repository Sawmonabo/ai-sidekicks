//! What the delivery remembers between calls, all behind its one mutex: the messages handed to a
//! provider and not yet settled, the messages kept for a run's next turn, the runs holding a
//! credits choice or held for an interrupt, the sessions whose lead an undo or a compaction holds
//! with the signal each one's release sends, and each session's chain; with the rules that read
//! it.

use std::borrow::Borrow;
use std::collections::{HashMap, HashSet, VecDeque};
use std::hash::Hash;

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
use sidekicks_session::queue_store::{QueueItemOutcome, QueueItemRecord};

use tokio::sync::watch;

use crate::delivery::chain::SessionChain;

/// Only a native helper's own input waits for its hook or provider echo.
/// A relay keeps the child's address but is delivered to the owning agent.
pub(super) fn is_native_input(item: &QueueItemRecord) -> bool {
    item.body
        .as_message()
        .is_some_and(|message| message.followup.is_none())
        && item
            .child_handle
            .as_ref()
            .is_some_and(|handle| child_queue_agent(handle).is_none())
}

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
        /// Wait for a native helper hook or a user input echo before admission.
        waits_for_hook: bool,
        /// How the provider the resume went to takes messages.
        handing: MessageHanding,
    },
}

/// The first valid provider reply determines a hand's outcome.
#[derive(Clone, Debug)]
pub(super) enum HandReply {
    Taken(RunId),
    Refused(QueueItemOutcome),
    /// A missing opening receipt can still be settled by the exact provider echo.
    OpeningUnanswered,
    GivenBack,
}

/// One ordered entry per distinct receipt through verification, including read retries.
#[derive(Clone, Debug)]
pub(super) struct PendingChecks<Id> {
    order: VecDeque<Id>,
    checks: HashSet<Id>,
}

impl<Id> Default for PendingChecks<Id> {
    fn default() -> Self {
        Self {
            order: VecDeque::new(),
            checks: HashSet::new(),
        }
    }
}

impl<Id: Copy + Eq + Hash> PendingChecks<Id> {
    pub(super) fn queue(&mut self, id: Id) {
        if self.checks.insert(id) {
            self.order.push_back(id);
        }
    }

    pub(super) fn front(&self) -> Option<Id> {
        self.order.front().copied()
    }

    pub(super) fn advance(&mut self) {
        if let Some(id) = self.order.pop_front() {
            self.checks.remove(&id);
        }
    }
}

/// What still needs settling before a hand can be released.
#[derive(Clone, Debug)]
pub(super) enum PendingReceipt {
    /// A claimed hook has no provider echo. Wait for its own write outcome.
    HelperHook,
    Unanswered,
    /// Only another run in this session may take a message. A failed owner
    /// read preserves the order of distinct claims and the first direct reply.
    Checking {
        runs: Box<PendingChecks<RunId>>,
        following: Option<HandReply>,
        was_unanswered: bool,
    },
    Confirmed(HandReply),
}

/// The reason to preserve this hand's place through the queue write.
#[derive(Clone, Copy, Debug)]
pub(super) enum HandOrder {
    /// A priority write also reserves the person's Send now selection.
    Priority,
    /// A hook may return the whole batch, including the first waiting message.
    HelperHook,
}

/// A message the provider has been handed and the queue has not settled.
#[derive(Clone, Debug)]
pub(super) struct HandedMessage {
    /// The grant travels with this exact hand through a delayed provider write.
    pub(super) grant: Option<sidekicks_provider::driver::callback_tool::BridgeGrant>,
    /// The session that can report on this hand, even when a later run takes it.
    pub(super) session_id: SessionId,
    /// The run it was handed for.
    pub(super) run_id: RunId,
    /// How it was handed.
    pub(super) route: HandRoute,
    /// The provider process it went to, or `None` while none ran.
    pub(super) process: Option<ProviderProcessIdentity>,
    /// Unique for the delivery's life, so a late answer settles only the hand it was asked for.
    pub(super) hand_number: u64,
    /// A queued job has claimed this exact hand for provider dispatch.
    pub(super) dispatched: bool,
    /// The physical id reserved before a driver writes an echoable message.
    pub(super) provider_id: Option<QueueItemId>,
    /// The first message in the provider write. A steer is its own write.
    pub(super) write_key: QueueItemId,
    /// Later messages wait until this hand settles.
    pub(super) order: Option<HandOrder>,
    /// The reply still owed by the provider or by the queue writer.
    pub(super) receipt: Option<PendingReceipt>,
}

impl HandedMessage {
    /// The matching queued job still owns this hand until it dispatches or is canceled.
    fn is_unsent(&self) -> bool {
        !self.dispatched && self.receipt.is_none()
    }

    /// An outcome ready to write, including an unanswered opening, prevents redelivery.
    pub(super) fn is_confirmed(&self) -> bool {
        matches!(self.receipt, Some(PendingReceipt::Confirmed(_)))
    }

    /// The opening callback can be lost while its registered message is still arriving.
    pub(super) fn awaits_opening_echo(&self, run: RunId, provider_id: QueueItemId) -> bool {
        self.run_id == run
            && self.provider_id == Some(provider_id)
            && matches!(
                self.receipt,
                Some(PendingReceipt::Confirmed(HandReply::OpeningUnanswered))
            )
    }

    /// An unfinished admission or an unanswered steer or resume.
    pub(super) fn awaits_receipt(&self) -> bool {
        self.receipt.is_some() || matches!(self.route, HandRoute::Continue { .. })
    }

    /// Whether the provider record can settle this write. An earlier transfer
    /// check may still be outstanding when the driver returns a final answer.
    pub(super) fn needs_record(&self) -> bool {
        !self.is_confirmed()
            && !matches!(self.receipt, Some(PendingReceipt::HelperHook))
            && (matches!(self.route, HandRoute::Continue { is_kept: true, .. })
                || matches!(
                    self.receipt,
                    Some(
                        PendingReceipt::Unanswered
                            | PendingReceipt::Checking {
                                was_unanswered: true,
                                ..
                            }
                    )
                ))
    }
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

/// One interrupt's reservation, including the session needed to release it without a read.
pub(super) struct InterruptHold {
    /// Closes when this choice releases its place ahead of a run opening.
    pub(super) released: watch::Sender<()>,
    pub(super) session_id: SessionId,
    pub(super) choice: InterruptChoice,
    /// Only a selected item the queue admitted may be placed first at a later run end.
    pub(super) is_selected: bool,
    /// The last release failed before its choice could be written.
    pub(super) needs_settlement: bool,
}

type LateChecks = PendingChecks<(RunId, Option<QueueItemId>)>;

/// Everything the delivery keeps, guarded by one `std::sync::Mutex` never held across an await.
#[derive(Default)]
pub(super) struct DeliveryState {
    // The handed messages, by item; a hand leaves only through `forget_hand` or `retain_hands`.
    handed: HashMap<QueueItemId, HandedMessage>,
    /// A callback with no live hand cannot claim a queue item on another session.
    /// Its session's own chain must verify both identities before admitting it.
    pub(super) late: HashMap<(SessionId, QueueItemId), LateChecks>,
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
    pub(super) interrupt_holds: HashMap<RunId, HashMap<InterventionId, InterruptHold>>,
    /// A resume behind an interrupt or unanswered priority write, at the version it read.
    pub(super) deferred_resumes: HashMap<RunId, (SessionId, i64)>,
    /// Sessions whose lead an undo or a compaction holds, with each hold and the signal that closes
    /// once the last of them lets go; nothing of the session is handed until then.
    pub(super) lead_holds: HashMap<SessionId, LeadHolders>,
    /// Admission closes under the same mutex as the last check for queued replies.
    pub(super) receipts_closed: bool,
    /// One tool-boundary reader per active run, plus a flag for a later boundary.
    pub(super) boundaries: HashMap<(SessionId, RunId), bool>,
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

    /// One provider write can claim this hand until it reports its own receipt.
    pub(super) fn claim_helper(&mut self, item: QueueItemId, number: u64) -> Option<()> {
        let hand = self.handed.get_mut(&item)?;
        if hand.hand_number != number || self.receipts_closed || hand.receipt.is_some() {
            return None;
        }
        hand.order = Some(HandOrder::HelperHook);
        hand.receipt = Some(PendingReceipt::HelperHook);
        Some(())
    }

    /// A priority write without an answer may still arrive first.
    pub(super) fn keep_unanswered(&mut self, item_id: QueueItemId, priority: bool) {
        let Some(hand) = self.handed.get_mut(&item_id) else {
            return;
        };
        if !hand.is_confirmed() {
            // A continue can steer several messages independently. A refusal
            // of a later steer must not give an earlier routed input back.
            if let HandRoute::Continue {
                is_kept,
                waits_for_hook: true,
                ..
            } = &mut hand.route
            {
                *is_kept = true;
            }
            if priority {
                hand.order = Some(HandOrder::Priority);
            }
            if let PendingReceipt::Checking { was_unanswered, .. } =
                hand.receipt.get_or_insert(PendingReceipt::Unanswered)
            {
                *was_unanswered = true;
            }
        }
    }

    /// A later steer or resume cannot pass any member of a claimed batch.
    pub(super) fn holds_followers(&self, run_id: RunId) -> bool {
        self.handed
            .values()
            .any(|hand| hand.run_id == run_id && hand.order.is_some())
    }

    /// Only another priority write reserves the person's next selection.
    pub(super) fn awaits_priority(&self, run_id: RunId) -> bool {
        self.handed
            .values()
            .any(|hand| hand.run_id == run_id && matches!(hand.order, Some(HandOrder::Priority)))
    }

    /// On the session chain, a failed provisional write leaves the hand in place.
    /// Replace that result before retrying so a failed admission retains the echo.
    pub(super) fn confirm_opening_echo(
        &mut self,
        item: QueueItemId,
        run: RunId,
        provider_id: QueueItemId,
    ) -> bool {
        let Some(hand) = self.handed.get_mut(&item) else {
            return false;
        };
        if !hand.awaits_opening_echo(run, provider_id) {
            return false;
        }
        hand.receipt = Some(PendingReceipt::Confirmed(HandReply::Taken(run)));
        true
    }

    /// Keep replies in call order until the first valid one is known. A direct
    /// answer closes the list, so duplicates and later notices cost no space.
    pub(super) fn report(&mut self, item_id: QueueItemId, reply: HandReply) {
        let Some(hand) = self.handed.get_mut(&item_id) else {
            return;
        };
        let transfer = match reply {
            HandReply::Taken(id) if id != hand.run_id => Some(id),
            HandReply::Taken(_)
            | HandReply::Refused(_)
            | HandReply::OpeningUnanswered
            | HandReply::GivenBack => None,
        };
        match &mut hand.receipt {
            Some(PendingReceipt::HelperHook) if transfer.is_some() => {}
            Some(PendingReceipt::Checking {
                runs, following, ..
            }) if following.is_none() => {
                if let Some(id) = transfer {
                    runs.queue(id);
                } else {
                    *following = Some(reply);
                }
            }
            Some(PendingReceipt::Checking { .. } | PendingReceipt::Confirmed(_)) => {}
            receipt => {
                let was_unanswered = receipt.is_some();
                *receipt = Some(match transfer {
                    Some(id) => {
                        let mut runs = Box::<PendingChecks<RunId>>::default();
                        runs.queue(id);
                        PendingReceipt::Checking {
                            runs,
                            following: None,
                            was_unanswered,
                        }
                    }
                    None => PendingReceipt::Confirmed(reply),
                });
            }
        }
    }

    /// Resolve only the run and hand whose owner was checked. A failed claim
    /// exposes the next callback, or restores the prior withdrawable state.
    pub(super) fn resolve_transfer(
        &mut self,
        item_id: QueueItemId,
        number: u64,
        run_id: RunId,
        valid: bool,
    ) {
        let Some(hand) = self.handed.get_mut(&item_id) else {
            return;
        };
        let Some(PendingReceipt::Checking {
            runs,
            following,
            was_unanswered,
        }) = &mut hand.receipt
        else {
            return;
        };
        if hand.hand_number != number || runs.front() != Some(run_id) {
            return;
        }
        if valid {
            hand.receipt = Some(PendingReceipt::Confirmed(HandReply::Taken(run_id)));
        } else {
            runs.advance();
            if runs.front().is_some() {
                return;
            }
            hand.receipt = following
                .take()
                .map(PendingReceipt::Confirmed)
                .or_else(|| was_unanswered.then_some(PendingReceipt::Unanswered));
        }
    }

    /// A user's retry or cancellation waits for any earlier admission of its own item.
    pub(super) fn checking_late(&self, session: SessionId, item: QueueItemId) -> bool {
        self.late.contains_key(&(session, item))
    }

    /// A delayed write cannot attach its provider id to a replacement hand.
    pub(super) fn bind_dispatch(
        &mut self,
        item_id: QueueItemId,
        number: u64,
        provider_id: QueueItemId,
    ) -> bool {
        let Some(hand) = self.handed.get_mut(&item_id) else {
            return false;
        };
        if hand.hand_number != number || hand.provider_id.is_some() || hand.is_confirmed() {
            return false;
        }
        hand.provider_id = Some(provider_id);
        true
    }

    /// A registered client input can be one steer or an entire continue.
    /// Routing it does not confirm delivery. Only its physical opener can.
    pub(super) fn bind_input(
        &mut self,
        item: QueueItemId,
        number: u64,
        opener: QueueItemId,
    ) -> bool {
        if !self.bind_dispatch(item, number, opener) {
            return false;
        }
        let hand = self.handed.get_mut(&item).expect("the input just bound");
        hand.write_key = opener;
        if let HandRoute::Continue { waits_for_hook, .. } = &mut hand.route {
            *waits_for_hook = true;
        }
        true
    }

    /// Issuing a steer is the point after which a late reply must be reconciled.
    /// A deadline before this claim invalidates the job without touching a later hand.
    pub(super) fn dispatch_hand(&mut self, id: QueueItemId, number: u64) -> bool {
        let Some(hand) = self.handed.get_mut(&id) else {
            return false;
        };
        if hand.hand_number != number || !hand.is_unsent() {
            return false;
        }
        hand.dispatched = true;
        true
    }

    /// A question or spend hold blocks the child's queue in order. Invalidate
    /// later unsent hands with this one so stale jobs cannot pass it. A question
    /// may already have been answered, so request one fresh selection when
    /// spending is allowed. The spend hold has its own release.
    pub(super) fn release_blocked_hand(
        &mut self,
        item: &QueueItemRecord,
        number: u64,
        state: RunState,
        allowed: bool,
    ) -> bool {
        let Some(hand) = self.handed.get(&item.id) else {
            return false;
        };
        if hand.hand_number != number || !hand.is_unsent() {
            return false;
        }
        let run_id = hand.run_id;
        let question =
            state == RunState::WaitingForInput && !self.takes_messages_now(state, run_id);
        if item.goes_to_lead() || (allowed && !question) {
            self.forget_hand(&item.id);
            return false;
        }
        self.retain_hands(|pending| {
            pending.run_id != run_id || pending.hand_number < number || !pending.is_unsent()
        });
        allowed
    }

    /// An unsent hand can be withdrawn locally. An issued one needs the provider's answer.
    pub(super) fn drop_unsent(&mut self, id: QueueItemId, number: u64) {
        if self
            .handed
            .get(&id)
            .is_some_and(|hand| hand.hand_number == number && hand.is_unsent())
        {
            self.forget_hand(&id);
        }
    }

    /// Marks each of `items` handed for `run_id` by `route` to the process `process`, each under a
    /// fresh hand number. Returns the first number of this consecutive batch.
    pub(super) fn mark_handed<Item: Borrow<QueueItemRecord>>(
        &mut self,
        items: &[Item],
        run_id: RunId,
        route: HandRoute,
        process: Option<ProviderProcessIdentity>,
    ) -> u64 {
        let first_number = self.next_hand_number + 1;
        let Some(first) = items.first() else {
            return first_number;
        };
        let first = Borrow::<QueueItemRecord>::borrow(first).id;
        for item in items {
            self.next_hand_number += 1;
            let item = Borrow::<QueueItemRecord>::borrow(item);
            // Let the driver reclaim a waiting hook message or report a direct
            // write as taken. Neither belongs to the lead's next turn.
            let route = if is_native_input(item) {
                let withdrawable = |handing: MessageHanding| MessageHanding {
                    can_withdraw: true,
                    kept_by_process: false,
                    ..handing
                };
                match route {
                    HandRoute::Driver(handing) => HandRoute::Driver(withdrawable(handing)),
                    HandRoute::Continue {
                        is_kept, handing, ..
                    } => HandRoute::Continue {
                        is_kept,
                        handing: withdrawable(handing),
                        waits_for_hook: true,
                    },
                }
            } else {
                route
            };
            self.handed.insert(
                item.id,
                HandedMessage {
                    grant: super::bridge::bridge_grant(item).cloned(),
                    session_id: item.session_id,
                    run_id,
                    route,
                    process,
                    hand_number: self.next_hand_number,
                    dispatched: matches!(route, HandRoute::Continue { .. }),
                    provider_id: None,
                    write_key: match route {
                        HandRoute::Driver(_) => item.id,
                        HandRoute::Continue { .. } => first,
                    },
                    order: None,
                    receipt: None,
                },
            );
        }
        first_number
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
                    Some(handed) if handed.receipt.is_some() => false,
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
    pub(super) fn continued_of(
        &self,
        session_id: SessionId,
        run_id: RunId,
        is_kept: bool,
    ) -> Vec<QueueItemId> {
        self.handed
            .iter()
            .filter(|(_, handed)| {
                let is_continue_kept = match handed.route {
                    HandRoute::Continue { is_kept, .. } => Some(is_kept),
                    HandRoute::Driver(_) => None,
                };
                handed.session_id == session_id
                    && handed.run_id == run_id
                    && !handed.is_confirmed()
                    && is_continue_kept == Some(is_kept)
            })
            .map(|(item_id, _)| *item_id)
            .collect()
    }

    /// Both unanswered steers and unanswered resumes use the provider's final record.
    pub(super) fn awaiting_record(&self, session_id: SessionId, run_id: RunId) -> Vec<QueueItemId> {
        let mut pending: Vec<_> = self
            .hands()
            .filter(|(_, hand)| {
                hand.session_id == session_id
                    && hand.run_id == run_id
                    && hand.needs_record()
                    && !matches!(hand.receipt, Some(PendingReceipt::Checking { .. }))
            })
            .map(|(id, hand)| (hand.hand_number, *id))
            .collect();
        pending.sort_unstable_by_key(|(number, _)| *number);
        pending.into_iter().map(|(_, id)| id).collect()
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

    /// A child's steer belongs to the current run. Use the same rule for
    /// selection and dispatch, including a question opened between them.
    pub(super) fn accepts_hand(
        &self,
        run_id: RunId,
        state: RunState,
        item: &QueueItemRecord,
    ) -> bool {
        if item.goes_to_lead() {
            super::accepts_steer(state)
        } else {
            self.takes_messages_now(state, run_id)
        }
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
fn keeps_provider_queue(holders: &HashMap<InterventionId, InterruptHold>) -> bool {
    holders.values().all(|hold| {
        let choice = hold.choice;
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
