//! A delivery tests build over their own test store and provider sessions, with no provider
//! process, no run being started and no interrupted run to continue, and the hand a send into a
//! live run makes.

use std::sync::Arc;

use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::queue::QueueItemId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_provider::driver::registry::ProviderRegistry;
use sidekicks_provider::driver::test_registry::NothingServed;
use sidekicks_provider::process_identity::ProcessStandIn;
use sidekicks_session::queue_store::QueueItemRecord;
use sidekicks_store::database::connection::read_pool::DatabaseReadPool;
use sidekicks_store::database::writer::DatabaseWriter;
use sidekicks_store::events::log_service::EventLogService;

use crate::changes::QueueChangeSignals;
use crate::delivery::{
    DeliveryError, HeldLeadContinuation, InterruptedRunContinuation, OpeningMessages,
    QueueDelivery, QueueDeliveryDeps,
};
use crate::provider_session::ProviderSessions;
use crate::recorder::{QueueRecorder, QueueRecorderDeps};
use crate::session_lock::QueueSessionLock;

/// No run is being started, so no waiting message opens one and none is reserved.
struct NoOpenings;

impl OpeningMessages for NoOpenings {
    fn is_opening(&self, _item: &QueueItemRecord) -> bool {
        false
    }

    fn take_reserved(&self, _run_id: RunId) -> Option<QueueItemId> {
        None
    }
}

/// No run rests interrupted for a continue.
struct NoContinuation;

impl InterruptedRunContinuation for NoContinuation {
    fn spend_allows_hand(
        &self,
        _session_id: SessionId,
    ) -> futures::future::BoxFuture<'_, Result<bool, crate::error::QueueError>> {
        Box::pin(async { Ok(true) })
    }

    fn continue_interrupted_run(&self, _session_id: SessionId, _run_id: RunId) {}
}

impl HeldLeadContinuation for NoContinuation {
    fn continue_held_lead(&self, _session_id: SessionId, _helper_run_id: RunId) {}
}

/// A delivery reading through `pool`, recording each outcome in `event_log` and `writer`, finding
/// each run's driver in `providers` and opening a paused run's session through `provider_sessions`,
/// which the caller keeps alive, while no session runs a provider process.
pub fn test_delivery(
    pool: Arc<DatabaseReadPool>,
    event_log: Arc<EventLogService>,
    writer: Arc<DatabaseWriter>,
    providers: Arc<ProviderRegistry>,
    provider_sessions: &Arc<ProviderSessions>,
) -> QueueDelivery {
    QueueDelivery::new(test_delivery_deps(
        pool,
        event_log,
        writer,
        providers,
        provider_sessions,
    ))
}

/// What [`test_delivery`] builds its delivery on, for the queue's own tests to replace the
/// stand-ins they steer.
pub(crate) fn test_delivery_deps(
    pool: Arc<DatabaseReadPool>,
    event_log: Arc<EventLogService>,
    writer: Arc<DatabaseWriter>,
    providers: Arc<ProviderRegistry>,
    provider_sessions: &Arc<ProviderSessions>,
) -> QueueDeliveryDeps {
    let recorder = Arc::new(QueueRecorder::new(QueueRecorderDeps {
        event_log,
        writer,
        signals: Arc::new(QueueChangeSignals::new()),
    }));
    QueueDeliveryDeps {
        pool,
        recorder,
        providers,
        session_lock: Arc::new(QueueSessionLock::new()),
        processes: Arc::new(ProcessStandIn::default()),
        openings: Arc::new(NoOpenings),
        continuation: Arc::new(NoContinuation),
        held_lead_continuation: Arc::new(NoContinuation),
        provider_sessions: Arc::downgrade(provider_sessions),
        attachments: Arc::new(NothingServed),
    }
}

/// Hands `run_id` of `session_id` every lead message waiting for it not yet handed, as a send into
/// the live run does, under the session's queue lock, and waits until the hands reached its
/// driver. Fails as the hand does.
pub async fn hand_waiting_messages(
    delivery: &QueueDelivery,
    session_id: SessionId,
    run_id: RunId,
) -> Result<(), DeliveryError> {
    {
        let hold = delivery
            .shared
            .deps
            .session_lock
            .hold_session(session_id)
            .await;
        delivery.hand_waiting(&hold, run_id).await?;
    }
    delivery.settle(session_id).await;
    Ok(())
}
