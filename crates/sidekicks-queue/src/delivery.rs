//! Hands a live run the messages waiting for it, each under its own queue item id, as its driver
//! says its provider takes them: at once, the provider holding each to its own next step, or at
//! the turn's next tool boundary, the daemon holding them until then. A message sent while the run
//! waits on the person's input goes as the next turn instead, except while the provider holds a
//! credits choice, which the message settles: handed during the turn marked for after it where the
//! driver says its provider keeps such a message out of the turn and runs it next, ahead of a turn
//! the provider would start by itself, else held until the turn ends, as is one answering a
//! question or setting its turn's speed or workspace, which only a turn it opens reads. A review
//! of the working tree or the branch goes to such a provider for after the running turn, once every
//! item ahead of it is handed, and the turn the provider starts with it is a run of its own; a
//! review of the staged set and a hand-off seed each open a run of their own. A build instruction
//! can enter a running Build turn if its driver supports that. A compaction runs between turns.
//! Nothing is handed for after the turn ahead of an item waiting for its own turn.
//! A message with an explicit speed always opens its own turn. Steers and resumes
//! leave it and the items behind it in the queue until their turn comes.
//!
//! A handed message stays `queued` until the provider's record shows it took it, the run's end or
//! a withdraw settles it. Until then no edit, removal or reorder moves it, except by a withdraw,
//! which a change waits for only so long: one not given back in time reads not delivered, so a
//! stuck process never holds the session's writes, and is admitted after all if the provider then
//! shows it took it. A message the provider's process keeps past its run's end stays handed while
//! that process runs; once it is gone, the message waits for the person's next send, unless a
//! resume sent it, whose record then says what became of it. While an
//! interrupt of a run is under way nothing more is handed to it, and while an undo or a compaction
//! holds a session's lead nothing of the whole session is handed. Every hand, withdraw and settle
//! of a session's messages runs on one chain per session, so they reach the driver in the order
//! the queue decided them.

use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::time::Duration;

use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::queue::QueueItemId;
use sidekicks_contracts::run::state::RunState;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_provider::driver::attachments::AttachmentResolver;
use sidekicks_provider::driver::contract::ProviderDriver;
use sidekicks_provider::driver::contract::params_and_results::RunOpeningItem;
use sidekicks_provider::driver::message_handing::{HandMoment, MessageHanding, NextTurnHandMoment};
use sidekicks_provider::driver::registry::ProviderRegistry;
use sidekicks_provider::driver::run_control::{
    ApplyInterventionParams, RunToolBoundary, SteerPayload, SteerRank,
};
use sidekicks_provider::process_identity::{ProviderProcessIdentity, ProviderProcessIds};
use sidekicks_session::driver_resolution::{LiveRunDriverError, read_run_driver};
use sidekicks_session::queue_store::{QueueItemOutcome, QueueItemReader, QueueItemRecord};
use sidekicks_session::run::read::{RunRead, RunStateReader, read_run_through, safe_run_version};
use sidekicks_std::keyed_lock::KeyHold;
use sidekicks_std::mutex_lock::lock;
use sidekicks_store::database::connection::read_pool::{
    DatabaseReadError, DatabaseReadPool, ReadLength,
};
use tokio::sync::{oneshot, watch};
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

use crate::delivery::chain::{ChainJob, SessionChain};
use crate::delivery::state::{
    DeliveryState, HandReply, HandRoute, PendingReceipt, is_kept_by_process,
};
use crate::provider_session::ProviderSessions;
use crate::recorder::{QueueRecordError, QueueRecorder};
use crate::refusals::UnreturnedReason;
use crate::session_lock::QueueSessionLock;

mod chain;
mod continued;
mod interrupt;
mod lead_hand;
mod lead_hold;
mod replies;
pub mod run_end;
mod state;
#[cfg(any(test, feature = "test-support"))]
pub mod test_fixture;
mod withdraw;

pub(crate) use self::interrupt::InterruptHoldRelease;
pub(crate) use self::lead_hand::{LeadHand, needs_speed_opening};
use self::lead_hand::{after_turn_hands, now_and_reviews_behind_turn};
pub(crate) use self::lead_hold::CompactionCall;
pub(crate) use self::state::LeadHoldId;

/// How long a change waits for a provider to give its handed messages back.
pub(crate) const WITHDRAW_DEADLINE: Duration = Duration::from_secs(10);

/// Which waiting items the queue already took: openings of runs whose drivers are being started,
/// and held compactions running.
pub(crate) trait OpeningMessages: Send + Sync {
    /// Whether the waiting item `item` opens the run it waits for, whose driver is being started,
    /// which that start delivers, or is a held compaction running.
    fn is_opening(&self, item: &QueueItemRecord) -> bool;

    /// Takes the item an undo's release reserved as the opening of `run_id`, which a resume of the
    /// run delivers first; `None` when none is reserved.
    fn take_reserved(&self, run_id: RunId) -> Option<QueueItemId>;
}

/// Continues an interrupted run with the messages waiting for it.
pub(crate) trait InterruptedRunContinuation: Send + Sync {
    /// Checks the session accountant immediately before a deferred steer.
    fn spend_allows_hand(
        &self,
        session_id: SessionId,
    ) -> futures::future::BoxFuture<'_, Result<bool, crate::error::QueueError>>;

    /// Schedules settlement after a hand's reply. Never waits for the session lock.
    fn continue_interrupted_run(&self, session_id: SessionId, run_id: RunId);
}

/// Continues a lead the daemon's restart holds once a paused helper beneath it was continued.
pub(crate) trait HeldLeadContinuation: Send + Sync {
    /// Called once `helper_run_id` of `session_id` was written `running` with its messages kept.
    fn continue_held_lead(&self, session_id: SessionId, helper_run_id: RunId);
}

/// What the delivery reads, writes and calls.
pub(crate) struct QueueDeliveryDeps {
    /// The read pool every queue and run read goes through.
    pub(crate) pool: Arc<DatabaseReadPool>,
    /// Records each message's outcome.
    pub(crate) recorder: Arc<QueueRecorder>,
    /// The drivers, found by the provider a run is bound to.
    pub(crate) providers: Arc<ProviderRegistry>,
    /// The queue's own per-session lock, never the session append lock: a withdraw waits under it.
    pub(crate) session_lock: Arc<QueueSessionLock>,
    /// The identity of each session's provider process.
    pub(crate) processes: Arc<dyn ProviderProcessIds>,
    /// Which waiting messages open a run being started.
    pub(crate) openings: Arc<dyn OpeningMessages>,
    /// Continues an interrupted run once the provider kept nothing more for it.
    pub(crate) continuation: Arc<dyn InterruptedRunContinuation>,
    /// Continues the held lead of a paused helper the person continued.
    pub(crate) held_lead_continuation: Arc<dyn HeldLeadContinuation>,
    /// The provider sessions, which open the session of a paused run being continued; held weakly,
    /// since their resumed runs' settle holds this delivery.
    pub(crate) provider_sessions: Weak<ProviderSessions>,
    /// Binds a kept message's files to their stored copies, for the words a continued helper's
    /// messages make.
    pub(crate) attachments: Arc<dyn AttachmentResolver>,
}

/// What a withdraw ahead of a change found: the message is the queue's to change, or it stays
/// with its provider for the reason given.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum QueueWithdrawal {
    /// Given back and still waiting: the queue's to change.
    Returned,
    /// Not the queue's to change.
    Unreturned(UnreturnedReason),
}

/// Why the delivery could not read, resolve a driver or record a message's outcome; every cause
/// is kept.
#[derive(Debug, thiserror::Error)]
pub enum DeliveryError {
    /// SQLite refused a read, or a stored value does not read as its type.
    #[error("the run queue's read failed")]
    Read(#[from] rusqlite::Error),
    /// The read pool did not run a read.
    #[error("the run queue's read did not reach the database")]
    Pool(#[from] DatabaseReadError),
    /// The run's driver was not resolved: the run has no binding, or no driver answers its
    /// provider.
    #[error("the run's provider driver could not be found")]
    Driver(#[from] LiveRunDriverError),
    /// A message's outcome was not recorded.
    #[error("a queued message's outcome was not recorded")]
    Record(#[from] QueueRecordError),
}

// The state every clone of one delivery shares, and the tasks it runs on its own: each chain's
// drain, a tool boundary's hand and a withdraw's late answer.
struct DeliveryShared {
    deps: QueueDeliveryDeps,
    state: Mutex<DeliveryState>,
    tasks: TaskTracker,
    stopping: CancellationToken,
}

/// Hands live runs their waiting messages, and takes them back ahead of a change. A cheap handle;
/// clones share one state.
#[derive(Clone)]
pub struct QueueDelivery {
    shared: Arc<DeliveryShared>,
}

impl QueueDelivery {
    /// A delivery over `deps`, holding nothing.
    pub(crate) fn new(deps: QueueDeliveryDeps) -> Self {
        Self {
            shared: Arc::new(DeliveryShared {
                deps,
                state: Mutex::new(DeliveryState::default()),
                tasks: TaskTracker::new(),
                stopping: CancellationToken::new(),
            }),
        }
    }

    /// Keep the lead's waiting items for their own turn while its saved
    /// role opens. The normal end or withdrawal releases these holds.
    pub(crate) fn keep_after_prompt(&self, run_id: RunId, waiting: &[QueueItemRecord]) {
        self.lock_state().next_turn_runs.extend(
            waiting
                .iter()
                .filter(|item| item.goes_to_lead())
                .map(|item| (item.id, run_id)),
        );
    }

    /// Takes `item`, just sent, into the live run `run_id`: kept for the next turn while the run
    /// waits on input with no credits choice held and its provider takes a next turn's message
    /// only at the turn's end, no hand sends `item` for after the turn, as one that sets what only
    /// a turn it opens reads, or an earlier message waits kept for that turn, so `item` never goes
    /// ahead of it; else handed as [`QueueDelivery::hand_waiting`] does; left
    /// waiting while an undo or a compaction holds the session's lead. Called under `hold`; fails
    /// as that does.
    pub(crate) async fn accept_send(
        &self,
        hold: &KeyHold<'_, SessionId>,
        item: &QueueItemRecord,
        run_id: RunId,
    ) -> Result<(), DeliveryError> {
        if item.goes_to_lead() && self.is_lead_held(*hold.key()) {
            return Ok(());
        }
        let Some(run) = self.read_run(run_id).await? else {
            return Ok(());
        };
        // A run that is still opening may not have a binding yet. Its first hand reads the queue.
        if !accepts_steer(run.state) {
            return Ok(());
        }
        let driver = read_run_driver::<DeliveryError>(
            &self.shared.deps.pool,
            &self.shared.deps.providers,
            run_id,
        )
        .await?;
        if run.state == RunState::WaitingForInput {
            let is_kept_for_next_turn = match driver.message_handing().hands_next_turn_at {
                NextTurnHandMoment::AtTurnEnd => true,
                NextTurnHandMoment::DuringTurn => {
                    LeadHand::of(item.clone(), SteerRank::AfterTurn).is_none()
                }
            };
            let mut state = self.lock_state();
            // Sent last, so any message already kept for the run's next turn is ahead of it.
            let is_behind_kept = state
                .next_turn_runs
                .values()
                .any(|kept_run_id| *kept_run_id == run_id);
            if (is_kept_for_next_turn || is_behind_kept)
                && !state.credits_choice_runs.contains(&run_id)
            {
                state.next_turn_runs.insert(item.id, run_id);
                return Ok(());
            }
        }
        self.hand_waiting_of(hold, &run, run_id, driver).await
    }

    /// Hands `run_id` every lead message waiting for it not yet handed, in the queue's order,
    /// when its provider takes messages at once and the run takes them now, or, while the run
    /// waits on the person, those for its next turn that its provider takes during the turn;
    /// nothing while an interrupt holds the run. A message a person sent now goes first, marked
    /// priority, so the provider reads it ahead of what it holds. Called under `hold`, so the
    /// hands join the chain in call order. Fails when a read fails or the run's driver is refused.
    pub(crate) async fn hand_waiting(
        &self,
        hold: &KeyHold<'_, SessionId>,
        run_id: RunId,
    ) -> Result<(), DeliveryError> {
        let Some(run) = self.read_run(run_id).await? else {
            return Ok(());
        };
        if run.state.is_terminal() || matches!(run.state, RunState::Queued | RunState::Starting) {
            return Ok(());
        }
        let driver = read_run_driver::<DeliveryError>(
            &self.shared.deps.pool,
            &self.shared.deps.providers,
            run_id,
        )
        .await?;
        self.hand_waiting_of(hold, &run, run_id, driver).await
    }

    // Hands the run `run`, read with its `driver`, what `hand_waiting` hands it.
    async fn hand_waiting_of(
        &self,
        hold: &KeyHold<'_, SessionId>,
        run: &RunRead,
        run_id: RunId,
        driver: Arc<dyn ProviderDriver>,
    ) -> Result<(), DeliveryError> {
        let handing = driver.message_handing();
        let session_id = *hold.key();
        let process = self.shared.deps.processes.process_identity(&session_id);
        let (waiting, mut state) = self.waiting_to_hand(Some(run), run_id, handing).await?;
        self.push_waiting_hands(&mut state, session_id, run_id, &driver, waiting, process);
        Ok(())
    }

    /// Hands `first`, waiting for `run_id` and taken back from the provider, to the run marked
    /// priority, so the provider reads it ahead of what it holds, then every other lead message
    /// waiting for the run, in the queue's order, as [`QueueDelivery::hand_waiting`] does; nothing
    /// while an undo or a compaction holds the session's lead. Called under `hold`, so the priority
    /// hand joins the chain first. Fails when a read fails or the run's driver is refused.
    pub(crate) async fn hand_first(
        &self,
        hold: &KeyHold<'_, SessionId>,
        run_id: RunId,
        first: LeadHand,
    ) -> Result<(), DeliveryError> {
        let session_id = *hold.key();
        // `first` reaches no read of the waiting messages, so the lead's hold is read for it here.
        if first.item.goes_to_lead() && self.is_lead_held(session_id) {
            return Ok(());
        }
        let driver = read_run_driver::<DeliveryError>(
            &self.shared.deps.pool,
            &self.shared.deps.providers,
            run_id,
        )
        .await?;
        let handing = driver.message_handing();
        let run = self.read_run(run_id).await?;
        let process = self.shared.deps.processes.process_identity(&session_id);
        // Both hands join the chain under one hold of the state, so the priority hand's end, a
        // steer whose turn ended among them, cannot free the message for the rest's hand to send.
        let (waiting, mut state) = self.waiting_to_hand(run.as_ref(), run_id, handing).await?;
        if !run.is_some_and(|run| accepts_steer(run.state))
            || state.hand_of(&first.item.id).is_some()
            || state.is_hand_stopped_by_interrupt(run_id, SteerRank::Priority)
        {
            return Ok(());
        }
        let items = vec![first];
        let first = state.mark_handed(&items, run_id, HandRoute::Driver(handing), process);
        let job = ChainJob::Hand {
            first,
            run_id,
            driver: Arc::clone(&driver),
            items,
            behind_hold: None,
        };
        self.push_job(&mut state, session_id, job);
        self.push_waiting_hands(&mut state, session_id, run_id, &driver, waiting, process);
        Ok(())
    }

    // Resolve the driver and take the session lock away from the provider's event reader.
    async fn hand_waiting_messages(
        &self,
        boundary: RunToolBoundary,
    ) -> Result<(), crate::error::QueueError> {
        let RunToolBoundary { session_id, run_id } = boundary;
        let driver = read_run_driver::<DeliveryError>(
            &self.shared.deps.pool,
            &self.shared.deps.providers,
            run_id,
        )
        .await?;
        let handing = driver.message_handing();
        if handing.hands_at == HandMoment::AtToolBoundary {
            let hold = self
                .shared
                .deps
                .session_lock
                .hold_checked(session_id)
                .await?;
            self.hand_at_boundary(&hold, run_id, driver, handing)
                .await?;
        }
        Ok(())
    }

    // Pushes the boundary's steer of every lead message waiting for `run_id` and not yet handed,
    // under `hold`, unless an interrupt holds the run.
    async fn hand_at_boundary(
        &self,
        hold: &KeyHold<'_, SessionId>,
        run_id: RunId,
        driver: Arc<dyn ProviderDriver>,
        handing: MessageHanding,
    ) -> Result<(), DeliveryError> {
        let session_id = *hold.key();
        if self.is_held_for_interrupt(run_id) {
            return Ok(());
        }
        let process = self.shared.deps.processes.process_identity(&session_id);
        let (lead_waiting, mut state) = self.lead_waiting_under_lock(run_id).await?;
        // A tool boundary is a step of the running turn, so the reviews behind it go with them.
        let hands = now_and_reviews_behind_turn(
            lead_waiting,
            SteerRank::NextStep,
            handing,
            HandMoment::AtToolBoundary,
            &state,
        );
        let items = state.unhanded_of(hands, false);
        if items.is_empty() {
            return Ok(());
        }
        let first = state.mark_handed(&items, run_id, HandRoute::Driver(handing), process);
        let job = ChainJob::ToolBoundary {
            first,
            run_id,
            driver,
            items,
        };
        self.push_job(&mut state, session_id, job);
        Ok(())
    }

    // Forgets the hand of each of `canceled` the provider was handed, as the provider gave them
    // back with an interrupt; each stays waiting. An id never handed is ignored.
    fn give_back(&self, run_id: RunId, canceled: &[QueueItemId]) {
        let mut state = self.lock_state();
        for item_id in canceled {
            let Some(hand) = state.hand_of(item_id) else {
                continue;
            };
            if hand.run_id != run_id || hand.is_confirmed() {
                continue;
            }
            if matches!(hand.receipt, Some(PendingReceipt::Checking { .. })) {
                state.report(*item_id, HandReply::GivenBack);
            } else {
                state.forget_hand(item_id);
            }
        }
    }

    /// Forgets that the provider was handed any of `item_ids` or that one waits for a next turn,
    /// once another's write moved them.
    pub(crate) fn forget(&self, item_ids: &[QueueItemId]) {
        let mut state = self.lock_state();
        for item_id in item_ids {
            state.forget_hand(item_id);
            state.next_turn_runs.remove(item_id);
        }
    }

    /// A receiver whose `changed` answers once the hand of `item_id` is forgotten: taken,
    /// settled, given back or withdrawn. Its `changed` never fails while it lives.
    pub(crate) fn follow_hand_end(&self, item_id: QueueItemId) -> watch::Receiver<()> {
        self.lock_state().follow_hand_end(item_id)
    }

    /// Settles once every job pushed on the session's chain before it has settled.
    pub(crate) async fn settle(&self, session_id: SessionId) {
        self.run_between_hands(session_id, async {}).await;
    }

    /// Runs `task` on the session's chain, once every job pushed before it has settled and before
    /// any pushed after it, so no message changes state while it reads and writes.
    pub(crate) async fn run_between_hands<Output>(
        &self,
        session_id: SessionId,
        task: impl Future<Output = Output>,
    ) -> Output {
        let (go_sender, go) = oneshot::channel();
        // The drain waits until this closes, when the task is done or its caller left.
        let (done, done_receiver) = oneshot::channel::<()>();
        self.push(
            session_id,
            ChainJob::Gate {
                go: go_sender,
                done: done_receiver,
            },
        );
        // A chain dropped with the runtime has nothing left to wait for.
        go.await.unwrap_or(());
        let output = task.await;
        drop(done);
        output
    }

    // Takes a hold by `take` on the state, then waits until the session's chain has no hand inside
    // its driver call that `is_clear` refuses; the jobs queued on the chain are never waited for.
    // Called under `hold`.
    async fn hold_and_wait_out(
        &self,
        hold: &KeyHold<'_, SessionId>,
        take: impl FnOnce(&mut DeliveryState),
        is_clear: impl FnMut(&Option<RunId>) -> bool,
    ) {
        let in_flight = {
            let mut state = self.lock_state();
            take(&mut state);
            state
                .chains
                .get(hold.key())
                .map(SessionChain::follow_in_flight)
        };
        if let Some(mut in_flight) = in_flight {
            let settled = in_flight.wait_for(is_clear).await;
            // A closed follow means the chain ended, with nothing in flight.
            drop(settled);
        }
    }

    /// Records whether the provider holds a credits choice on `run_id`, which a message settles.
    pub(crate) fn note_credits_choice(&self, run_id: RunId, is_held: bool) {
        let mut state = self.lock_state();
        if is_held {
            state.credits_choice_runs.insert(run_id);
        } else {
            state.credits_choice_runs.remove(&run_id);
        }
    }

    /// Settles what was handed to the ended run `run_id`: its credits choice, its next-turn marks
    /// and every hand go, but one the session's live provider process keeps and one a resume kept,
    /// which waits for the provider's word or, once no live process holds it, its record; the
    /// run's other waiting messages are left for the next run. Called after
    /// [`QueueDelivery::settle`].
    pub(crate) fn end_run(&self, session_id: SessionId, run_id: RunId) {
        let live_process = self.shared.deps.processes.process_identity(&session_id);
        let mut state = self.lock_state();
        state.deferred_resumes.remove(&run_id);
        state.credits_choice_runs.remove(&run_id);
        state.retain_hands(|handed| {
            handed.run_id != run_id
                || handed.awaits_receipt()
                || is_kept_by_process(handed, live_process)
        });
        state
            .next_turn_runs
            .retain(|_, next_turn_run_id| *next_turn_run_id != run_id);
    }

    /// Forgets each message of `session_id` a provider process kept past its ended run when that
    /// process is no longer the session's, and answers those runs: each message stays waiting and
    /// goes with the person's next send, never on its own. Fails when a read fails.
    pub(crate) async fn forget_kept_by_gone_process(
        &self,
        session_id: SessionId,
    ) -> Result<Vec<RunId>, DeliveryError> {
        let live_process = self.shared.deps.processes.process_identity(&session_id);
        let kept_by_gone: Vec<(QueueItemId, u64, RunId)> = self
            .lock_state()
            .hands()
            .filter(|(_, handed)| {
                let is_kept = match handed.route {
                    HandRoute::Driver(handing) => handing.kept_by_process,
                    HandRoute::Continue { .. } => false,
                };
                is_kept && handed.receipt.is_none() && !is_kept_by_process(handed, live_process)
            })
            .map(|(item_id, handed)| (*item_id, handed.hand_number, handed.run_id))
            .collect();
        if kept_by_gone.is_empty() {
            return Ok(Vec::new());
        }
        let of_ended_runs = self
            .shared
            .deps
            .pool
            .read(ReadLength::Short, move |reader| {
                let items = QueueItemReader::new(reader);
                let runs = RunStateReader::new(reader);
                let mut of_ended_runs = Vec::new();
                for (item_id, hand_number, run_id) in kept_by_gone {
                    let is_session_item = items
                        .get(&item_id)?
                        .is_some_and(|item| item.session_id == session_id);
                    let has_run_ended = runs
                        .read_run(&run_id)?
                        .is_some_and(|run| run.state.is_terminal());
                    if is_session_item && has_run_ended {
                        of_ended_runs.push((item_id, hand_number, run_id));
                    }
                }
                Ok::<_, DeliveryError>(of_ended_runs)
            })
            .await?;
        let mut state = self.lock_state();
        let mut ended_run_ids = Vec::new();
        for (item_id, hand_number, run_id) in of_ended_runs {
            // A hand made since the snapshot is not the one read.
            let is_same_hand = state
                .hand_of(&item_id)
                .is_some_and(|hand| hand.hand_number == hand_number && hand.receipt.is_none());
            if is_same_hand {
                state.forget_hand(&item_id);
                if !ended_run_ids.contains(&run_id) {
                    ended_run_ids.push(run_id);
                }
            }
        }
        Ok(ended_run_ids)
    }

    /// Whether the provider has been handed `item_id` and has not yet said what became of it.
    pub(crate) fn is_handed(&self, item_id: &QueueItemId) -> bool {
        self.lock_state().hand_of(item_id).is_some()
    }

    /// Whether admission has taken this item to start a run or perform a compaction.
    pub(crate) fn is_opening(&self, item: &QueueItemRecord) -> bool {
        self.shared.deps.openings.is_opening(item)
    }

    /// A message claimed by admission or selected for an interrupt stays in place until
    /// that operation settles. Other messages in its run can still be changed.
    pub(crate) fn is_reserved(&self, item: &QueueItemRecord) -> bool {
        self.is_opening(item) || self.has_send_now_hold(item, None)
    }

    /// Whether the session's live provider process keeps a message handed for `run_id`, which it
    /// starts a turn of its own with.
    pub(crate) fn is_message_kept_for_run(&self, session_id: SessionId, run_id: RunId) -> bool {
        let live_process = self.shared.deps.processes.process_identity(&session_id);
        self.lock_state().hands().any(|(_, hand)| {
            hand.run_id == run_id
                && (hand.awaits_receipt() || is_kept_by_process(hand, live_process))
        })
    }

    /// Marks the delivery stopping, so [`QueueDelivery::wait`] answers once no task of its own
    /// runs; a task started after still counts.
    pub(crate) fn close(&self) {
        self.shared.tasks.close();
        self.shared.stopping.cancel();
        self.shared.deps.session_lock.close();
        let state = self.lock_state();
        for held in state
            .interrupt_holds
            .values()
            .flat_map(|holds| holds.values())
        {
            held.released.send_replace(());
        }
        for held in state.lead_holds.values() {
            held.released.send_replace(());
        }
    }

    /// Waits, once closed, for every task the delivery runs on its own: each chain's drain, so a
    /// hand in flight finishes or fails before it answers.
    pub(crate) async fn wait(&self) {
        self.shared.tasks.wait().await;
    }

    // The delivery's state. No holder awaits or panics while it changes the state, so a poisoned
    // lock still guards a whole state.
    fn lock_state(&self) -> MutexGuard<'_, DeliveryState> {
        lock(&self.shared.state)
    }

    fn forget_hand(&self, item_id: QueueItemId) {
        let mut state = self.lock_state();
        let released = state
            .hand_of(&item_id)
            .filter(|hand| hand.blocks_followers)
            .map(|hand| (hand.session_id, hand.run_id));
        state.forget_hand(&item_id);
        drop(state);
        if let Some((session, run)) = released {
            self.hand_followers(session, run);
        }
    }

    async fn read_run(&self, run_id: RunId) -> Result<Option<RunRead>, DeliveryError> {
        read_run_through(&self.shared.deps.pool, run_id).await
    }

    async fn read_item(
        &self,
        item_id: QueueItemId,
    ) -> Result<Option<QueueItemRecord>, DeliveryError> {
        self.shared
            .deps
            .pool
            .read(ReadLength::Short, move |reader| {
                Ok::<_, DeliveryError>(QueueItemReader::new(reader).get(&item_id)?)
            })
            .await
    }

    async fn read_waiting(&self, run_id: RunId) -> Result<Vec<QueueItemRecord>, DeliveryError> {
        self.shared
            .deps
            .pool
            .read(ReadLength::Short, move |reader| {
                let waiting = QueueItemReader::new(reader).public_waiting_for_run(&run_id)?;
                Ok::<_, DeliveryError>(waiting)
            })
            .await
    }

    // The hands of the lead items waiting for `run_id` that a hand sends now, in the queue's order,
    // each at the rank the provider reads it, beside the state locked to hand them: none when the
    // run is gone, takes none now or an interrupt holds it, as `hand_rank` reads it.
    async fn waiting_to_hand(
        &self,
        run: Option<&RunRead>,
        run_id: RunId,
        handing: MessageHanding,
    ) -> Result<(Vec<LeadHand>, MutexGuard<'_, DeliveryState>), DeliveryError> {
        let Some(run) = run else {
            return Ok((Vec::new(), self.lock_state()));
        };
        let rank = self.lock_state().hand_rank(run.state, run_id, handing);
        // The helper's driver holds each steer until that helper's own tool hook runs.
        if rank.is_none() && !matches!(handing.hands_at, HandMoment::AtToolBoundary) {
            return Ok((Vec::new(), self.lock_state()));
        }
        let (lead_waiting, state) = self.lead_waiting_under_lock(run_id).await?;
        let rank = if lead_waiting.iter().any(|item| !item.goes_to_lead()) {
            state.hand_rank(
                run.state,
                run_id,
                MessageHanding {
                    hands_at: HandMoment::AtOnce,
                    ..handing
                },
            )
        } else {
            rank
        };
        let Some(rank) = rank else {
            return Ok((Vec::new(), state));
        };
        let hands = match rank {
            SteerRank::AfterTurn => after_turn_hands(lead_waiting, &state),
            SteerRank::Priority | SteerRank::NextStep => {
                now_and_reviews_behind_turn(lead_waiting, rank, handing, HandMoment::AtOnce, &state)
            }
        };
        Ok((hands, state))
    }

    // The lead items waiting for `run_id`, in the queue's order, beside the state locked to hand
    // them. A hand forgotten between the read and the lock may have settled an item the read saw
    // waiting, which a hand would then send again, so the read goes again.
    async fn lead_waiting_under_lock(
        &self,
        run_id: RunId,
    ) -> Result<(Vec<QueueItemRecord>, MutexGuard<'_, DeliveryState>), DeliveryError> {
        loop {
            let forgotten = self.lock_state().forgotten_hands();
            let lead_waiting = self.lead_waiting(self.read_waiting(run_id).await?, false);
            let state = self.lock_state();
            if state.forgotten_hands() == forgotten {
                return Ok((lead_waiting, state));
            }
        }
    }

    // Joins the chain with the hands of `waiting` not yet handed: a message sent now first, marked
    // priority, then the rest at their own rank; a review sent now keeps its own rank, since a
    // review goes only for after the turn.
    fn push_waiting_hands(
        &self,
        state: &mut DeliveryState,
        session_id: SessionId,
        run_id: RunId,
        driver: &Arc<dyn ProviderDriver>,
        waiting: Vec<LeadHand>,
        process: Option<ProviderProcessIdentity>,
    ) {
        let handing = driver.message_handing();
        let (mut sent_now, rest): (Vec<_>, Vec<_>) = state
            .unhanded_of(waiting, false)
            .into_iter()
            .partition(|hand| {
                !state.interrupt_holds.contains_key(&run_id)
                    && hand.item.sent_now_id.is_some()
                    && matches!(hand.payload.item, RunOpeningItem::Message { .. })
            });
        for hand in &mut sent_now {
            hand.payload.rank = SteerRank::Priority;
        }
        for items in [sent_now, rest] {
            if items.is_empty() {
                continue;
            }
            let first = state.mark_handed(&items, run_id, HandRoute::Driver(handing), process);
            let job = ChainJob::Hand {
                first,
                run_id,
                driver: Arc::clone(driver),
                items,
                behind_hold: None,
            };
            self.push_job(state, session_id, job);
        }
    }

    // Per-run reads already select the recipient. Exclude its opening while it starts.
    fn lead_waiting(
        &self,
        waiting: Vec<QueueItemRecord>,
        keeps_openings: bool,
    ) -> Vec<QueueItemRecord> {
        waiting
            .into_iter()
            .filter(|item| keeps_openings || !self.is_opening(item))
            .collect()
    }

    // The provider already took this message. A failed admission retries only the write.
    async fn record_admission(
        &self,
        item: &QueueItemRecord,
        run_id: RunId,
    ) -> Result<(), DeliveryError> {
        self.lock_state().report(item.id, HandReply::Taken(run_id));
        self.shared
            .deps
            .recorder
            .record_outcome(
                item,
                QueueItemOutcome::Admitted { run_id },
                &WireInstant::now(),
            )
            .await?;
        self.forget_hand(item.id);
        Ok(())
    }

    // Records how `item` ends, its delivery failed: `outcome`, not delivered or handed back.
    async fn record_failed(
        &self,
        item: &QueueItemRecord,
        outcome: QueueItemOutcome,
    ) -> Result<(), DeliveryError> {
        self.shared
            .deps
            .recorder
            .record_outcome(item, outcome, &WireInstant::now())
            .await?;
        Ok(())
    }
}

/// Whether `item` is a lead message: one the lead's queue holds, no helper's box, carrying a
/// person's message rather than a review or a plan message.
pub(crate) fn is_lead_message(item: &QueueItemRecord) -> bool {
    item.child_handle.is_none() && item.body.as_message().is_some()
}

/// A queued steer cannot release a paused call. A turn still taking input
/// or waiting for approval can accept the person's steer.
pub(crate) fn accepts_steer(state: RunState) -> bool {
    matches!(
        state,
        RunState::Running | RunState::WaitingForApproval | RunState::WaitingForInput
    )
}

/// Only a row ahead of any hand-off seed can move to the front.
pub(crate) fn movable_first(
    waiting: &[QueueItemRecord],
    first_id: QueueItemId,
) -> Option<&QueueItemRecord> {
    waiting
        .iter()
        .take_while(|item| !item.body.is_hand_off_seed())
        .find(|item| item.id == first_id)
}

/// Move the selected row ahead of the rest, preserving their order and any seed.
pub(crate) fn reordered_of(
    waiting: &[QueueItemRecord],
    deliver_first: Option<QueueItemId>,
) -> Option<Vec<QueueItemRecord>> {
    let first_id = deliver_first?;
    let first = movable_first(waiting, first_id)?;
    let mut ordered = vec![first.clone()];
    ordered.extend(waiting.iter().filter(|item| item.id != first_id).cloned());
    Some(ordered)
}

// The steer that hands the message `item_id` carrying `payload` to `run_id`, at the run version
// `run_version` the queue read.
fn steer_of(
    item_id: QueueItemId,
    payload: SteerPayload,
    run_id: RunId,
    run_version: i64,
) -> ApplyInterventionParams {
    ApplyInterventionParams::Steer {
        target_run_id: run_id,
        expected_run_version: safe_run_version(run_version),
        client_idempotency_key: item_id,
        payload,
    }
}

#[cfg(test)]
mod tests;
