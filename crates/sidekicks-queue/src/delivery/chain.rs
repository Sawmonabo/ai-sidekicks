//! Each session's chain: the jobs that hand, withdraw and settle its messages, pushed in call order
//! under the delivery's mutex and run one at a time by one drain task, which lives only while the
//! chain holds a job. A job's failure is logged, since no caller waits for it, and the drain goes
//! on.

use std::collections::VecDeque;
use std::collections::hash_map::Entry;
use std::error::Error;
use std::sync::Arc;

use futures::future::join_all;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::queue::{
    QueueItemDeliveryFailureCause, QueueItemId, QueueItemNotDeliveredReason,
};
use sidekicks_contracts::run::state::RunState;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_provider::driver::contract::ProviderDriver;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::ports::{
    MessageGivenBackListener, MessageRefusedListener, MessageTakenListener,
};
use sidekicks_provider::driver::run_control::RunToolBoundary;
use sidekicks_session::queue_store::{
    QueueItemBody, QueueItemOutcome, QueueItemRecord, RecordedQueueItemState,
};
use tokio::sync::{oneshot, watch};
use tracing::Instrument as _;

use crate::delivery::run_end::failed_delivery_outcome;
use crate::delivery::state::{DeliveryState, HandRoute, LeadHoldId};
use crate::delivery::withdraw::{LateWithdraw, WithdrawJob};
use crate::delivery::{DeliveryError, LeadHand, QueueDelivery, steer_of};

/// One session's jobs in push order, and the run a `Hand` or `ToolBoundary` job is inside its
/// driver call for.
pub(super) struct SessionChain {
    jobs: VecDeque<ChainJob>,
    in_flight: watch::Sender<Option<RunId>>,
}

/// A job on a session's chain.
pub(super) enum ChainJob {
    /// Steers each message, in order, into a run whose provider takes them at once, or, for its
    /// next turn, during its turn.
    Hand {
        /// The run.
        run_id: RunId,
        /// The run's driver, resolved at the hand.
        driver: Arc<dyn ProviderDriver>,
        /// The messages, marked handed, each at the rank the provider reads it.
        items: Vec<LeadHand>,
        /// The compaction's own hold on the session's lead the items go behind, which alone lets
        /// the hand through; `None` for a hand any hold stops.
        behind_hold: Option<LeadHoldId>,
    },
    /// Steers every message at once, in order, at a tool boundary of the run's turn.
    ToolBoundary {
        /// The run.
        run_id: RunId,
        /// The run's driver, resolved at the boundary.
        driver: Arc<dyn ProviderDriver>,
        /// The messages, marked handed.
        items: Vec<LeadHand>,
    },
    /// Takes messages back from their provider ahead of a change to them.
    Withdraw(WithdrawJob),
    /// Settles a message the provider recorded as taken by `run_id`.
    MessageTaken {
        /// The message.
        item_id: QueueItemId,
        /// The run whose turn took it.
        run_id: RunId,
    },
    /// Settles a handed message the provider refused after the hand.
    Refused {
        /// The message.
        item_id: QueueItemId,
        /// Why it was not delivered.
        reason: QueueItemNotDeliveredReason,
    },
    /// Gives back a handed message the provider let go unsent, so it waits again.
    GivenBack {
        /// The message.
        item_id: QueueItemId,
    },
    /// Settles a withdraw the provider answered past the deadline; boxed, since the message it
    /// carries outweighs every other job.
    LateWithdraw(Box<LateWithdraw>),
    /// Gives a caller its turn between the jobs: `go` says it is its turn, and the drain waits
    /// until `done` closes.
    Gate {
        /// Sent when the caller's turn comes.
        go: oneshot::Sender<()>,
        /// Closes when the caller's turn is over.
        done: oneshot::Receiver<()>,
    },
}

impl QueueDelivery {
    /// Pushes `job` onto the chain of `session_id` in `state`, the caller's own hold on the
    /// delivery's mutex, and starts the chain's drain when it had none.
    pub(super) fn push_job(&self, state: &mut DeliveryState, session_id: SessionId, job: ChainJob) {
        match state.chains.entry(session_id) {
            Entry::Occupied(mut chain) => chain.get_mut().jobs.push_back(job),
            Entry::Vacant(vacant) => {
                vacant.insert(SessionChain {
                    jobs: VecDeque::from([job]),
                    in_flight: watch::Sender::new(None),
                });
                let delivery = self.clone();
                self.shared.tasks.spawn(
                    async move { delivery.drain(session_id).await }
                        .instrument(tracing::Span::current()),
                );
            }
        }
    }

    /// Pushes `job` onto the chain of `session_id` as [`QueueDelivery::push_job`] does, taking the
    /// delivery's mutex itself.
    pub(super) fn push(&self, session_id: SessionId, job: ChainJob) {
        let mut state = self.lock_state();
        self.push_job(&mut state, session_id, job);
    }

    // Runs the chain's jobs in order and, finding it empty, removes it in the same critical
    // section, so a job pushed after that starts a new drain.
    async fn drain(self, session_id: SessionId) {
        loop {
            let job = {
                let mut state = self.lock_state();
                let job = state
                    .chains
                    .get_mut(&session_id)
                    .and_then(|chain| chain.jobs.pop_front());
                if job.is_none() {
                    state.chains.remove(&session_id);
                }
                job
            };
            let Some(job) = job else {
                return;
            };
            self.run_job(session_id, job).await;
        }
    }

    async fn run_job(&self, session_id: SessionId, job: ChainJob) {
        match job {
            ChainJob::Hand {
                run_id,
                driver,
                items,
                behind_hold,
            } => {
                for hand in items {
                    let item_id = hand.item.id;
                    let handed = self
                        .hand(session_id, run_id, driver.as_ref(), hand, behind_hold)
                        .await;
                    log_job_failure(session_id, item_id, handed);
                }
            }
            ChainJob::ToolBoundary {
                run_id,
                driver,
                items,
            } => {
                self.steer_at_boundary(session_id, run_id, driver.as_ref(), items)
                    .await;
            }
            ChainJob::Withdraw(job) => self.withdraw_all(session_id, job).await,
            ChainJob::MessageTaken { item_id, run_id } => {
                let settled = self.settle_taken(session_id, item_id, run_id).await;
                log_job_failure(session_id, item_id, settled);
            }
            ChainJob::Refused { item_id, reason } => {
                let settled = self.settle_refused(item_id, reason).await;
                log_job_failure(session_id, item_id, settled);
            }
            ChainJob::GivenBack { item_id } => self.settle_given_back(session_id, item_id),
            ChainJob::LateWithdraw(late) => {
                let item_id = late.item.id;
                let settled = self.settle_late_withdraw(session_id, *late).await;
                log_job_failure(session_id, item_id, settled);
            }
            // A caller that left before its turn lets the chain go on at once.
            ChainJob::Gate { go, done } => {
                if go.send(()).is_ok() {
                    done.await.unwrap_or(());
                }
            }
        }
    }

    // Steers the item `hand` carries into `run_id`, unless an interrupt now holds the run and stops
    // the hand, its choice then deciding the item, or a hold the session's lead other than
    // `behind_hold`, the item then waiting for its release; either way it waits unhanded. The run
    // is marked in flight for the driver call, which either hold waits out. A hand behind a
    // compaction the driver refuses waits unhanded too.
    async fn hand(
        &self,
        session_id: SessionId,
        run_id: RunId,
        driver: &dyn ProviderDriver,
        hand: LeadHand,
        behind_hold: Option<LeadHoldId>,
    ) -> Result<(), DeliveryError> {
        let LeadHand { item, payload } = hand;
        let run = match self.read_run(run_id).await {
            Ok(Some(run)) => run,
            // A run gone with its session takes nothing.
            Ok(None) => {
                self.forget_hand(item.id);
                return Ok(());
            }
            Err(error) => {
                self.forget_hand(item.id);
                return Err(error);
            }
        };
        {
            let mut state = self.lock_state();
            if state.is_hand_stopped_by_interrupt(run_id, payload.rank)
                || (item.goes_to_lead() && state.is_lead_held_beyond(session_id, behind_hold))
            {
                state.forget_hand(&item.id);
                return Ok(());
            }
            chain_of(&state, session_id).mark_in_flight(Some(run_id));
        }
        let steered = driver
            .apply_intervention(steer_of(item.id, payload, run_id, run.version))
            .await;
        chain_of(&self.lock_state(), session_id).mark_in_flight(None);
        match steered {
            Ok(_) => Ok(()),
            // A refusal sent nothing, and behind a compaction it may only say the compaction ended
            // first, so the item waits for its run's own start.
            Err(DriverError::Refused(_)) if behind_hold.is_some() => {
                self.forget_hand(item.id);
                Ok(())
            }
            Err(error) => {
                self.settle_failed_hand(session_id, &item, run_id, error)
                    .await
            }
        }
    }

    // Makes every steer in send order before any is awaited, then settles each that failed; one the
    // driver sent stays handed and waiting until the provider's record of it. An interrupt that now
    // holds the run and stops a hand decides its item instead, which waits unhanded for its choice,
    // since the provider drops a steer when its turn is aborted; an undo or a compaction that now
    // holds the session's lead leaves them unhanded for its release. The run is marked in flight
    // for the driver calls, which either hold waits out.
    async fn steer_at_boundary(
        &self,
        session_id: SessionId,
        run_id: RunId,
        driver: &dyn ProviderDriver,
        hands: Vec<LeadHand>,
    ) {
        let run = match self.read_run(run_id).await {
            Ok(Some(run)) => run,
            // Nothing was sent, so the messages wait for the run's next hand.
            read => {
                for hand in &hands {
                    self.forget_hand(hand.item.id);
                }
                if let Err(error) = read {
                    tracing::error!(
                        session_id = %session_id,
                        run_id = %run_id,
                        error = &error as &(dyn Error + 'static),
                        "the messages held for a tool boundary could not be handed"
                    );
                }
                return;
            }
        };
        let (items, payloads): (Vec<_>, Vec<_>) = {
            let mut state = self.lock_state();
            let is_lead_held = state.lead_holds.contains_key(&session_id);
            let (stopped, sent): (Vec<_>, Vec<_>) = hands.into_iter().partition(|hand| {
                (is_lead_held && hand.item.goes_to_lead())
                    || state.is_hand_stopped_by_interrupt(run_id, hand.payload.rank)
            });
            for hand in &stopped {
                state.forget_hand(&hand.item.id);
            }
            if sent.is_empty() {
                return;
            }
            chain_of(&state, session_id).mark_in_flight(Some(run_id));
            sent.into_iter()
                .map(|hand| (hand.item, hand.payload))
                .unzip()
        };
        let answers = join_all(items.iter().zip(payloads).map(|(item, payload)| {
            driver.apply_intervention(steer_of(item.id, payload, run_id, run.version))
        }))
        .await;
        chain_of(&self.lock_state(), session_id).mark_in_flight(None);
        for (item, answer) in items.iter().zip(answers) {
            if let Err(error) = answer {
                let settled = self
                    .settle_failed_hand(session_id, item, run_id, error)
                    .await;
                log_job_failure(session_id, item.id, settled);
            }
        }
    }

    // A hand that failed: a steer whose turn ended waits for the next turn quietly, and so does a
    // review the provider refused behind the turn, kept from the next hand, as it then opens a run
    // of its own whose start answers for it; one the provider refused as too long goes back to
    // the person, and any other failure reads not delivered, while the run has not ended. The
    // hand is forgotten once the write lands, so no hand in between sends the message again.
    async fn settle_failed_hand(
        &self,
        session_id: SessionId,
        item: &QueueItemRecord,
        run_id: RunId,
        error: DriverError,
    ) -> Result<(), DeliveryError> {
        if matches!(error, DriverError::SteerTurnEnded(_)) {
            self.forget_hand(item.id);
            return Ok(());
        }
        if matches!(error, DriverError::Refused(_))
            && matches!(item.body, QueueItemBody::Review { .. })
        {
            let mut state = self.lock_state();
            state.forget_hand(&item.id);
            state.next_turn_runs.insert(item.id, run_id);
            return Ok(());
        }
        tracing::warn!(
            session_id = %session_id,
            queue_item_id = %item.id,
            run_id = %run_id,
            error = &error as &(dyn Error + 'static),
            "a queued message could not be handed to its run"
        );
        let outcome =
            failed_delivery_outcome(item, &error, QueueItemDeliveryFailureCause::HandFailed);
        let recorded = self.record_failed_while_live(item, run_id, outcome).await;
        self.forget_hand(item.id);
        recorded
    }

    async fn record_failed_while_live(
        &self,
        item: &QueueItemRecord,
        run_id: RunId,
        outcome: QueueItemOutcome,
    ) -> Result<(), DeliveryError> {
        match self.read_run(run_id).await? {
            Some(run) if !run.state.is_terminal() => self.record_failed(item, outcome).await,
            Some(_) | None => Ok(()),
        }
    }

    // A handed message the provider refused: still waiting, it reads not delivered for `reason`;
    // the hand goes once the write lands or fails, so no hand in between sends it again.
    async fn settle_refused(
        &self,
        item_id: QueueItemId,
        reason: QueueItemNotDeliveredReason,
    ) -> Result<(), DeliveryError> {
        if self.lock_state().hand_of(&item_id).is_none() {
            return Ok(());
        }
        let recorded = match self.read_item(item_id).await? {
            Some(item) if item.state == RecordedQueueItemState::Queued => self
                .shared
                .deps
                .recorder
                .record_outcome(
                    &item,
                    QueueItemOutcome::NotDelivered { reason },
                    &WireInstant::now(),
                )
                .await
                .map_err(DeliveryError::from),
            Some(_) | None => Ok(()),
        };
        self.forget_hand(item_id);
        recorded
    }

    // A handed message the provider let go unsent: its hand goes, so it waits again, and its run
    // is handed its waiting messages again from a task of its own under the session lock, which a
    // job on the chain never takes. That hand serves a provider that takes messages at once; one
    // that takes them at a tool boundary, or a run that takes no message now, a pausing one among
    // them, is handed nothing, so the message waits for the run's next boundary or its continue.
    fn settle_given_back(&self, session_id: SessionId, item_id: QueueItemId) {
        let Some(run_id) = self
            .lock_state()
            .hand_of(&item_id)
            .map(|handed| handed.run_id)
        else {
            return;
        };
        self.give_back(&[item_id]);
        let delivery = self.clone();
        self.shared.tasks.spawn(
            async move {
                let hold = delivery
                    .shared
                    .deps
                    .session_lock
                    .hold_session(session_id)
                    .await;
                if let Err(error) = delivery.hand_waiting(&hold, run_id).await {
                    tracing::error!(
                        session_id = %session_id,
                        run_id = %run_id,
                        error = &error as &(dyn Error + 'static),
                        "the messages waiting after a give-back could not be handed"
                    );
                }
            }
            .instrument(tracing::Span::current()),
        );
    }

    // A message the provider recorded as taken by `run_id`. One the driver handed is admitted
    // while it waits, else, reading not delivered, admitted late; its interrupted run is then
    // continued, as the provider keeps no turn for it. One a resume kept is admitted, its resume
    // having delivered it after all. One not handed that reads not delivered in this session is
    // admitted late.
    async fn settle_taken(
        &self,
        session_id: SessionId,
        item_id: QueueItemId,
        run_id: RunId,
    ) -> Result<(), DeliveryError> {
        let item = self.read_item(item_id).await?;
        let handed = self.lock_state().hand_of(&item_id).copied();
        match handed {
            Some(handed) => match handed.route {
                HandRoute::Driver(_) => {
                    match item {
                        Some(item) if item.state == RecordedQueueItemState::Queued => {
                            self.record_admission(&item, run_id).await?;
                        }
                        Some(_) | None => {
                            self.forget_hand(item_id);
                            self.admit_undelivered(item_id, run_id).await?;
                        }
                    }
                    self.continue_if_interrupted(session_id, handed.run_id)
                        .await
                }
                HandRoute::Continue { is_kept: true, .. }
                | HandRoute::Continue {
                    waits_for_hook: true,
                    ..
                } => match item {
                    Some(item) if item.state == RecordedQueueItemState::Queued => {
                        self.record_admission(&item, run_id).await
                    }
                    Some(_) | None => {
                        self.forget_hand(item_id);
                        Ok(())
                    }
                },
                HandRoute::Continue { is_kept: false, .. } => Ok(()),
            },
            None => match item {
                Some(item) if item.session_id == session_id => {
                    self.admit_undelivered(item_id, run_id).await
                }
                Some(_) | None => Ok(()),
            },
        }
    }

    /// Continues the interrupted run `run_id`, the provider keeping no message for it. Fails when
    /// the run's read fails.
    pub(super) async fn continue_if_interrupted(
        &self,
        session_id: SessionId,
        run_id: RunId,
    ) -> Result<(), DeliveryError> {
        let run = self.read_run(run_id).await?;
        if run.is_some_and(|run| run.state == RunState::Interrupted) {
            self.shared
                .deps
                .continuation
                .continue_interrupted_run(session_id, run_id);
        }
        Ok(())
    }

    /// Admits a message that reads not delivered into `run_id`, unless something moved it
    /// meanwhile. One a retry superseded, before or during the write, stays so: the agent then has
    /// it twice, which is logged. One canceled, a plan message withdrawn once what it carried out
    /// ended, stays so too: the agent runs it all the same, which is logged with its plan. Fails
    /// when a read or the admission's write fails.
    pub(super) async fn admit_undelivered(
        &self,
        item_id: QueueItemId,
        run_id: RunId,
    ) -> Result<(), DeliveryError> {
        let left = match self.read_item(item_id).await? {
            Some(item) if matches!(item.state, RecordedQueueItemState::NotDelivered { .. }) => {
                let admitted = self
                    .shared
                    .deps
                    .recorder
                    .record_late_admission(&item, run_id, &WireInstant::now())
                    .await;
                let Err(error) = admitted else {
                    return Ok(());
                };
                if !error.is_refused() {
                    return Err(error.into());
                }
                match self.read_item(item_id).await? {
                    Some(item)
                        if matches!(
                            item.state,
                            RecordedQueueItemState::Superseded | RecordedQueueItemState::Canceled
                        ) =>
                    {
                        item
                    }
                    Some(_) | None => return Err(error.into()),
                }
            }
            Some(item) => item,
            None => return Ok(()),
        };
        match (&left.state, &left.body) {
            (RecordedQueueItemState::Superseded, _) => {
                tracing::warn!(
                    queue_item_id = %item_id,
                    run_id = %run_id,
                    "the agent took a message a retry sent again, so it has it twice"
                );
            }
            (RecordedQueueItemState::Canceled, QueueItemBody::PlanMessage { plan_message, .. }) => {
                tracing::warn!(
                    session_id = %left.session_id,
                    queue_item_id = %item_id,
                    run_id = %run_id,
                    plan_id = %plan_message.plan_id,
                    kind = ?plan_message.kind,
                    "the agent took a plan message withdrawn after it read not delivered, so it \
                     runs the plan in a session whose hand-off ended"
                );
            }
            (
                RecordedQueueItemState::Queued
                | RecordedQueueItemState::Admitted
                | RecordedQueueItemState::Canceled
                | RecordedQueueItemState::NotDelivered { .. }
                | RecordedQueueItemState::HandedBack { .. },
                _,
            ) => {}
        }
        Ok(())
    }
}

impl SessionChain {
    /// Follows the run a `Hand` or `ToolBoundary` job is inside its driver call for; the follow
    /// closes once the chain ends, when nothing is in flight.
    pub(super) fn follow_in_flight(&self) -> watch::Receiver<Option<RunId>> {
        self.in_flight.subscribe()
    }

    fn mark_in_flight(&self, run_id: Option<RunId>) {
        self.in_flight.send_modify(|in_flight| *in_flight = run_id);
    }
}

/// Settles a message the provider recorded as taken by `run_id`, on the session's chain:
/// `message_id` is the provider's own, and one that is no queue item id is dropped.
impl MessageTakenListener for QueueDelivery {
    fn on_tool_boundary(&self, boundary: RunToolBoundary) {
        let delivery = self.clone();
        self.shared.tasks.spawn(
            async move {
                let RunToolBoundary { session_id, run_id } = boundary;
                if let Err(error) = delivery.hand_waiting_messages(boundary).await {
                    tracing::error!(
                        %session_id,
                        %run_id,
                        error = &error as &(dyn Error + 'static),
                        "the messages waiting for a tool boundary could not be handed"
                    );
                }
            }
            .instrument(tracing::Span::current()),
        );
    }

    fn message_taken(&self, session_id: SessionId, message_id: &str, run_id: RunId) {
        let Ok(item_id) = QueueItemId::new(message_id) else {
            return;
        };
        self.push(session_id, ChainJob::MessageTaken { item_id, run_id });
    }
}

/// Settles a message the daemon handed `session_id`'s provider and the provider then refused, on
/// the session's chain: it reads not delivered for `reason` and its hand is let go, so a retry
/// sends it again. `message_id` is the provider's own; one that is no queue item id, or names a
/// message not handed, is dropped.
impl MessageRefusedListener for QueueDelivery {
    fn message_refused(
        &self,
        session_id: SessionId,
        message_id: &str,
        reason: QueueItemNotDeliveredReason,
    ) {
        let Ok(item_id) = QueueItemId::new(message_id) else {
            return;
        };
        self.push(session_id, ChainJob::Refused { item_id, reason });
    }
}

/// Gives back a message the daemon handed `session_id`'s provider and the provider then let go
/// unsent, on the session's chain: its hand is forgotten, so it waits again, and its run is handed
/// its waiting messages again, which a provider that takes messages at once takes now; one that
/// takes them at a tool boundary has the message wait for its run's next boundary or its continue.
/// `message_id` is the provider's own; one that is no queue item id, or names a message not
/// handed, is dropped.
impl MessageGivenBackListener for QueueDelivery {
    fn message_given_back(&self, session_id: SessionId, message_id: &str) {
        let Ok(item_id) = QueueItemId::new(message_id) else {
            return;
        };
        self.push(session_id, ChainJob::GivenBack { item_id });
    }
}

// The chain of `session_id`, which lives while its drain runs a job.
fn chain_of(state: &DeliveryState, session_id: SessionId) -> &SessionChain {
    state
        .chains
        .get(&session_id)
        .expect("a session's chain lives while its drain runs a job")
}

// Logs a job's failure on `item_id`: no caller waits for a drained job.
fn log_job_failure(
    session_id: SessionId,
    item_id: QueueItemId,
    settled: Result<(), DeliveryError>,
) {
    if let Err(error) = settled {
        tracing::error!(
            session_id = %session_id,
            queue_item_id = %item_id,
            error = &error as &(dyn Error + 'static),
            "settling a queued message failed"
        );
    }
}
