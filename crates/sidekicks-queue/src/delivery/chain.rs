//! Each session's chain: the jobs that hand, withdraw and settle its messages, pushed in call order
//! under the delivery's mutex and run one at a time by one drain task, which lives only while the
//! chain holds a job. A job's failure is logged, since no caller waits for it, and the drain goes
//! on.

use std::collections::hash_map::Entry;
use std::collections::{HashSet, VecDeque};
use std::error::Error;
use std::sync::Arc;

use futures::future::join_all;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::queue::{QueueItemDeliveryFailureCause, QueueItemId};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_provider::driver::contract::ProviderDriver;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::run_control::SteerRank;
use sidekicks_session::queue_store::{
    QueueItemBody, QueueItemOutcome, QueueItemRecord, RecordedQueueItemState,
};
use sidekicks_session::run::agent::RunAgentReader;
use sidekicks_session::run::read::RunStateReader;
use sidekicks_store::database::connection::read_pool::ReadLength;
use tokio::sync::{oneshot, watch};
use tracing::Instrument as _;

use crate::delivery::bridge::requires_recipient;
use crate::delivery::run_end::{failed_delivery, failed_delivery_outcome};
use crate::delivery::state::{
    DeliveryState, HandReply, HandRoute, LeadHoldId, PendingChecks, PendingReceipt,
};
use crate::delivery::withdraw::{LateWithdraw, WithdrawJob};
use crate::delivery::{DeliveryError, LeadHand, QueueDelivery, steer_of};
use crate::read;

/// One session's jobs in push order, and the run a `Hand` or `ToolBoundary` job is inside its
/// driver call for.
pub(super) struct SessionChain {
    jobs: VecDeque<ChainJob>,
    // A callback for the same hand and transfer cannot change its first result.
    pending: HashSet<(QueueItemId, Option<u64>, Option<RunId>)>,
    in_flight: watch::Sender<Option<RunId>>,
}

/// A job on a session's chain.
pub(super) enum ChainJob {
    /// Steers each message, in order, into a run whose provider takes them at once, or, for its
    /// next turn, during its turn.
    Hand {
        /// The first hand number of the consecutive batch.
        first: u64,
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
        /// The first hand number of the consecutive batch.
        first: u64,
        /// The run.
        run_id: RunId,
        /// The run's driver, resolved at the boundary.
        driver: Arc<dyn ProviderDriver>,
        /// The messages, marked handed.
        items: Vec<LeadHand>,
    },
    /// Takes messages back from their provider ahead of a change to them.
    Withdraw(WithdrawJob),
    /// A callback belongs only to the hand present when the provider reported it.
    Reply {
        /// The message.
        item_id: QueueItemId,
        /// The original hand, or none for a possible late admission.
        expected: Option<u64>,
        /// What the provider reported.
        reply: HandReply,
        /// An echo must match the physical write even after the hand has gone.
        provider_id: Option<QueueItemId>,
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
        let chain = match state.chains.entry(session_id) {
            Entry::Occupied(chain) => chain.into_mut(),
            Entry::Vacant(vacant) => {
                let delivery = self.clone();
                self.shared.tasks.spawn(
                    async move { delivery.drain(session_id).await }
                        .instrument(tracing::Span::current()),
                );
                vacant.insert(SessionChain {
                    jobs: VecDeque::new(),
                    pending: HashSet::new(),
                    in_flight: watch::Sender::new(None),
                })
            }
        };
        if let Some(key) = job.reply_key()
            && !chain.pending.insert(key)
        {
            return;
        }
        chain.jobs.push_back(job);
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
                let job = state.chains.get_mut(&session_id).and_then(|chain| {
                    let job = chain.jobs.pop_front()?;
                    if let Some(key) = job.reply_key() {
                        chain.pending.remove(&key);
                    }
                    Some(job)
                });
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
                first,
                run_id,
                driver,
                items,
                behind_hold,
            } => {
                for (number, hand) in (first..).zip(items) {
                    let item_id = hand.item.id;
                    let handed = self
                        .hand(
                            session_id,
                            run_id,
                            driver.as_ref(),
                            hand,
                            number,
                            behind_hold,
                        )
                        .await;
                    log_job_failure(session_id, item_id, handed);
                }
            }
            ChainJob::ToolBoundary {
                first,
                run_id,
                driver,
                items,
            } => {
                self.steer_at_boundary(session_id, run_id, driver.as_ref(), items, first)
                    .await;
            }
            ChainJob::Withdraw(job) => self.withdraw_all(session_id, job).await,
            ChainJob::Reply {
                item_id,
                expected,
                reply,
                provider_id,
            } => {
                let settled = self
                    .settle_reply(session_id, item_id, reply, expected, provider_id)
                    .await;
                log_job_failure(session_id, item_id, settled);
            }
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

    // A message can spend time behind another provider call after the queue
    // chose it. Never issue it while the accountant holds the session.
    async fn spend_allows_hand(&self, session_id: SessionId) -> bool {
        match self
            .shared
            .deps
            .continuation
            .spend_allows_hand(session_id)
            .await
        {
            Ok(allowed) => allowed,
            Err(error) => {
                tracing::error!(
                    %session_id,
                    error = &error as &(dyn Error + 'static),
                    "the spend hold could not be read before handing waiting messages"
                );
                false
            }
        }
    }

    // Recheck interrupts and holds before dispatch. A refusal behind a
    // compaction leaves the item waiting for its own start.
    async fn hand(
        &self,
        session_id: SessionId,
        run_id: RunId,
        driver: &dyn ProviderDriver,
        hand: LeadHand,
        number: u64,
        behind_hold: Option<LeadHoldId>,
    ) -> Result<(), DeliveryError> {
        let LeadHand { item, mut payload } = hand;
        let run = match self.read_run(run_id).await {
            Ok(Some(run)) => run,
            // A run gone with its session takes nothing.
            Ok(None) => {
                self.lock_state().drop_unsent(item.id, number);
                return Ok(());
            }
            Err(error) => {
                self.lock_state().drop_unsent(item.id, number);
                return Err(error);
            }
        };
        let allowed = run.session_id == session_id && self.spend_allows_hand(session_id).await;
        {
            let mut state = self.lock_state();
            // A normal interrupt may have arrived after these jobs joined the chain.
            // Keep the original order when the provider now takes them for after the turn.
            if state.interrupt_holds.contains_key(&run_id)
                && state.hand_rank(run.state, run_id, driver.message_handing())
                    == Some(SteerRank::AfterTurn)
            {
                payload.rank = SteerRank::AfterTurn;
            }
            if !allowed
                || state.holds_followers(run_id)
                || (behind_hold.is_none() && !state.accepts_hand(run_id, run.state, &item))
                || state.is_hand_stopped_by_interrupt(run_id, payload.rank)
                || (item.goes_to_lead() && state.is_lead_held_beyond(session_id, behind_hold))
            {
                let recheck = state.release_blocked_hand(&item, number, run.state, allowed);
                drop(state);
                if recheck {
                    self.hand_followers(session_id, run_id);
                }
                return Ok(());
            }
            if !state.dispatch_hand(item.id, number) {
                return Ok(());
            }
            chain_of(&state, session_id).mark_in_flight(Some(run_id));
        }
        if requires_recipient(&item)
            && let Err(error) = self
                .bridge_recipient(session_id, run_id)
                .await
                .check_item(&item, driver)
                .await
        {
            chain_of(&self.lock_state(), session_id).mark_in_flight(None);
            return self
                .settle_failed_hand(session_id, &item, run_id, number, error)
                .await;
        }
        let steered = driver
            .apply_intervention(steer_of(item.id, payload, run_id, run.version))
            .await;
        chain_of(&self.lock_state(), session_id).mark_in_flight(None);
        match steered {
            Ok(_) => {
                self.hold_routed_input(item.id, number);
                Ok(())
            }
            // A refusal sent nothing, and behind a compaction it may only say the compaction ended
            // first, so the item waits for its run's own start.
            Err(DriverError::Refused(_)) if behind_hold.is_some() => {
                self.forget_hand(item.id);
                Ok(())
            }
            Err(error) => {
                self.settle_failed_hand(session_id, &item, run_id, number, error)
                    .await
            }
        }
    }

    // Issue boundary steers in order before awaiting any. Interrupts and
    // lead holds release unsent items for the choice or the next hand.
    async fn steer_at_boundary(
        &self,
        session_id: SessionId,
        run_id: RunId,
        driver: &dyn ProviderDriver,
        hands: Vec<LeadHand>,
        first: u64,
    ) {
        let run = match self.read_run(run_id).await {
            Ok(Some(run)) => run,
            // Nothing was sent, so the messages wait for the run's next hand.
            read => {
                for (number, hand) in (first..).zip(&hands) {
                    self.lock_state().drop_unsent(hand.item.id, number);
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
        let allowed = run.session_id == session_id && self.spend_allows_hand(session_id).await;
        let (items, payloads): (Vec<_>, Vec<_>) = {
            let mut state = self.lock_state();
            let is_lead_held = state.lead_holds.contains_key(&session_id);
            let mut sent = Vec::new();
            let mut recheck = false;
            for (number, hand) in (first..).zip(hands) {
                if !allowed
                    || state.holds_followers(run_id)
                    || (is_lead_held && hand.item.goes_to_lead())
                    || !state.accepts_hand(run_id, run.state, &hand.item)
                    || state.is_hand_stopped_by_interrupt(run_id, hand.payload.rank)
                {
                    recheck |= state.release_blocked_hand(&hand.item, number, run.state, allowed);
                } else if state.dispatch_hand(hand.item.id, number) {
                    sent.push((number, hand));
                }
            }
            if !sent.is_empty() {
                chain_of(&state, session_id).mark_in_flight(Some(run_id));
            }
            drop(state);
            if recheck {
                self.hand_followers(session_id, run_id);
            }
            if sent.is_empty() {
                return;
            }
            sent.into_iter()
                .map(|(number, hand)| ((number, hand.item), hand.payload))
                .unzip()
        };
        let recipient = if items.iter().any(|(_, item)| requires_recipient(item)) {
            Some(self.bridge_recipient(session_id, run_id).await)
        } else {
            None
        };
        let mut steers: Vec<futures::future::BoxFuture<'_, _>> = Vec::with_capacity(items.len());
        for ((_, item), payload) in items.iter().zip(payloads) {
            if let Some(recipient) = &recipient
                && let Err(error) = recipient.check_item(item, driver).await
            {
                steers.push(Box::pin(std::future::ready(Err(error))));
            } else {
                let steer = steer_of(item.id, payload, run_id, run.version);
                steers.push(driver.apply_intervention(steer));
            }
        }
        let answers = join_all(steers).await;
        chain_of(&self.lock_state(), session_id).mark_in_flight(None);
        for ((number, item), answer) in items.iter().zip(answers) {
            if let Err(error) = answer {
                let settled = self
                    .settle_failed_hand(session_id, item, run_id, *number, error)
                    .await;
                log_job_failure(session_id, item.id, settled);
            } else {
                // The turn accepted routing. A hook can still refuse the input.
                self.hold_routed_input(item.id, *number);
            }
        }
    }

    // A routing acknowledgement can precede the provider's prompt hook.
    // An explicit refusal or echo already on the chain wins as usual.
    fn hold_routed_input(&self, item: QueueItemId, number: u64) {
        let mut state = self.lock_state();
        if state.hand_of(&item).is_some_and(|hand| {
            hand.hand_number == number
                && hand.provider_id == Some(item)
                && matches!(hand.route, HandRoute::Driver(handing) if !handing.kept_by_process)
        }) {
            state.keep_unanswered(item, false);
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
        number: u64,
        error: DriverError,
    ) -> Result<(), DeliveryError> {
        {
            let mut state = self.lock_state();
            if state
                .hand_of(&item.id)
                .is_none_or(|hand| hand.hand_number != number)
            {
                return Ok(());
            }
            // A turn that cannot take the build instruction will not change mode at its next
            // tool boundary. Keep the same queued item for the next run, like a refused review.
            if matches!(
                (&error, &item.body),
                (
                    DriverError::SteerTurnEnded(_),
                    QueueItemBody::PlanMessage { .. }
                ) | (DriverError::Refused(_), QueueItemBody::Review { .. })
            ) {
                state.forget_hand(&item.id);
                state.next_turn_runs.insert(item.id, run_id);
                return Ok(());
            }
        }
        if matches!(error, DriverError::SteerTurnEnded(_)) {
            self.forget_hand(item.id);
            return Ok(());
        }
        tracing::warn!(
            session_id = %session_id,
            queue_item_id = %item.id,
            run_id = %run_id,
            error = &error as &(dyn Error + 'static),
            "a queued message could not be handed to its run"
        );
        if matches!(error, DriverError::Unanswered(_)) {
            // The provider may still take it. Leave its hand for the late receipt
            // or the final provider record, including when this turn has ended.
            self.lock_state()
                .keep_unanswered(item.id, item.sent_now_id.is_some());
            return Ok(());
        }
        let outcome =
            failed_delivery_outcome(item, &error, QueueItemDeliveryFailureCause::HandFailed);
        if !matches!(outcome, QueueItemOutcome::HandedBack { .. })
            && !matches!(error, DriverError::Refused(_))
        {
            match self.read_run(run_id).await {
                Ok(run) if run.as_ref().is_none_or(|run| run.state.is_terminal()) => {
                    self.forget_hand(item.id);
                    return Ok(());
                }
                Ok(_) => {}
                Err(error) => {
                    self.lock_state()
                        .report(item.id, HandReply::Refused(outcome));
                    self.shared
                        .deps
                        .continuation
                        .continue_interrupted_run(session_id, run_id);
                    return Err(error);
                }
            }
        }
        self.settle_reply(
            session_id,
            item.id,
            HandReply::Refused(outcome),
            Some(number),
            None,
        )
        .await
    }

    /// Settle replies on the session chain in provider order. A transient
    /// owner read or admission failure keeps this exact hand for retry.
    pub(super) async fn settle_reply(
        &self,
        session_id: SessionId,
        item_id: QueueItemId,
        reply: HandReply,
        expected_hand: Option<u64>,
        provider_id: Option<QueueItemId>,
    ) -> Result<(), DeliveryError> {
        let original = {
            let mut state = self.lock_state();
            if let Some(hand) = state.hand_of(&item_id) {
                if hand.session_id != session_id || expected_hand != Some(hand.hand_number) {
                    return Ok(());
                }
                let original = hand.run_id;
                if hand.is_confirmed() {
                    let (HandReply::Taken(run), Some(provider_id)) = (reply, provider_id) else {
                        return Ok(());
                    };
                    if !state.confirm_opening_echo(item_id, run, provider_id) {
                        return Ok(());
                    }
                } else {
                    state.report(item_id, reply);
                }
                Some(original)
            } else if let HandReply::Taken(run_id) = reply {
                state
                    .late
                    .entry((session_id, item_id))
                    .or_default()
                    .queue((run_id, provider_id));
                None
            } else {
                return Ok(());
            }
        };
        let Some(original) = original else {
            return self.record_late(session_id, item_id).await;
        };
        let result = self.record_reply(session_id, item_id).await;
        if !matches!(result, Ok(false)) {
            self.shared
                .deps
                .continuation
                .continue_interrupted_run(session_id, original);
        }
        result.map(drop)
    }

    /// A late receipt can arrive after the provider's hand has gone. Retry any
    /// failed read or admission at the next queue hold, still on this session's chain.
    pub(crate) async fn retry_late(&self, session_id: SessionId) {
        let items: Vec<_> = self
            .lock_state()
            .late
            .keys()
            .filter_map(|&(session, item)| (session == session_id).then_some(item))
            .collect();
        if !items.is_empty() {
            self.run_between_hands(session_id, async {
                for item in items {
                    let result = self.record_late(session_id, item).await;
                    log_job_failure(session_id, item, result);
                }
            })
            .await;
        }
    }

    // No live hand vouches for the sender. Neither the item nor the reported run
    // can enter shared lifecycle work before both are proven to belong to this session.
    async fn record_late(
        &self,
        session_id: SessionId,
        item_id: QueueItemId,
    ) -> Result<(), DeliveryError> {
        let key = (session_id, item_id);
        loop {
            let next = self
                .lock_state()
                .late
                .get(&key)
                .and_then(PendingChecks::front);
            let Some((run_id, provider_id)) = next else {
                return Ok(());
            };
            if let Some(item) = read::item::<DeliveryError>(&self.shared.deps.pool, item_id).await?
                && item.session_id == session_id
                && self
                    .matches_dispatch(session_id, item_id, provider_id)
                    .await?
                && !self.is_handed(&item_id)
                && self
                    .receipt_matches(session_id, item.target_run_id, run_id)
                    .await?
            {
                let was_failed = matches!(item.state, RecordedQueueItemState::NotDelivered { .. });
                self.admit_undelivered(item, run_id).await?;
                if was_failed {
                    self.shared
                        .deps
                        .continuation
                        .continue_interrupted_run(session_id, run_id);
                }
                self.lock_state().late.remove(&key);
                return Ok(());
            }
            let mut state = self.lock_state();
            if let Some(pending) = state.late.get_mut(&key) {
                pending.advance();
                if pending.front().is_none() {
                    state.late.remove(&key);
                }
            }
        }
    }

    // The provider can report a later turn, but a receipt from a parent
    // or sibling in the same session cannot admit this conversation's words.
    async fn receipt_matches(
        &self,
        session: SessionId,
        original: Option<RunId>,
        recipient: RunId,
    ) -> Result<bool, DeliveryError> {
        self.shared
            .deps
            .pool
            .read(ReadLength::Short, move |reader| {
                let snapshot = reader.unchecked_transaction()?;
                if RunStateReader::new(&snapshot)
                    .read_run(&recipient)?
                    .is_none_or(|run| run.session_id != session)
                {
                    return Ok(false);
                }
                match original {
                    Some(run) => Ok(RunAgentReader::new(&snapshot)
                        .same_conversation(&session, &run, &recipient)?),
                    None => Ok(true),
                }
            })
            .await
    }

    /// Retry only recorded callbacks. The first one with a valid owner wins.
    /// Rejecting all transfers leaves the original hand exactly as it was.
    pub(super) async fn record_reply(
        &self,
        session_id: SessionId,
        item_id: QueueItemId,
    ) -> Result<bool, DeliveryError> {
        let (original, reply) = loop {
            let (number, source, run_id) = {
                let state = self.lock_state();
                let Some(hand) = state.hand_of(&item_id) else {
                    return Ok(false);
                };
                if hand.session_id != session_id {
                    return Ok(false);
                }
                match &hand.receipt {
                    Some(PendingReceipt::Checking { runs, .. }) => {
                        let Some(id) = runs.front() else {
                            return Ok(false);
                        };
                        (hand.hand_number, hand.run_id, id)
                    }
                    Some(PendingReceipt::Confirmed(reply)) => break (hand.run_id, reply.clone()),
                    Some(PendingReceipt::Unanswered | PendingReceipt::HelperHook) | None => {
                        return Ok(false);
                    }
                }
            };
            let valid = self
                .receipt_matches(session_id, Some(source), run_id)
                .await?;
            self.lock_state()
                .resolve_transfer(item_id, number, run_id, valid);
        };
        match reply {
            HandReply::Taken(run_id) => self.admit_taken(item_id, run_id).await?,
            HandReply::Refused(outcome) => self.record_refusal(item_id, outcome).await?,
            HandReply::OpeningUnanswered => {
                self.record_refusal(
                    item_id,
                    failed_delivery(QueueItemDeliveryFailureCause::NotReturned, None),
                )
                .await?;
            }
            HandReply::GivenBack => {
                self.lock_state().forget_hand(&item_id);
                self.hand_followers(session_id, original);
            }
        }
        Ok(true)
    }

    /// A failed write keeps the exact refusal for a later attempt.
    async fn record_refusal(
        &self,
        item_id: QueueItemId,
        outcome: QueueItemOutcome,
    ) -> Result<(), DeliveryError> {
        match read::item::<DeliveryError>(&self.shared.deps.pool, item_id).await? {
            Some(item) if item.state == RecordedQueueItemState::Queued => {
                self.record_failed(&item, outcome).await
            }
            Some(_) | None => Ok(()),
        }?;
        self.forget_hand(item_id);
        Ok(())
    }

    /// Reread in queue order once the last hand holding a place has settled.
    pub(super) fn hand_followers(&self, session_id: SessionId, run_id: RunId) {
        if self.lock_state().holds_followers(run_id) {
            return;
        }
        let delivery = self.clone();
        self.shared.tasks.spawn(
            async move {
                let handed = async {
                    let hold = delivery
                        .shared
                        .deps
                        .session_lock
                        .hold_checked(session_id)
                        .await?;
                    delivery.hand_waiting(&hold, run_id).await?;
                    Ok::<_, crate::error::QueueError>(())
                }
                .await;
                if let Err(error) = handed {
                    tracing::error!(
                        session_id = %session_id,
                        run_id = %run_id,
                        error = &error as &(dyn Error + 'static),
                        "the messages waiting after a provider reply could not be handed"
                    );
                }
            }
            .instrument(tracing::Span::current()),
        );
    }

    /// Admits a message that reads not delivered into `run_id`, unless something moved it
    /// meanwhile. One a retry superseded, before or during the write, stays so: the agent then has
    /// it twice, which is logged. One canceled, a plan message withdrawn once what it carried out
    /// ended, stays so too: the agent runs it all the same, which is logged with its plan. Fails
    /// when a read or the admission's write fails.
    pub(super) async fn admit_undelivered(
        &self,
        item: QueueItemRecord,
        run_id: RunId,
    ) -> Result<(), DeliveryError> {
        let item_id = item.id;
        let left = match item.state {
            RecordedQueueItemState::NotDelivered { .. } => {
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
                match read::item::<DeliveryError>(&self.shared.deps.pool, item_id).await? {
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
            RecordedQueueItemState::Queued
            | RecordedQueueItemState::Admitted
            | RecordedQueueItemState::Superseded
            | RecordedQueueItemState::Canceled
            | RecordedQueueItemState::HandedBack { .. } => item,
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

impl ChainJob {
    // Direct give-back and refusal both end the same hand. A receipt can
    // name a different run, so each distinct owner must be checked in order.
    fn reply_key(&self) -> Option<(QueueItemId, Option<u64>, Option<RunId>)> {
        let Self::Reply {
            item_id,
            expected,
            reply,
            ..
        } = self
        else {
            return None;
        };
        let transfer = match reply {
            HandReply::Taken(id) => Some(*id),
            HandReply::GivenBack | HandReply::OpeningUnanswered | HandReply::Refused(_) => None,
        };
        Some((*item_id, *expected, transfer))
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
