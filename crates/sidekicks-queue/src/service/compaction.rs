//! The person's compaction of a session's conversation. Asked with nothing of the lead waiting, it
//! goes to the driver at once; asked behind waiting items, or refused by the driver while a turn
//! runs, it waits on the lead's queue as an item, and runs once it is first among the lead's items
//! and no turn runs, its item's end written from the compaction's own answer. A held one the driver
//! refuses with nothing sent, for a turn in flight or as `provider.unavailable` while the session's
//! process starts or ends, stays waiting, first, to be asked again. Either way the session's lead
//! is held for the whole driver call, so no start, continue or hand of the lead reaches the
//! provider while it compacts, and an undo's provider calls wait for the compaction's to end.

use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::error::Error;
use std::sync::{Arc, Mutex, MutexGuard, Weak};

use futures::FutureExt as _;
use futures::future::BoxFuture;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::method::KEYED_CALL_RESEND_WINDOW;
use sidekicks_contracts::provider::driver::compaction::{
    CompactionNotApplied, CompactionRefusal, SessionContextCompactResponse,
};
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::queue::{QueueItemId, QueueItemNotDeliveredReason, QueueItemState};
use sidekicks_contracts::session::controls::methods::SessionContextCompactRequest;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::id::{ClientUuid, mint_uuid_v7};
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_provider::driver::capabilities::DriverCapabilityFlag;
use sidekicks_provider::driver::contract::ProviderDriver;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::contract::params_and_results::CompactContextParams;
use sidekicks_session::driver_resolution::read_session_driver;
use sidekicks_session::idle_sleep::{IdleSleepError, SessionIdleSleep};
use sidekicks_session::queue_store::{QueueItemBody, QueueItemOutcome, QueueItemRecord};
use sidekicks_session::run::stored_leg::read_lead_leg;
use sidekicks_std::keyed_lock::KeyHold;
use sidekicks_std::mutex_lock::lock;
use tokio::sync::watch;
use tokio::time::Instant;

use super::RunQueue;
use crate::admission::compactions::{FirstCompaction, QueuedCompactions};
use crate::delivery::run_end::FAILED_DELIVERY_REASON;
use crate::delivery::{CompactionCall, LeadHoldId};
use crate::error::QueueError;
use crate::provider_session::errors::ProviderSessionError;
use crate::send::QueueSendItem;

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
/// send the call again, and dropped at the first look at the table past that. A first call that
/// fails keeps nothing.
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

// What a compaction's checks found: the driver to ask, or a session that never ran.
enum CompactionReach {
    Driver(Arc<dyn ProviderDriver>),
    NoConversation,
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
    /// driver refuses it while a turn runs. Otherwise the driver's own answer is the answer. A call
    /// again under the same key answers the item the first held, or what the first call at rest
    /// answers or answered within [`KEYED_CALL_RESEND_WINDOW`]. Refuses, before the lead is held,
    /// a session the daemon does not hold, a provider no driver answers or one without compaction;
    /// refuses a process the idle sleep could not wake, and, on the held branch, as `queue_review`
    /// refuses.
    pub async fn compact_context(
        &self,
        request: SessionContextCompactRequest,
    ) -> Result<SessionContextCompactResponse, QueueError> {
        let SessionContextCompactRequest {
            session_id,
            client_idempotency_key: key,
        } = request;
        let first = loop {
            if let Some(saved) = self.read_saved(session_id, &key).await? {
                return Ok(held_of(&saved));
            }
            match self.compactions_at_rest.join(session_id, &key) {
                KeyedCall::First(first) => break first,
                KeyedCall::Answered(answer) => return Ok(answer),
                KeyedCall::Again(mut answer) => {
                    // A first call that failed answers nothing, and this one goes on its own.
                    if let Some(answer) = answer
                        .wait_for(Option::is_some)
                        .await
                        .ok()
                        .and_then(|answer| (*answer).clone())
                    {
                        return Ok(answer);
                    }
                }
            }
        };
        let hold = self.session_lock.hold_session(session_id).await;
        if let Some(saved) = self.read_saved(session_id, &key).await? {
            return Ok(held_of(&saved));
        }
        let is_lead_waiting = !self
            .read_queue(session_id, None, Some(QueueItemState::Queued))
            .await?
            .is_empty();
        if is_lead_waiting || self.delivery.is_lead_held(session_id) {
            let answer = self.hold_compaction(&hold, key).await?;
            first.answer(&answer);
            return Ok(answer);
        }
        let driver = match self.reach_compaction(session_id).await? {
            CompactionReach::Driver(driver) => driver,
            CompactionReach::NoConversation => {
                let answer = no_conversation();
                first.answer(&answer);
                return Ok(answer);
            }
        };
        let (lead, call) = self.hold_lead_for_compaction(&hold).await;
        // Never held across the driver's call, which every send of the session would wait on.
        drop(hold);
        let answered = self.call_compaction(session_id, driver.as_ref()).await;
        drop(call);
        let queue_hold = self.session_lock.hold_session(session_id).await;
        let answered = match answered {
            Err(QueueError::Driver(DriverError::SessionTurnInFlight { .. })) => {
                self.hold_compaction(&queue_hold, key).await
            }
            answered => answered,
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
    /// nothing sent while a turn runs, or as `provider.unavailable` while the session's process
    /// starts or ends, leaves it waiting, first, or ends it `notDelivered {timedOut}` on its
    /// `is_last_ask`. Fails, the compaction left waiting, as the open fails, which fails the run's
    /// start as its own open would; fails as the reads or the end's write fail.
    async fn run_first_compaction(
        &self,
        session_id: SessionId,
        run_id: RunId,
        is_last_ask: bool,
    ) -> Result<FirstCompaction, QueueError> {
        let (hold, item, mark) = loop {
            let hold = self
                .delivery
                .hold_session_with_lead_free(&self.session_lock, session_id)
                .await;
            let first = self
                .read_waiting(run_id)
                .await?
                .into_iter()
                .find(|item| item.child_handle.is_none() && !self.delivery.is_handed(&item.id));
            let Some(item) = first.filter(|item| matches!(item.body, QueueItemBody::Compaction {}))
            else {
                return Ok(FirstCompaction::NothingToRun);
            };
            if let Some(mark) = self.admission.mark_compacting(item.id) {
                break (hold, item, mark);
            }
            // Another call runs it and holds the lead while it does, so it is waited out and the
            // compaction first read again, never left behind a message that opens ahead of it.
            drop(hold);
            self.delivery.wait_out_lead_holds(session_id).await;
        };
        let (lead, call) = self.hold_lead_for_compaction(&hold).await;
        drop(hold);
        let answered = self.compact_opened(session_id, run_id).await;
        drop(call);
        let queue_hold = self.session_lock.hold_session(session_id).await;
        let answered = match answered {
            Ok(answered) => answered,
            Err(open_failure) => {
                drop(mark);
                lead.release(self, queue_hold).await?;
                return Err(open_failure);
            }
        };
        let outcome = match answered {
            Ok(answer) => Some(outcome_of(answer, run_id)),
            Err(error) if is_refused_for_now(&error) => {
                is_last_ask.then_some(QueueItemOutcome::NotDelivered {
                    reason: QueueItemNotDeliveredReason::TimedOut {},
                })
            }
            Err(error) => {
                tracing::warn!(
                    session_id = %session_id,
                    queue_item_id = %item.id,
                    error = &error as &(dyn Error + 'static),
                    "a held compaction failed before the provider answered it"
                );
                Some(QueueItemOutcome::NotDelivered {
                    reason: FAILED_DELIVERY_REASON,
                })
            }
        };
        let ended = match &outcome {
            Some(outcome) => {
                self.recorder
                    .record_outcome(&item, outcome.clone(), &WireInstant::now())
                    .await
            }
            None => Ok(()),
        };
        drop(mark);
        let released = lead.release(self, queue_hold).await;
        ended?;
        released?;
        Ok(match outcome {
            Some(_) => FirstCompaction::Ended,
            None => FirstCompaction::RefusedForNow,
        })
    }

    // Sends the compaction under `key` behind the lead's waiting items and answers it `held`, the
    // account and the limits a run its leftovers move to is admitted on read first, as a review's
    // send reads them. Called under `hold`; refuses as `queue_review` refuses.
    async fn hold_compaction(
        &self,
        hold: &KeyHold<'_, SessionId>,
        key: ClientUuid,
    ) -> Result<SessionContextCompactResponse, QueueError> {
        let session_id = *hold.key();
        self.refuse_unchangeable(session_id).await?;
        let (_, provider_account_id, _) = self.admission.admit_session_account(session_id).await?;
        let run_config = self.admission.lead_run_config(session_id).await?;
        let item = QueueSendItem::Compaction {
            item_id: QueueItemId::try_from(mint_uuid_v7()).expect("a minted UUID is an id"),
            client_idempotency_key: key,
            provider_account_id,
            run_config,
        };
        let written = self.sends.send(hold, item, None).await?;
        Ok(held_of(&written.item))
    }

    // A compaction's checks, refused in order for the session, then a provider no driver answers,
    // then a driver without the flag. A session that never ran is found next, before any process
    // starts: no provider conversation exists, and a provider may compact an empty one and report
    // success.
    async fn reach_compaction(&self, session_id: SessionId) -> Result<CompactionReach, QueueError> {
        let (provider, _, driver) = read_session_driver::<QueueError>(
            &self.pool,
            &self.providers,
            self.read_damaged_from_sequence.as_ref(),
            session_id,
        )
        .await?;
        self.providers
            .check_capability(&provider, DriverCapabilityFlag::ContextCompaction)?;
        let has_conversation = read_lead_leg(&self.pool, session_id)
            .await
            .map_err(ProviderSessionError::from)?
            .is_some();
        Ok(if has_conversation {
            CompactionReach::Driver(driver)
        } else {
            CompactionReach::NoConversation
        })
    }

    // A held compaction's checks and call, the session's process opened for `run_id` first as the
    // run's own start opens it, so one that ended is brought back; one this daemon holds open is
    // only read, and a session that never ran opens nothing, answered `noConversation`. Answers
    // the compaction's answer or failure; fails as the open fails.
    async fn compact_opened(
        &self,
        session_id: SessionId,
        run_id: RunId,
    ) -> Result<Result<SessionContextCompactResponse, QueueError>, QueueError> {
        let driver = match self.reach_compaction(session_id).await {
            Ok(CompactionReach::Driver(driver)) => driver,
            Ok(CompactionReach::NoConversation) => return Ok(Ok(no_conversation())),
            Err(error) => return Ok(Err(error)),
        };
        self.provider_sessions
            .open(session_id, run_id, None)
            .await?;
        Ok(self.call_compaction(session_id, driver.as_ref()).await)
    }

    // The driver's compaction of the session, its process held up, woken first where it sleeps;
    // the driver's answer is data.
    async fn call_compaction(
        &self,
        session_id: SessionId,
        driver: &dyn ProviderDriver,
    ) -> Result<SessionContextCompactResponse, QueueError> {
        let _awake = self
            .awake
            .hold_awake(session_id)
            .await
            .map_err(QueueError::NotAwake)?;
        Ok(driver
            .compact_context(CompactContextParams { session_id })
            .await?)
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
        is_last_ask: bool,
    ) -> BoxFuture<'_, Result<FirstCompaction, QueueError>> {
        async move {
            match self.upgrade() {
                Some(queue) => {
                    queue
                        .run_first_compaction(session_id, run_id, is_last_ask)
                        .await
                }
                // A queue gone with the daemon's stop runs nothing.
                None => Ok(FirstCompaction::NothingToRun),
            }
        }
        .boxed()
    }
}

impl CompactionsAtRest {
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

// Whether the driver refused a held compaction with nothing sent for a cause that passes: a turn
// in flight, or the session's process out of reach while it starts or ends, which a driver answers
// with the provider-neutral `provider.unavailable` code.
fn is_refused_for_now(error: &QueueError) -> bool {
    matches!(
        error,
        QueueError::Driver(DriverError::SessionTurnInFlight { .. })
    ) || matches!(
        error,
        QueueError::Driver(DriverError::Refused(refusal))
            if refusal.code == RefusalCode::ProviderUnavailable
    )
}

// The answer to a compaction of a session that never ran.
fn no_conversation() -> SessionContextCompactResponse {
    SessionContextCompactResponse::Refused {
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
fn outcome_of(answer: SessionContextCompactResponse, run_id: RunId) -> QueueItemOutcome {
    let compaction = match answer {
        SessionContextCompactResponse::Applied {} => {
            return QueueItemOutcome::Admitted { run_id };
        }
        SessionContextCompactResponse::Refused { reason } => {
            CompactionNotApplied::Refused { reason }
        }
        SessionContextCompactResponse::Failed { reason, detail } => {
            CompactionNotApplied::Failed { reason, detail }
        }
        // `held` is the queue's own answer, made only by `held_of`; `compact_opened` answers a
        // refusal of its own or the driver's answer to a compaction it was asked to run.
        SessionContextCompactResponse::Held { .. } => {
            unreachable!("a driver's compaction answer is never `held`, which only the queue gives")
        }
    };
    QueueItemOutcome::NotDelivered {
        reason: QueueItemNotDeliveredReason::NotCompacted { compaction },
    }
}
