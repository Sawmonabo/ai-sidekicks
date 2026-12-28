//! The person's compaction of a session's conversation. Asked with nothing of the lead waiting, it
//! goes to the driver at once; asked behind waiting items, or refused by the driver while a turn
//! runs, it waits on the lead's queue as an item, and runs once it is first among the lead's items
//! and no turn runs, its item's end written from the compaction's own answer. A held one the driver
//! refuses with nothing sent, for a turn in flight or while the session's process starts or ends,
//! stays waiting, first, to be asked again once that changes. Either way the session's lead
//! is held for the whole driver call, so no start, continue or hand of the lead reaches the
//! provider while it compacts, but the hand of the items behind a held compaction for a queued run
//! once its command holds the session's turn, which a provider that keeps them out of that turn
//! runs right after it; an undo's provider calls wait for the compaction's to end.

use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::error::Error;
use std::sync::{Arc, Mutex, MutexGuard, Weak};

use futures::FutureExt as _;
use futures::future::BoxFuture;
use sidekicks_contracts::method::KEYED_CALL_RESEND_WINDOW;
use sidekicks_contracts::provider::driver::compaction::{
    CompactionAnswer, CompactionNotApplied, CompactionRefusal, SessionContextCompactResponse,
};
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::queue::{
    QueueItemDeliveryFailureCause, QueueItemId, QueueItemNotDeliveredReason, QueueItemState,
};
use sidekicks_contracts::session::controls::methods::SessionContextCompactRequest;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::id::{ClientUuid, mint_uuid_v7};
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_provider::driver::capabilities::DriverCapabilityFlag;
use sidekicks_provider::driver::contract::ProviderDriver;
use sidekicks_provider::driver::contract::error::{
    is_session_process_unavailable, is_session_turn_in_flight,
};
use sidekicks_provider::driver::contract::params_and_results::{
    CompactContextParams, SessionProcessState,
};
use sidekicks_provider::driver::error_causes::RecoveryOrigin;
use sidekicks_provider::driver::session_messages::DesktopWriterRefusal;
use sidekicks_session::driver_resolution::read_session_driver;
use sidekicks_session::idle_sleep::{IdleSleepError, SessionIdleSleep};
use sidekicks_session::queue_store::{QueueItemBody, QueueItemOutcome, QueueItemRecord};
use sidekicks_session::run::stored_leg::read_lead_leg;
use sidekicks_std::cleanup_failures::CleanupFailures;
use sidekicks_std::keyed_lock::KeyHold;
use sidekicks_std::mutex_lock::lock;
use sidekicks_store::events::log_service::admission::AppendCancellation;
use tokio::sync::watch;
use tokio::time::Instant;

use super::RunQueue;
use super::receipts::{SendKey, SendRequest};
use crate::admission::compactions::{FirstCompaction, QueuedCompactions};
use crate::admission::start::WorkTarget;
use crate::delivery::run_end::failed_delivery;
use crate::delivery::{CompactionCall, LeadHoldId};
use crate::error::QueueError;
use crate::provider_session::errors::ProviderSessionError;
use crate::read;
use crate::send::{QueueSendItem, SendDestination, SendTarget};

/// Holds a session's provider process up through a compaction, waking it first where it sleeps,
/// so the idle sleep never stops it under the compaction.
pub trait HoldSessionAwake: Send + Sync {
    /// Holds `session_id`'s process up until the answer is dropped. Fails as the wake fails.
    fn hold_awake(
        &self,
        session_id: SessionId,
    ) -> BoxFuture<'_, Result<Box<dyn Send>, Arc<IdleSleepError>>>;
}

impl HoldSessionAwake for SessionIdleSleep {
    fn hold_awake(
        &self,
        session_id: SessionId,
    ) -> BoxFuture<'_, Result<Box<dyn Send>, Arc<IdleSleepError>>> {
        async move {
            let hold = self.hold(session_id).await?;
            Ok(Box::new(hold) as Box<dyn Send>)
        }
        .boxed()
    }
}

/// The compactions asked at rest, by session and key: the answer each first call is to give while
/// it runs, then the answer it gave, kept for [`KEYED_CALL_RESEND_WINDOW`], as long as a client may
/// send the call again, and dropped at the first look at the table past that or at the session's
/// close. A first call that fails keeps nothing.
#[derive(Default)]
pub(super) struct CompactionsAtRest {
    calls: Mutex<CallsByKey>,
}

// Each call's answer, by its session and key.
type CallsByKey = HashMap<(SessionId, ClientUuid), KeyedAnswer>;

// A first call's answer: to come while it runs, or given and kept since `at`.
enum KeyedAnswer {
    Coming(watch::Receiver<Option<SessionContextCompactResponse>>),
    Given {
        answer: SessionContextCompactResponse,
        at: Instant,
    },
}

// The first call under a key, which answers every call again under it.
struct FirstCall<'queue> {
    calls: &'queue CompactionsAtRest,
    key: (SessionId, ClientUuid),
    answer: watch::Sender<Option<SessionContextCompactResponse>>,
}

// A call under a key: the first one, one again while the first runs, or one again the first
// answered.
enum KeyedCall<'queue> {
    First(FirstCall<'queue>),
    Again(watch::Receiver<Option<SessionContextCompactResponse>>),
    Answered(SessionContextCompactResponse),
}

// Only the caller of a new request can withdraw it. A saved item already belongs to the queue.
enum CompactionSource<'a> {
    Manual(&'a AppendCancellation),
    Held(RunId, LeadHoldId),
}

/// One compaction's hold on a session's lead, or a refused turn's cut's, which holds it as a
/// compaction does. Released once its call's end is written; a hold dropped unreleased, its caller
/// gone, is let go on a task of the queue's own.
#[must_use = "a session held for a compaction is handed nothing until the hold is released"]
pub(super) struct CompactionHold {
    session_id: SessionId,
    hold_id: LeadHoldId,
    // The queue the drop lets the hold go through; empty once a release took the hold.
    queue: Weak<RunQueue>,
}

impl RunQueue {
    /// Compacts the session's conversation, holding its lead's starts for the whole driver call.
    /// With any lead item waiting, or the lead held by an undo or another compaction, the
    /// compaction is sent behind them as a waiting item and answered `held`; so it is when the
    /// driver refuses it, nothing sent, while a turn runs or the session's process starts or ends.
    /// Otherwise the driver's own answer is the answer. A call again under the same key answers
    /// the item the first held, or what the first call at rest answers or answered within
    /// [`KEYED_CALL_RESEND_WINDOW`]. Refuses, before the lead is held,
    /// a session the daemon does not hold, a provider no driver answers or one without compaction;
    /// refuses a process the idle sleep could not wake, and, on the held branch, as `queue_review`
    /// refuses. Cancellation withdraws this caller before enqueue or driver dispatch.
    pub async fn compact_context(
        &self,
        request: SessionContextCompactRequest,
        cancel: AppendCancellation,
    ) -> Result<SessionContextCompactResponse, QueueError> {
        let SessionContextCompactRequest {
            session_id,
            client_idempotency_key: key,
        } = request;
        let key = SendKey::new(key, SendRequest::Compaction);
        let first = loop {
            if let Some(saved) = key.read(&self.pool, session_id).await? {
                return Ok(held_of(&saved));
            }
            match self.compactions_at_rest.join(session_id, &key.id) {
                KeyedCall::First(first) => break first,
                KeyedCall::Answered(answer) => return Ok(answer),
                KeyedCall::Again(mut answer) => {
                    // A first call that failed answers nothing, and this one goes on its own.
                    if let Some(answer) = cancel
                        .prepare(answer.wait_for(Option::is_some))
                        .await
                        .ok_or(QueueError::Canceled)?
                        .ok()
                        .and_then(|answer| (*answer).clone())
                    {
                        return Ok(answer);
                    }
                }
            }
        };
        // A process already admitted can need the queue lock to release its
        // place. Recheck the receipt and the waiting items after admission.
        let mut prepared: Option<Result<WorkTarget, QueueError>> = None;
        let (hold, driver) = loop {
            let hold = self
                .session_lock
                .hold_before_commit(session_id, &cancel)
                .await
                .ok_or(QueueError::Canceled)??;
            if let Some(saved) = key.read(&self.pool, session_id).await? {
                return Ok(held_of(&saved));
            }
            if self
                .read_queue(session_id, None, Some(QueueItemState::Queued))
                .await?
                .is_empty()
                && !self.delivery.is_lead_held(session_id)
            {
                break (hold, self.read_compaction_driver(session_id).await?);
            }
            if let Some(admitted) = prepared {
                let answer = self.hold_compaction(&hold, key, admitted?, cancel).await?;
                first.answer(&answer);
                return Ok(answer);
            }
            drop(hold);
            prepared = Some(
                cancel
                    .prepare(self.compaction_target(session_id))
                    .await
                    .ok_or(QueueError::Canceled)?,
            );
        };
        if !self.has_conversation(session_id).await? {
            let answer = no_conversation().into();
            first.answer(&answer);
            return Ok(answer);
        }
        let (lead, call) = cancel
            .prepare(self.hold_lead_for_compaction(&hold))
            .await
            .ok_or(QueueError::Canceled)?;
        // Never held across the driver's call, which every send of the session would wait on.
        drop(hold);
        let answered = self
            .call_compaction(session_id, &driver, CompactionSource::Manual(&cancel))
            .await;
        drop(call);
        let fallback = match &answered {
            Err(error) if is_refused_for_now(error) => Some(
                cancel
                    .prepare(self.compaction_target(session_id))
                    .await
                    .unwrap_or(Err(QueueError::Canceled)),
            ),
            _ => None,
        };
        let (queue_hold, settled) = self.session_lock.hold_settled(session_id).await;
        let answered = match fallback {
            Some(admitted) => match key.read(&self.pool, session_id).await {
                Err(error) => Err(error),
                Ok(Some(saved)) => Ok(held_of(&saved)),
                Ok(None) => match settled.and(admitted) {
                    Ok(destination) => {
                        self.hold_compaction(&queue_hold, key, destination, cancel)
                            .await
                    }
                    Err(error) => Err(error),
                },
            },
            None => {
                if let Err(error) = settled {
                    tracing::error!(
                        %session_id,
                        error = &error as &(dyn Error + 'static),
                        "the queue could not settle while a compaction completed"
                    );
                }
                answered.map(SessionContextCompactResponse::from)
            }
        };
        if let Err(error) = lead.release(self, queue_hold).await {
            tracing::error!(
                session_id = %session_id,
                error = &error as &(dyn Error + 'static),
                "opening the lead's next turn after a compaction failed; the session's next send \
                 opens it"
            );
        }
        let answer = answered?;
        first.answer(&answer);
        Ok(answer)
    }

    /// Runs the compaction first among the lead's items waiting for `run_id`, if one is, once no
    /// other hold on the session's lead stands and no other call runs it: marked taken and the
    /// lead held under the session's queue lock, then, off it, the session's process opened for
    /// `run_id` as the run's own start opens it, so one that ended is brought back, and the driver
    /// asked; its end is written from the answer, `admitted` into `run_id` once applied and
    /// `notDelivered {notCompacted}` once refused or failed by the provider, or
    /// `notDelivered {failed}` when the call failed otherwise. A driver that refuses it with
    /// nothing sent, for a turn in flight or a process starting or ending, leaves it waiting,
    /// first, with the driver's signal of the session's next turn change. Fails, the compaction
    /// left waiting, as the open fails, which fails the run's start as its own open would; fails
    /// as the reads or the end's write fail, every failure of the hold's release kept with it.
    async fn run_first_compaction(
        &self,
        session_id: SessionId,
        run_id: RunId,
        continue_version: Option<i64>,
    ) -> Result<FirstCompaction, QueueError> {
        let (hold, item, mark) = loop {
            let hold = self
                .delivery
                .hold_session_with_lead_free(&self.session_lock, session_id, Some(run_id))
                .await?;
            if continue_version.is_some()
                && self.admission.continue_version(session_id, run_id).await? != continue_version
            {
                return Ok(FirstCompaction::Stopped);
            }
            let first = read::public_waiting::<QueueError>(&self.pool, run_id)
                .await?
                .into_iter()
                .find(|item| item.child_handle.is_none() && !self.delivery.is_handed(&item.id));
            let Some(item) = first.filter(|item| matches!(item.body, QueueItemBody::Compaction {}))
            else {
                return Ok(FirstCompaction::NothingToRun);
            };
            if let Some(mark) = self.admission.mark_compacting(&item) {
                break (hold, item, mark);
            }
            // Another call runs it and holds the lead while it does, so it is waited out and the
            // compaction first read again, never left behind a message that opens ahead of it.
            drop(hold);
            self.delivery.wait_out_lead_holds(session_id).await;
        };
        let (lead, call) = self.hold_lead_for_compaction(&hold).await;
        drop(hold);
        let origin = if continue_version.is_some() {
            RecoveryOrigin::Continue
        } else {
            RecoveryOrigin::RunStart
        };
        let answered = self
            .compact_opened(session_id, run_id, lead.hold_id, origin)
            .await;
        drop(call);
        let queue_hold = self.session_lock.hold_session(session_id).await;
        let (answered, turn_changed) = match answered {
            Err(error) | Ok((Err(error), _)) if DesktopWriterRefusal::is_among_causes(&error) => {
                // Opening, waking and the final driver check can each lose the
                // writer. Nothing was sent, so preserve the original queued item.
                drop(mark);
                lead.release(self, queue_hold).await?;
                return Ok(FirstCompaction::WriterBlocked);
            }
            Ok(answered) => answered,
            Err(open_failure) => {
                drop(mark);
                return match lead.release(self, queue_hold).await {
                    Ok(()) => Err(open_failure),
                    Err(release_failure) => {
                        Err(QueueError::Unsettled(Box::new(CleanupFailures::new(
                            open_failure,
                            vec![release_failure],
                            "running a held compaction",
                        ))))
                    }
                };
            }
        };
        let outcome = match answered {
            Ok(answer) => Some(outcome_of(answer, run_id)),
            Err(error) if is_refused_for_now(&error) => None,
            Err(error) => {
                tracing::warn!(
                    session_id = %session_id,
                    queue_item_id = %item.id,
                    error = &error as &(dyn Error + 'static),
                    "a held compaction failed before the provider answered it"
                );
                Some(failed_delivery(
                    QueueItemDeliveryFailureCause::CompactionCallFailed,
                    Some(&error as &(dyn Error + 'static)),
                ))
            }
        };
        let ended = match &outcome {
            Some(outcome) => self
                .recorder
                .record_outcome(&item, outcome.clone(), &WireInstant::now())
                .await
                .map_err(QueueError::from),
            None => Ok(()),
        };
        drop(mark);
        let released = lead.release(self, queue_hold).await;
        match (ended, released) {
            (Ok(()), Ok(())) => {}
            (Err(failure), Ok(())) | (Ok(()), Err(failure)) => return Err(failure),
            (Err(failure), Err(release_failure)) => {
                return Err(QueueError::Unsettled(Box::new(CleanupFailures::new(
                    failure,
                    vec![release_failure],
                    "ending a held compaction",
                ))));
            }
        }
        Ok(match outcome {
            Some(_) => FirstCompaction::Ended,
            None => FirstCompaction::RefusedForNow {
                compaction_id: item.id,
                turn_changed,
            },
        })
    }

    async fn compaction_target(&self, session_id: SessionId) -> Result<WorkTarget, QueueError> {
        self.refuse_unchangeable(session_id).await?;
        let (destination, _) = self.admission.admit_new_work(session_id).await?;
        self.providers.check_capability(
            &destination.provider,
            DriverCapabilityFlag::ContextCompaction,
        )?;
        Ok(destination)
    }

    // Sends the compaction under `key` behind the lead's waiting items and answers it `held`, the
    // account and the limits a run its leftovers move to is admitted on read first, as a review's
    // send reads them. Called under `hold`; refuses as `queue_review` refuses.
    async fn hold_compaction(
        &self,
        hold: &KeyHold<'_, SessionId>,
        key: SendKey,
        destination: WorkTarget,
        cancel: AppendCancellation,
    ) -> Result<SessionContextCompactResponse, QueueError> {
        let session_id = *hold.key();
        self.refuse_unchangeable(session_id).await?;
        let run_config = self.admission.lead_run_config(session_id).await?;
        let item = QueueSendItem::Compaction {
            item_id: QueueItemId::try_from(mint_uuid_v7()).expect("a minted UUID is an id"),
            client_idempotency_key: key,
            destination: SendDestination::Prepared(Box::new(destination)),
            run_config,
        };
        let written = self
            .sends
            .send(hold, item, Some(SendTarget::Guarded(cancel)))
            .await
            .map_err(|error| {
                if error.is_canceled() {
                    QueueError::Canceled
                } else {
                    error
                }
            })?;
        Ok(held_of(&written.item))
    }

    // A compaction's checks, refused in order for the session, then a provider no driver answers,
    // then a driver without the flag.
    async fn read_compaction_driver(
        &self,
        session_id: SessionId,
    ) -> Result<Arc<dyn ProviderDriver>, QueueError> {
        let (provider, _, driver) = read_session_driver::<QueueError>(
            &self.pool,
            &self.providers,
            self.read_damaged_from_sequence.as_ref(),
            session_id,
        )
        .await?;
        self.providers
            .check_capability(&provider, DriverCapabilityFlag::ContextCompaction)?;
        Ok(driver)
    }

    // Whether the session ever ran, read before any process starts: a session that never did has
    // no provider conversation, and a provider may compact an empty one and report success.
    async fn has_conversation(&self, session_id: SessionId) -> Result<bool, QueueError> {
        Ok(read_lead_leg(
            &self.pool,
            self.read_damaged_from_sequence.as_ref(),
            session_id,
            None,
        )
        .await
        .map_err(ProviderSessionError::from)?
        .is_some())
    }

    // A held compaction's checks and call, the session's process opened for `run_id` first as the
    // run's own start opens it, so one that ended is brought back; one this daemon holds open is
    // only read, and a session that never ran opens nothing, answered `noConversation`. Answers
    // the compaction's answer or failure, with the driver's signal of the session's next turn
    // change, taken before the call so a change during it still wakes, or at once where the
    // process the queue held open is gone, forgotten so the next ask opens it; fails as the open
    // or the forget fails. The items behind it go under the compaction's lead hold `hold_id`.
    async fn compact_opened(
        &self,
        session_id: SessionId,
        run_id: RunId,
        hold_id: LeadHoldId,
        origin: RecoveryOrigin,
    ) -> Result<(Result<CompactionAnswer, QueueError>, BoxFuture<'static, ()>), QueueError> {
        let never = || futures::future::pending().boxed();
        let driver = match self.read_compaction_driver(session_id).await {
            Ok(driver) => driver,
            Err(error) => return Ok((Err(error), never())),
        };
        match self.has_conversation(session_id).await {
            Ok(true) => {}
            Ok(false) => return Ok((Ok(no_conversation()), never())),
            Err(error) => return Ok((Err(error), never())),
        }
        self.provider_sessions
            .open_queued(session_id, run_id, None, origin)
            .await?;
        // Both marks are taken before the ask, so a change while it runs still wakes the wait.
        let turn_changed = driver.when_turn_changes(session_id);
        let process_before = driver.session_process_state(&session_id);
        let answered = self
            .call_compaction(session_id, &driver, CompactionSource::Held(run_id, hold_id))
            .await;
        let changed = match &answered {
            Err(QueueError::Driver(error)) if is_session_process_unavailable(error) => {
                let is_gone = matches!(
                    driver.session_process_state(&session_id),
                    SessionProcessState::Down | SessionProcessState::StoppedAfterCrashLoop
                );
                if is_gone && self.provider_sessions.is_opened(session_id) {
                    // A process that went before the queue forgot it is forgotten here, so the
                    // next ask opens it again rather than waiting on a change already raised.
                    self.provider_sessions
                        .forget_gone_process(session_id)
                        .await?;
                    futures::future::ready(()).boxed()
                } else {
                    when_process_settles(driver, session_id, process_before)
                }
            }
            Ok(_) | Err(_) => turn_changed,
        };
        Ok((answered, changed))
    }

    // Both paths own the lead here. Check before waking a sleeping process and
    // again after that wait, with the queue lock free throughout.
    async fn call_compaction(
        &self,
        session_id: SessionId,
        driver: &Arc<dyn ProviderDriver>,
        source: CompactionSource<'_>,
    ) -> Result<CompactionAnswer, QueueError> {
        let (cancel, queued) = match source {
            CompactionSource::Manual(cancel) => (Some(cancel), None),
            CompactionSource::Held(run, hold) => (None, Some((run, hold))),
        };
        // Writer preparation can commit returned terminal history. Only the wait
        // for a shared wake can be dropped while it runs.
        QueueError::check_admission(cancel)?;
        self.admission.require_writer(session_id).await?;
        let wake = self.awake.hold_awake(session_id);
        let _awake = match cancel {
            Some(cancel) => cancel.prepare(wake).await.ok_or(QueueError::Canceled)?,
            None => wake.await,
        }
        .map_err(QueueError::NotAwake)?;
        QueueError::check_admission(cancel)?;
        self.admission.require_writer(session_id).await?;
        QueueError::check_admission(cancel)?;
        let params = CompactContextParams {
            session_id,
            run_id: queued.map(|(run, _)| run),
        };
        // Subscribe only after wake-up so its own turn changes cannot send
        // the waiting items ahead of the command.
        let hand = queued.map(|(run, hold)| (run, hold, driver.when_turn_changes(session_id)));
        let mut call = driver.compact_context(params);
        let Some((run_id, hold_id, command_holds_turn)) = hand else {
            return Ok(call.await?);
        };
        let answered = tokio::select! {
            // An answer ready beside the signal wins, so nothing is handed behind a call that
            // already ended.
            biased;
            answered = &mut call => return Ok(answered?),
            () = command_holds_turn => {
                let handed = async {
                    let hold = self.session_lock.hold_checked(session_id).await?;
                    self.admission.require_writer(session_id).await?;
                    self.delivery
                        .hand_behind_compaction(&hold, run_id, hold_id, driver)
                        .await
                        .map_err(QueueError::from)
                }.await;
                if let Err(error) = handed {
                    tracing::warn!(
                        session_id = %session_id,
                        run_id = %run_id,
                        error = &error as &(dyn Error + 'static),
                        "the items behind a held compaction could not be read to hand; the run's \
                         own start opens them"
                    );
                }
                call.await
            }
        };
        self.delivery.settle(session_id).await;
        Ok(answered?)
    }

    /// Holds the lead of the session `hold` holds for a compaction, its provider calls marked under
    /// way until the call guard is dropped. Called under `hold`, with no other lead hold standing.
    pub(super) async fn hold_lead_for_compaction(
        &self,
        hold: &KeyHold<'_, SessionId>,
    ) -> (CompactionHold, CompactionCall) {
        // Made before the hold goes in, so a hold canceled while it waits out a hand in flight
        // still lets itself go.
        let hold_id = self.delivery.mint_lead_hold_id();
        let lead = CompactionHold {
            session_id: *hold.key(),
            hold_id,
            queue: self.this.clone(),
        };
        let call = self.delivery.hold_lead_for_compaction(hold, hold_id).await;
        (lead, call)
    }
}

impl QueuedCompactions for Weak<RunQueue> {
    fn run_first(
        &self,
        session_id: SessionId,
        run_id: RunId,
        continue_version: Option<i64>,
    ) -> BoxFuture<'_, Result<FirstCompaction, QueueError>> {
        async move {
            match self.upgrade() {
                Some(queue) => {
                    queue
                        .run_first_compaction(session_id, run_id, continue_version)
                        .await
                }
                // A queue gone with the daemon's stop runs nothing, and its run stays queued.
                None => Ok(FirstCompaction::Stopped),
            }
        }
        .boxed()
    }
}

impl CompactionsAtRest {
    /// Forgets every answer kept for `session_id`, which closed, so no client can send its calls
    /// again.
    pub(super) fn forget(&self, session_id: SessionId) {
        self.lock()
            .retain(|(kept_session_id, _), _| *kept_session_id != session_id);
    }

    // The call under `key` on `session_id`, every answer kept past its window dropped first.
    fn join(&self, session_id: SessionId, key: &ClientUuid) -> KeyedCall<'_> {
        let mut calls = self.lock();
        calls.retain(|_, kept| match kept {
            KeyedAnswer::Coming(_) => true,
            KeyedAnswer::Given { at, .. } => at.elapsed() < KEYED_CALL_RESEND_WINDOW,
        });
        match calls.entry((session_id, key.clone())) {
            Entry::Occupied(kept) => match kept.get() {
                KeyedAnswer::Coming(answer) => KeyedCall::Again(answer.clone()),
                KeyedAnswer::Given { answer, .. } => KeyedCall::Answered(answer.clone()),
            },
            Entry::Vacant(free) => {
                let (answer, answered) = watch::channel(None);
                free.insert(KeyedAnswer::Coming(answered));
                KeyedCall::First(FirstCall {
                    calls: self,
                    key: (session_id, key.clone()),
                    answer,
                })
            }
        }
    }

    // The table. No holder awaits or panics while it changes, so a poisoned lock still guards a
    // whole table.
    fn lock(&self) -> MutexGuard<'_, CallsByKey> {
        lock(&self.calls)
    }
}

impl FirstCall<'_> {
    // Gives every call again under the key the first call's answer, and keeps it for the calls
    // again that come later.
    fn answer(self, answer: &SessionContextCompactResponse) {
        self.answer.send_replace(Some(answer.clone()));
        self.calls.lock().insert(
            self.key.clone(),
            KeyedAnswer::Given {
                answer: answer.clone(),
                at: Instant::now(),
            },
        );
    }
}

impl Drop for FirstCall<'_> {
    // A first call that ends with no answer kept leaves its key free.
    fn drop(&mut self) {
        let mut calls = self.calls.lock();
        if matches!(calls.get(&self.key), Some(KeyedAnswer::Coming(_))) {
            calls.remove(&self.key);
        }
    }
}

impl CompactionHold {
    /// Lets the hold go under `queue_hold` as every lead hold goes, so its drop lets nothing go.
    /// Fails as the lead's opening after the hold fails.
    pub(super) async fn release(
        mut self,
        queue: &RunQueue,
        queue_hold: KeyHold<'_, SessionId>,
    ) -> Result<(), QueueError> {
        self.queue = Weak::new();
        queue.release_lead(queue_hold, self.hold_id, None).await
    }
}

impl Drop for CompactionHold {
    fn drop(&mut self) {
        let Some(queue) = self.queue.upgrade() else {
            return;
        };
        let (session_id, hold_id) = (self.session_id, self.hold_id);
        queue.let_go_dropped_hold(session_id, hold_id, move |queue| async move {
            let queue_hold = queue.session_lock.hold_session(session_id).await;
            queue.release_lead(queue_hold, hold_id, None).await
        });
    }
}

// Whether the driver refused a compaction with nothing sent for a cause that passes: a turn in
// flight, or the session's process out of reach while it starts or ends.
fn is_refused_for_now(error: &QueueError) -> bool {
    let QueueError::Driver(error) = error else {
        return false;
    };
    is_session_turn_in_flight(error) || is_session_process_unavailable(error)
}

// Answers once the session's process the driver brings back itself settles, live or down, where
// it was restarting at the ask (`before`) or is now; a process live or down at both reads changes
// only with a run's or the process's own end, which the admission follows, so this never answers.
fn when_process_settles(
    driver: Arc<dyn ProviderDriver>,
    session_id: SessionId,
    before: SessionProcessState,
) -> BoxFuture<'static, ()> {
    let now = driver.session_process_state(&session_id);
    let state = match before {
        SessionProcessState::Restarting => before,
        SessionProcessState::Live
        | SessionProcessState::Down
        | SessionProcessState::StoppedAfterCrashLoop => now,
    };
    match state {
        SessionProcessState::Restarting => async move {
            // A process that reads down is a change too: the next ask opens it again.
            if let Err(down) = driver.settle_session(session_id).await {
                tracing::debug!(
                    session_id = %session_id,
                    error = &down as &(dyn Error + 'static),
                    "the session's process settled down under a held compaction"
                );
            }
        }
        .boxed(),
        SessionProcessState::Live
        | SessionProcessState::Down
        | SessionProcessState::StoppedAfterCrashLoop => futures::future::pending().boxed(),
    }
}

// The answer to a compaction of a session that never ran.
fn no_conversation() -> CompactionAnswer {
    CompactionAnswer::Refused {
        reason: CompactionRefusal::NoConversation,
    }
}

// The answer a held compaction's item gives.
fn held_of(item: &QueueItemRecord) -> SessionContextCompactResponse {
    SessionContextCompactResponse::Held {
        queue_item_id: item.id,
    }
}

// How a held compaction's item ends, by the compaction's own answer: admitted into `run_id` once
// applied, else not delivered with the provider's refusal or failure as the answer carries it.
fn outcome_of(answer: CompactionAnswer, run_id: RunId) -> QueueItemOutcome {
    let compaction = match answer {
        CompactionAnswer::Applied {} => return QueueItemOutcome::Admitted { run_id },
        CompactionAnswer::Refused { reason } => CompactionNotApplied::Refused { reason },
        CompactionAnswer::Failed { reason, detail } => {
            CompactionNotApplied::Failed { reason, detail }
        }
    };
    QueueItemOutcome::NotDelivered {
        reason: QueueItemNotDeliveredReason::NotCompacted { compaction },
    }
}
