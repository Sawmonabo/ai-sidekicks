//! The agent's binding at a run boundary, including a move awaiting its first delivery.

use std::error::Error;
use std::sync::{Arc, Mutex, OnceLock};

use futures::FutureExt as _;
use futures::future::BoxFuture;
use sidekicks_contracts::agent::definition::AgentId;
use sidekicks_contracts::agent::provider_binding::SwitchId;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::provider::driver::capabilities::ExecutionPosture;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::queue::{MessageText, QueueItemId};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_provider::driver::callback_tool::BridgeGrant;
use sidekicks_provider::driver::contract::ProviderDriver;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::contract::params_and_results::{RunOpeningItem, StartRunParams};
use sidekicks_provider::driver::run_control::FindTakenMessagesParams;
use sidekicks_provider::hand_over::brief::delivery::{
    BriefDeliveryCoordinator, BriefDeliveryDisposition, BriefSendError, BriefSendOutcome,
    BriefTargetGateway, BriefTurn,
};
use sidekicks_provider::hand_over::brief::frame::ComposedBrief;
use sidekicks_provider::port::run_host::RunHostError;
use sidekicks_provider::run::posture::RunDelivery;
use sidekicks_provider::run::posture::opening::OpeningPermit;
use sidekicks_session::agents::projection::read_agent_row;
use sidekicks_session::queue_store::HelperFollowup;
use sidekicks_session::run::agent::SessionLead;
use sidekicks_session::run::recovery::RecoveryRequest;
use sidekicks_session::run::start_request::{AfterDelivery, DaemonStopRefusal};
use sidekicks_std::cleanup_failures::CleanupFailures;
use sidekicks_std::keyed_lock::{KeyHold, KeyedLock};
use sidekicks_std::mutex_lock::lock;
use sidekicks_store::database::connection::read_pool::{DatabaseReadPool, ReadLength};

use crate::delivery::QueueDelivery;
use crate::error::QueueError;
use crate::provider_session::ProviderSessions;
use crate::provider_session::errors::ProviderSessionError;
use crate::provider_session::hand_over::RecoveryHandOver;

/// A lead and the account its next process will run on, resolved before a move commits.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RunTarget {
    /// A hand-over from an incomplete record starts a new conversation on the same provider.
    pub is_fresh: bool,
    /// The lead with its requested binding, including the provider's own options.
    pub lead: SessionLead,
    /// The destination conversation's account, or the chosen account for a new conversation.
    pub account: ProviderAccountId,
}

/// The selection for a queued run, with the brief when a move still awaits its first delivery.
#[derive(Clone)]
pub struct SettledRunBinding {
    /// The provider and account to start on, even before a brief commits the move.
    pub target: RunTarget,
    /// A summary addressed to the new conversation and its settlement.
    pub hand_over: Option<Arc<RunHandOver>>,
}

/// The daemon resolves a pending move once before the queue admits the run to its driver.
pub trait AgentSwitchBoundary: Send + Sync {
    /// Serializes the final check and delivery of a brief with cancellation and replacement.
    fn switch_locks(&self) -> &KeyedLock<AgentId>;

    /// Resolves the destination after a change or cancellation. A failed switch or storage
    /// error returns the opening to the draft without sending it on the previous binding.
    fn settle_before_run(
        self: Arc<Self>,
        agent_id: AgentId,
        switch_id: SwitchId,
        admitted: RunTarget,
    ) -> BoxFuture<'static, Result<SettledRunBinding, Box<dyn Error + Send + Sync>>>;
}

/// Writes the settlement of a delivered or failed hand-over.
pub type HandOverSettlement =
    Box<dyn Fn(bool) -> BoxFuture<'static, Result<(), Box<dyn Error + Send + Sync>>> + Send + Sync>;

/// The first turn on the destination and the write that depends on its delivery.
pub struct RunHandOver {
    switch_id: SwitchId,
    /// The brief to send ahead of any words from the person.
    pub brief: Arc<ComposedBrief>,
    delivered: OnceLock<bool>,
    settled: HandOverSettlement,
}

impl RunHandOver {
    /// Pairs a brief with the terminal event its delivery decides.
    pub fn new(
        switch_id: SwitchId,
        brief: Arc<ComposedBrief>,
        settled: HandOverSettlement,
    ) -> Self {
        Self {
            switch_id,
            brief,
            delivered: OnceLock::new(),
            settled,
        }
    }

    /// A cancellation or replacement while admission waited invalidates the prepared brief.
    /// Hold the agent through delivery and settlement so a later choice takes effect afterward.
    pub(crate) async fn hold_if_pending<'lock>(
        &self,
        agent_id: AgentId,
        switches: &'lock dyn AgentSwitchBoundary,
        pool: &DatabaseReadPool,
    ) -> Result<Option<KeyHold<'lock, AgentId>>, QueueError> {
        let hold = switches.switch_locks().acquire(agent_id).await;
        let pending = pool
            .read(ReadLength::Short, move |reader| {
                Ok::<_, QueueError>(
                    read_agent_row(reader, &agent_id)?.and_then(|row| row.pending_switch),
                )
            })
            .await?;
        Ok(pending
            .filter(|pending| pending.switch.switch_id == self.switch_id)
            .map(|_| hold))
    }

    /// Records the first delivery outcome even when the run's subsequent write fails.
    pub(crate) async fn settle(&self, delivered: bool) -> Result<(), QueueError> {
        if self.delivered.set(delivered).is_ok() {
            (self.settled)(delivered)
                .await
                .map_err(QueueError::Switch)?;
        }
        Ok(())
    }

    /// When the driver took the message, a later failure must never return a duplicate draft.
    pub(crate) fn was_delivered(&self) -> bool {
        self.delivered.get() == Some(&true)
    }
}

/// A standalone brief the destination accepted, even if its turn then failed.
#[must_use]
#[derive(Debug)]
pub enum HandOverDelivery {
    /// The turn is running.
    Started,
    /// The brief arrived, but its run failed to start or to commit.
    FailedAfterDelivery(RunHostError),
}

impl HandOverDelivery {
    /// Return the committed move even when its run failed. Keep both errors
    /// when recording the move failed too.
    pub fn settled<T, E>(
        self,
        settlement: Result<T, E>,
        run_failure: impl FnOnce(RunHostError) -> E,
    ) -> Result<T, E>
    where
        E: Error + Send + Sync + 'static,
    {
        match (self, settlement) {
            (Self::Started, result) => result,
            (Self::FailedAfterDelivery(error), Ok(settled)) => {
                tracing::warn!(
                    error = &*error as &(dyn Error + 'static),
                    "the hand-over settled but its run failed to start"
                );
                Ok(settled)
            }
            (Self::FailedAfterDelivery(error), Err(failure)) => {
                Err(run_failure(Box::new(CleanupFailures::new(
                    AfterDelivery(error),
                    vec![failure],
                    "recording the hand-over",
                ))))
            }
        }
    }
}

/// A receipt proves the provider took the input even if the driver abandoned the run.
pub(crate) enum OpeningAnswer {
    /// The provider started the run and may have reported its execution posture.
    Started(Option<ExecutionPosture>),
    /// Input was delivered before the driver reported a start failure.
    ReceiptOnly(DriverError),
}

/// The original input and its delivery constraints persist across retries.
pub(crate) struct OpeningInput {
    /// The exact opening the provider will receive.
    pub(crate) params: StartRunParams,
    /// A scoped send must still reach the recipient approved at enqueue.
    pub(crate) grant: Option<Box<BridgeGrant>>,
    /// A native follow-up stays bound to its original conversation on retry.
    pub(crate) followup: Option<Box<HelperFollowup>>,
    /// Authority kept until the native writer accepts this opening.
    pub(crate) permit: Option<OpeningPermit>,
    /// A seed needs a fresh destination check. Automatic continuation is one-shot.
    pub(crate) retry_if_absent: bool,
}

// Each gateway owns one run start, including the files and skills on the original message.
struct OpeningGateway {
    delivery: QueueDelivery,
    grant: Option<Box<BridgeGrant>>,
    followup: Option<Box<HelperFollowup>>,
    retry_if_absent: bool,
    driver: Arc<dyn ProviderDriver>,
    sessions: Arc<ProviderSessions>,
    // Keep the exact attempt until the provider confirms whether it landed.
    params: Mutex<StartRunParams>,
    recovery: Option<RecoveryRequest>,
}

/// Resolve after opening the destination. A retry after an unanswered send must
/// also use the current posture. Refuse a stopped session or a run that ended.
pub(crate) fn prepare_delivery<'a>(
    grants: impl IntoIterator<Item = &'a BridgeGrant>,
    sessions: &ProviderSessions,
    params: &mut StartRunParams,
) -> Result<RunDelivery, ProviderSessionError> {
    let session_id = params.opening.session_id;
    sessions.refuse_stopping(session_id)?;
    let posture = sessions
        .posture_for_delivery(session_id, params.run_id)?
        .with_grants(grants.into_iter().cloned());
    params.delivery = Some(posture.clone());
    Ok(posture)
}

impl OpeningGateway {
    // The original params retain the id, attachments, turn settings and first
    // attempt. A retry gets a fresh posture and must fit the durable allowance.
    async fn attempt(&self) -> Result<StartRunParams, QueueError> {
        let (session_id, run_id, agent_id, retry) = {
            let params = lock(&self.params);
            (
                params.opening.session_id,
                params.run_id,
                params.opening.agent_id,
                params
                    .delivery
                    .is_some()
                    .then_some(params.opening.message_id),
            )
        };
        if let Some(id) = retry
            && !self.delivery.allow_delivery_retry(session_id, id).await?
        {
            return Err(DriverError::Internal(
                "The provider could not confirm the retried message.".into(),
            )
            .into());
        }
        if let Some(helper) = &self.followup
            && self
                .sessions
                .followup_recipient(session_id, run_id, helper, self.driver.as_ref())
                .await?
                != agent_id
        {
            return Err(QueueError::Canceled);
        }
        if let Some(grant) = &self.grant {
            let recipient = self.delivery.bridge_recipient(session_id, run_id).await;
            if recipient.check(grant, self.driver.as_ref())? != agent_id {
                return Err(QueueError::Canceled);
            }
        }
        let mut params = lock(&self.params);
        prepare_delivery(self.grant.as_deref(), &self.sessions, &mut params)?;
        Ok(params.clone())
    }

    async fn received(&self) -> Result<bool, DriverError> {
        let (session_id, run_id, id) = {
            let params = lock(&self.params);
            (
                params.opening.session_id,
                params.run_id,
                params.opening.message_id,
            )
        };
        opening_received(self.driver.as_ref(), session_id, run_id, id).await
    }

    fn sent(&self) -> OpeningAnswer {
        OpeningAnswer::Started(
            lock(&self.params)
                .delivery
                .as_ref()
                .and_then(RunDelivery::sent),
        )
    }
}

/// Confirm the exact physical message or distinguish an authoritative absence
/// from a provider record that cannot settle the send.
pub(crate) async fn opening_received(
    driver: &dyn ProviderDriver,
    session_id: SessionId,
    run_id: RunId,
    id: QueueItemId,
) -> Result<bool, DriverError> {
    let found = driver
        .find_taken_messages(FindTakenMessagesParams {
            session_id,
            run_id: Some(run_id),
            target: None,
            message_ids: vec![id],
        })
        .await?;
    match found.taken.as_slice() {
        [taken] if *taken == id => Ok(true),
        [] if found.unreadable.is_empty() => Ok(false),
        [] => Err(DriverError::Internal(
            "The provider could not confirm delivery.".into(),
        )),
        _ => Err(DriverError::Internal(
            "The provider returned a receipt for another message.".into(),
        )),
    }
}

impl BriefTargetGateway for OpeningGateway {
    fn send_brief_turn(&self, turn: BriefTurn) -> BoxFuture<'_, BriefSendOutcome> {
        async move {
            let mut params = match self.attempt().await {
                Ok(params) => params,
                Err(error) => return BriefSendOutcome::NotSent(Arc::new(error)),
            };
            let RunOpeningItem::Message { content, .. } = &mut params.opening.item else {
                unreachable!("admission leaves reviews queued behind a separate brief turn");
            };
            *content = match MessageText::new(turn.brief.text) {
                Ok(text) => text,
                Err(error) => return BriefSendOutcome::NotSent(Arc::new(error)),
            };
            params.origin = turn.brief.origin;
            let binding = params.opening.binding_id.clone();
            if let Some(request) = &self.recovery
                && let Err(error) = self
                    .sessions
                    .hand_over_dispatch(request, &binding, true)
                    .await
            {
                return BriefSendOutcome::NotSent(Arc::from(error));
            }
            match self.driver.start_run(params).await {
                Ok(()) => BriefSendOutcome::Sent,
                Err(error @ DriverError::Unanswered(_)) => BriefSendOutcome::Uncertain {
                    cause: Arc::new(error),
                    retry_if_absent: self.retry_if_absent,
                },
                Err(error) => {
                    if let Some(request) = &self.recovery
                        && let Err(failure) = self
                            .sessions
                            .hand_over_dispatch(request, &binding, false)
                            .await
                    {
                        tracing::warn!(
                            error = &*failure as &(dyn Error + 'static),
                            "could not record refusal of the recovery brief"
                        );
                    }
                    BriefSendOutcome::NotSent(Arc::new(error))
                }
            }
        }
        .boxed()
    }

    fn find_brief(&self, _turn: &BriefTurn) -> BoxFuture<'_, Result<bool, BriefSendError>> {
        async move {
            if let Some(request) = &self.recovery {
                let binding = lock(&self.params).opening.binding_id.clone();
                return self
                    .sessions
                    .hand_over_received(request, &binding)
                    .await
                    .map_err(BriefSendError::from);
            }
            self.received()
                .await
                .map_err(|error| Arc::new(error) as BriefSendError)
        }
        .boxed()
    }
}

/// Send the original opening and check unanswered message writes under their
/// original ids. A receipt cannot restore the driver's abandoned turn. Reviews
/// have no user input receipt and are never retried here.
pub(crate) async fn send_opening(
    brief: Option<&ComposedBrief>,
    delivery: QueueDelivery,
    driver: Arc<dyn ProviderDriver>,
    sessions: Arc<ProviderSessions>,
    input: OpeningInput,
    recovery: Option<&RecoveryHandOver>,
) -> Result<OpeningAnswer, QueueError> {
    let OpeningInput {
        params,
        grant,
        followup,
        permit,
        retry_if_absent,
    } = input;
    let Some(brief) = brief else {
        let message = matches!(params.opening.item, RunOpeningItem::Message { .. });
        let gateway = OpeningGateway {
            delivery,
            grant,
            followup,
            retry_if_absent,
            driver,
            sessions,
            params: Mutex::new(params),
            recovery: None,
        };
        for attempt in 0..=1 {
            let mut input = gateway.attempt().await?;
            if let Some(permit) = &permit {
                input
                    .delivery
                    .as_mut()
                    .ok_or(QueueError::Canceled)?
                    .guard_opening(permit.clone());
            }
            match gateway.driver.start_run(input).await {
                Ok(()) => return Ok(gateway.sent()),
                Err(_) if permit.as_ref().is_some_and(OpeningPermit::withdrawn) => {
                    return Err(QueueError::Canceled);
                }
                Err(error @ DriverError::Unanswered(_)) if message => {
                    match gateway.received().await {
                        Ok(true) => return Ok(OpeningAnswer::ReceiptOnly(error)),
                        Ok(false) if retry_if_absent && attempt == 0 => continue,
                        Ok(false) => {}
                        Err(lookup) => tracing::warn!(
                            error = &lookup as &(dyn Error + 'static),
                            "could not confirm the opening message"
                        ),
                    }
                    return Err(error.into());
                }
                Err(error) => return Err(error.into()),
            }
        }
        unreachable!("only the original attempt permits a retry");
    };
    let text = match &params.opening.item {
        RunOpeningItem::Message { content, .. } if !content.as_str().is_empty() => {
            brief.with_persons_message(content.as_str())
        }
        RunOpeningItem::Message { .. } | RunOpeningItem::Review { .. } => brief.text.clone(),
    };
    let run_id = params.run_id;
    let message_id = params.opening.message_id;
    let destination = params.opening.binding_id.as_str().to_owned();
    let gateway = Arc::new(OpeningGateway {
        delivery,
        grant,
        followup,
        retry_if_absent,
        driver,
        sessions,
        params: Mutex::new(params),
        recovery: recovery.map(|claim| claim.request.clone()),
    });
    let coordinator = BriefDeliveryCoordinator::new(gateway.clone());
    let target = coordinator.establish_target(&destination);
    let delivered = coordinator.deliver(&target, run_id, message_id, text).await;
    coordinator.release_target(&destination);
    let answer = delivered.map_err(|error| QueueError::Switch(Box::new(error)))?;
    match answer.as_ref() {
        BriefDeliveryDisposition::ReceiptOnly { cause } => {
            Ok(OpeningAnswer::ReceiptOnly(DriverError::shared(cause)))
        }
        BriefDeliveryDisposition::Unconfirmed { cause } => {
            Err(QueueError::Driver(DriverError::shared(cause)))
        }
        BriefDeliveryDisposition::Delivered => Ok(gateway.sent()),
        BriefDeliveryDisposition::Failed { cause } => Err(QueueError::Switch(Box::new(
            BriefDeliveryFailed(Arc::clone(cause)),
        ))),
    }
}

#[derive(Debug, thiserror::Error)]
#[error("the provider could not take the hand-over brief")]
struct BriefDeliveryFailed(#[source] BriefSendError);

/// Settle a confirmed delivery even if the run has no live driver or the switch write fails.
pub(crate) async fn finish_opening(
    session_id: SessionId,
    hand_over: Option<&RunHandOver>,
    carries_seed_or_brief: bool,
    started: Result<OpeningAnswer, QueueError>,
) -> Result<ExecutionPosture, Box<dyn Error + Send + Sync>> {
    let delivered = started.is_ok();
    let confirmed = matches!(started, Ok(OpeningAnswer::ReceiptOnly(_)));
    let after_send = |error: Box<dyn Error + Send + Sync>| -> Box<dyn Error + Send + Sync> {
        if confirmed || (carries_seed_or_brief && delivered) {
            Box::new(AfterDelivery(error))
        } else {
            error
        }
    };
    let settlement = if let Some(hand_over) = hand_over
        && !started
            .as_ref()
            .is_err_and(|error| DaemonStopRefusal::is_among_causes(error))
    {
        hand_over.settle(delivered).await.err()
    } else {
        None
    };
    match (started, settlement) {
        // Keep the typed driver error even when recording the switch failed too.
        (Ok(OpeningAnswer::ReceiptOnly(error)) | Err(QueueError::Driver(error)), cleanup) => {
            Err(after_send(match cleanup {
                Some(failure) => Box::new(CleanupFailures::new(
                    error,
                    vec![failure],
                    "settling the hand-over",
                )),
                None => Box::new(error),
            }))
        }
        (Err(error), Some(failure)) => Err(Box::new(CleanupFailures::new(
            error,
            vec![failure],
            "settling the hand-over",
        ))),
        (Ok(_), Some(error)) => Err(after_send(Box::new(error))),
        (Ok(OpeningAnswer::Started(Some(posture))), None) => Ok(posture),
        (Ok(OpeningAnswer::Started(None)), None) => Err(after_send(Box::new(QueueError::from(
            ProviderSessionError::NoPosture { session_id },
        )))),
        (Err(error), None) => Err(Box::new(error)),
    }
}
