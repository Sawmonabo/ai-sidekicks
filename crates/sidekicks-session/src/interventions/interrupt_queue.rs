//! What an interrupt asks of the run queue: to hold its hands to the run while a person's interrupt
//! settles, to end the run with what the interrupt makes of the messages waiting for it, and, for
//! `Send now` on a provider that reads a priority message, to hand the message first instead.

use std::error::Error;

use futures::future::BoxFuture;
use sidekicks_contracts::provider::driver::methods::PROVIDER_WIRE_REASON_MAX_LEN;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::intervention::{InterventionId, RunLimit};
use sidekicks_contracts::run::queue::QueueItemId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::id::ClientUuid;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_provider::driver::run_control::InterruptPendingChoice;
use sidekicks_store::events::log_service::admission::AppendCancellation;

use crate::run::state_change::RunWriteCompanions;

/// A failure of the run queue's part in an interrupt, kept whole.
pub type InterruptQueueError = Box<dyn Error + Send + Sync>;

/// A person's choice for the messages waiting for the run they interrupt.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InterruptChoice {
    /// What becomes of the waiting messages.
    pub pending: InterruptPendingChoice,
    /// The waiting message that goes first in the next turn.
    pub deliver_first: Option<QueueItemId>,
}

impl InterruptChoice {
    /// Whether the run's end owes an order change or a return to the draft.
    pub fn changes_queue(self) -> bool {
        self.deliver_first.is_some() || self.pending == InterruptPendingChoice::ReturnToDraft
    }

    /// Settle the hold without moving the messages.
    pub const KEEP_WAITING: Self = Self {
        pending: InterruptPendingChoice::KeepWaiting,
        deliver_first: None,
    };
}

/// Whose interrupt ends the run, with what the run queue and the run's end need of it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InterruptCause {
    /// A person's, with their choice for the waiting messages.
    Person(InterruptChoice),
    /// The daemon's own at a limit, which leaves the waiting messages waiting, as the daemon's own
    /// for an undo does.
    Limit {
        /// The limit the run reached.
        limit: RunLimit,
        /// The turn the stop cut, which the run's end ends with the limit's cause.
        cut_turn: Option<SafeInt<1>>,
    },
    /// The daemon's own for an undo, which leaves the waiting messages waiting for the undo's
    /// release to order.
    Undo,
}

/// An interrupt that applied, as the write that ends its run takes it.
pub struct InterruptEnd {
    /// The run interrupted.
    pub run_id: RunId,
    /// The run version the interrupt was accepted at; a run ended since keeps that end.
    pub accepted_run_version: i64,
    /// Whose interrupt it is.
    pub cause: InterruptCause,
    /// The waiting messages the provider gave back with the interrupt, which none of it runs; a
    /// handed message not among them stays with the provider.
    pub canceled: Vec<QueueItemId>,
    /// The interrupt's row move and its event, which the run's end commits.
    pub verdict: RunWriteCompanions,
}

/// A person's `Send now` of a waiting message, on a run whose provider reads a priority message.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SendNow {
    /// The run the message waits for.
    pub run_id: RunId,
    /// A fresh decision must name the current run. A replay has already matched
    /// the saved run, request key and item and must still own the same mark.
    pub guard: SendNowGuard,
    /// Part of the request even when the provider can take the message without a stop.
    pub reason: Option<FreeFormText<PROVIDER_WIRE_REASON_MAX_LEN>>,
    /// The message handed first.
    pub item_id: QueueItemId,
    /// The request's idempotency key, which the message records.
    pub key: ClientUuid,
    /// The id the answer carries, which the message records with the key.
    pub intervention_id: InterventionId,
}

/// Which comparison authorizes a priority hand.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SendNowGuard {
    /// The version the person decided against.
    Version(SafeInt<0>),
    /// The original recorded intervention still marks this message.
    SavedMark,
}

/// What a `Send now` came to.
#[derive(Debug)]
pub enum SendNowOutcome {
    /// Marked to go ahead of what the provider holds: handed now where the run takes it, else
    /// first in the queue and handed first at the run's next hand.
    Sent {
        /// The id the message's mark records, which the answer carries.
        intervention_id: InterventionId,
    },
    /// The run moved past the version the person decided against; nothing was handed.
    Expired,
    /// A compaction or a message with an explicit turn speed needs its own turn.
    /// The interrupt puts it first without a priority hand or mark.
    Interrupts,
    /// The message has left the queue, or its provider did not give it back; nothing was handed.
    Refused(DomainError),
}

/// Ordering of a particular waiting message immediately before its interrupt.
pub enum SendNowOrder {
    /// The target moved before the queue could claim the message.
    Expired,
    /// The message is already first.
    First,
    /// The choice will move this message ahead of other waiting messages.
    Reorder,
    /// Nothing in this queue can satisfy the request.
    Refused(DomainError),
}

/// What happened to the opening of a queued child.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QueuedChildStop {
    /// The run and its waiting messages ended together.
    Stopped,
    /// The stop committed, but releasing a terminal hook or interrupt hold failed.
    StoppedWithCleanupFailure,
    /// A start won the race. A fresh read can decide whether to interrupt it.
    Started,
    /// The caller lost authority before the stop was queued.
    Canceled,
}

/// The run queue as an interrupt uses it.
pub trait InterruptQueue: Send + Sync {
    /// Cancels a queued child and its waiting messages in one write for a stop of the tree.
    fn stop_queued_child(
        &self,
        run_id: RunId,
        cancel: Option<AppendCancellation>,
    ) -> BoxFuture<'_, Result<QueuedChildStop, InterruptQueueError>>;

    /// Hands `send.item_id` to its run ahead of what the provider holds, with every waiting row
    /// taken back first and handed again after it, the request's key recorded on the message; a
    /// run that takes no message now keeps it first in the queue, marked, for its next hand. No
    /// interrupt is made. A message a `Send now` marked before, under any key, keeps that mark and
    /// answers its id, handed again first only when its provider no longer holds it. A compaction
    /// or a speed choice returns [`SendNowOutcome::Interrupts`]. Fails as the queue's read,
    /// write or hand fails, every row taken back handed again first.
    fn send_now(&self, send: SendNow)
    -> BoxFuture<'_, Result<SendNowOutcome, InterruptQueueError>>;

    /// Checks the message under the interrupt hold before even a queued run may be claimed.
    /// A stale press must never become an ordinary interruption of a different turn.
    fn send_now_order(
        &self,
        run_id: RunId,
        intervention_id: InterventionId,
        deliver_first: QueueItemId,
        version: SafeInt<0>,
    ) -> BoxFuture<'_, Result<SendNowOrder, InterruptQueueError>>;

    /// Restore a pending interrupt's reservation before buffered provider events can
    /// deliver a message. Recovery holds the provider session, so this must not wait
    /// for the queue. The dispatch takes the regular session lock before sending.
    fn restore_interrupt_hold(
        &self,
        session_id: SessionId,
        run_id: RunId,
        intervention_id: InterventionId,
        choice: InterruptChoice,
        is_accepted: bool,
    );

    /// Holds the queue's hands to `run_id` for the interrupt `intervention_id`, and the settling
    /// of an end of it seen meanwhile, until that interrupt's
    /// [`InterruptQueue::release_interrupt`]. Only a confirmed draft return follows moved
    /// messages at release. Send now stays with its named run.
    /// Returns false when the caller withdrew before the hold could be taken.
    /// Fails as the queue's read or write fails.
    fn hold_for_interrupt(
        &self,
        run_id: RunId,
        intervention_id: InterventionId,
        choice: InterruptChoice,
        cancel: Option<AppendCancellation>,
    ) -> BoxFuture<'_, Result<bool, InterruptQueueError>>;

    /// Ends the run as `end` says in one write, with the verdict and what the interrupt makes of
    /// the waiting messages: a person's choice applied, the daemon's own at a limit or for an undo
    /// left waiting, the end handed to the run engine with a limit's limit and the turn it cut.
    /// Answers `false` with nothing written when the run has ended since the accept. Fails as the
    /// write fails.
    fn end_run_for_interrupt(
        &self,
        end: InterruptEnd,
    ) -> BoxFuture<'_, Result<bool, InterruptQueueError>>;

    /// Applies `choice` to the messages of a run that ended first before letting its
    /// hold go. The last release hands any remaining messages again. Takes
    /// the session's queue itself, so it is never called under it. A second release of one
    /// interrupt changes nothing. Fails as the read, the choice's writes or the hand fail, the
    /// choice then recorded on the interrupt's row for the queue's next hold of the session, or
    /// its next start, to settle again.
    fn release_interrupt(
        &self,
        run_id: RunId,
        intervention_id: InterventionId,
        choice: InterruptChoice,
    ) -> BoxFuture<'_, Result<(), InterruptQueueError>>;

    /// [`InterruptQueue::release_interrupt`] for a run's end, which may be written under the
    /// session's queue. The release runs once the queue is free. A release that fails then
    /// is recorded as [`InterruptQueue::release_interrupt`]'s is.
    fn release_interrupt_at_run_end(
        &self,
        run_id: RunId,
        intervention_id: InterventionId,
        choice: InterruptChoice,
    ) -> BoxFuture<'_, Result<(), InterruptQueueError>>;
}
