//! The agent's binding at a run boundary, including a move awaiting its first delivery.

use std::error::Error;
use std::sync::{Arc, Mutex, OnceLock};

use futures::FutureExt as _;
use futures::future::BoxFuture;
use sidekicks_contracts::agent::definition::AgentId;
use sidekicks_contracts::agent::provider_binding::SwitchId;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::provider::driver::capabilities::ExecutionPosture;
use sidekicks_contracts::run::queue::MessageText;
use sidekicks_provider::driver::contract::ProviderDriver;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::contract::params_and_results::{RunOpeningItem, StartRunParams};
use sidekicks_provider::driver::run_control::FindTakenMessagesParams;
use sidekicks_provider::hand_over::brief::delivery::{
    BriefDeliveryCoordinator, BriefDeliveryDisposition, BriefSendError, BriefSendOutcome,
    BriefTargetGateway, BriefTurn,
};
use sidekicks_provider::hand_over::brief::frame::ComposedBrief;
use sidekicks_provider::run::posture::RunDelivery;
use sidekicks_session::agents::projection::read_agent_row;
use sidekicks_session::run::agent::SessionLead;
use sidekicks_std::keyed_lock::{KeyHold, KeyedLock};
use sidekicks_std::mutex_lock::lock;
use sidekicks_store::database::connection::read_pool::{DatabaseReadPool, ReadLength};

use crate::error::QueueError;
use crate::provider_session::ProviderSessions;
use crate::provider_session::errors::ProviderSessionError;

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

// Each gateway owns one run start, including the files and skills on the original message.
struct OpeningGateway {
    driver: Arc<dyn ProviderDriver>,
    sessions: Arc<ProviderSessions>,
    // Keep the exact attempt until the provider confirms whether it landed.
    params: Mutex<StartRunParams>,
}

/// Resolve after opening the destination. A retry after an unanswered send must
/// also use the current posture. Refuse a stopped session or a run that ended.
pub(crate) fn prepare_delivery(
    sessions: &ProviderSessions,
    params: &mut StartRunParams,
) -> Result<RunDelivery, ProviderSessionError> {
    let session_id = params.opening.session_id;
    sessions.refuse_stopping(session_id)?;
    let posture = sessions.posture_for_delivery(session_id, params.run_id)?;
    params.delivery = Some(posture.clone());
    Ok(posture)
}

impl BriefTargetGateway for OpeningGateway {
    fn send_brief_turn(&self, turn: BriefTurn) -> BoxFuture<'_, BriefSendOutcome> {
        async move {
            let mut params = {
                let mut params = lock(&self.params);
                if let Err(error) = prepare_delivery(&self.sessions, &mut params) {
                    return BriefSendOutcome::NotSent(Arc::new(error));
                }
                params.clone()
            };
            let RunOpeningItem::Message { content, .. } = &mut params.opening.item else {
                unreachable!("admission leaves reviews queued behind a separate brief turn");
            };
            *content = match MessageText::new(turn.brief.text) {
                Ok(text) => text,
                Err(error) => return BriefSendOutcome::NotSent(Arc::new(error)),
            };
            params.origin = turn.brief.origin;
            match self.driver.start_run(params).await {
                Ok(()) => BriefSendOutcome::Sent,
                Err(error @ DriverError::Unanswered(_)) => {
                    BriefSendOutcome::Uncertain(Arc::new(error))
                }
                Err(error) => BriefSendOutcome::NotSent(Arc::new(error)),
            }
        }
        .boxed()
    }

    fn find_brief(&self, turn: &BriefTurn) -> BoxFuture<'_, Result<bool, BriefSendError>> {
        let message_id = turn.message_id;
        let request = FindTakenMessagesParams {
            session_id: lock(&self.params).opening.session_id,
            run_id: turn.run_id,
            message_ids: vec![message_id],
        };
        async move {
            let found = self
                .driver
                .find_taken_messages(request)
                .await
                .map_err(|error| Arc::new(error) as BriefSendError)?;
            Ok(found.taken.contains(&message_id))
        }
        .boxed()
    }
}

/// Starts the first turn with the person's words appended when present, looking up an
/// uncertain delivery before another send. Fails if the driver cannot deliver the turn.
pub(crate) async fn deliver_brief(
    brief: &ComposedBrief,
    driver: Arc<dyn ProviderDriver>,
    sessions: Arc<ProviderSessions>,
    params: StartRunParams,
) -> Result<ExecutionPosture, QueueError> {
    let text = match &params.opening.item {
        RunOpeningItem::Message { content, .. } if !content.as_str().is_empty() => {
            brief.with_persons_message(content.as_str())
        }
        RunOpeningItem::Message { .. } | RunOpeningItem::Review { .. } => brief.text.clone(),
    };
    let session_id = params.opening.session_id;
    let run_id = params.run_id;
    let message_id = params.opening.message_id;
    let destination = params.opening.binding_id.as_str().to_owned();
    let gateway = Arc::new(OpeningGateway {
        driver,
        sessions,
        params: Mutex::new(params),
    });
    let coordinator = BriefDeliveryCoordinator::new(gateway.clone());
    let target = coordinator.establish_target(&destination);
    let delivered = coordinator.deliver(&target, run_id, message_id, text).await;
    coordinator.release_target(&destination);
    let answer = delivered.map_err(|error| QueueError::Switch(Box::new(error)))?;
    match answer.as_ref() {
        BriefDeliveryDisposition::Delivered => Ok(lock(&gateway.params)
            .delivery
            .as_ref()
            .and_then(RunDelivery::sent)
            .ok_or(ProviderSessionError::NoPosture { session_id })?),
        BriefDeliveryDisposition::Failed { cause } => Err(QueueError::Switch(Box::new(
            BriefDeliveryFailed(Arc::clone(cause)),
        ))),
    }
}

#[derive(Debug, thiserror::Error)]
#[error("the provider could not take the hand-over brief")]
struct BriefDeliveryFailed(#[source] BriefSendError);
