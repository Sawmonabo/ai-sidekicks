//! A session's agents at open and one changed agent per emission, including pending switches
//! whose writes never enter the event log.

use std::collections::HashMap;
use std::error::Error;
use std::sync::{Arc, Mutex};

use futures::FutureExt as _;
use futures::future::BoxFuture;
use sidekicks_contracts::agent::definition::AgentId;
use sidekicks_contracts::agent::methods::{
    AgentSubscribe, AgentSubscribeEntry, AgentSubscribeRequest, AgentSubscribeResponse,
};
use sidekicks_contracts::jsonrpc::streaming::SubscriptionId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_ipc::not_found::session::session_not_found;
use sidekicks_ipc::registry::{
    HandlerContext, HandlerError, MethodRegistryBuilder, RegistrationError,
};
use sidekicks_ipc::stream::feed::{Feed, SendGate};
use sidekicks_provider::driver::ports::BindingReportListener;
use sidekicks_provider::driver::registry::ProviderRegistry;
use sidekicks_session::agents::entry::compose_agent_entry;
use sidekicks_session::agents::projection::read_session_agents;
use sidekicks_session::directory::lookups::session_exists;
use sidekicks_std::mutex_lock::lock;
use sidekicks_store::database::connection::read_pool::{DatabaseReadPool, ReadLength};
use sidekicks_store::events::log_service::EventLogService;
use tokio::sync::watch;

use crate::orchestration::provider_switch::ProviderSwitches;

/// The wakeups for pending writes and live provider reports that have no event.
#[derive(Clone, Default)]
pub(crate) struct AgentRowChanges {
    counts: Arc<Mutex<HashMap<SessionId, watch::Sender<u64>>>>,
}

impl BindingReportListener for AgentRowChanges {
    fn binding_changed(&self, session_id: SessionId) {
        self.raise(session_id);
    }
}

impl AgentRowChanges {
    /// Wakes readers after a write commits. An unfollowed session holds no count.
    pub(crate) fn raise(&self, session_id: SessionId) {
        if let Some(count) = lock(&self.counts).get(&session_id) {
            count.send_modify(|value| *value += 1);
        }
    }

    fn follow(&self, session_id: SessionId) -> watch::Receiver<u64> {
        lock(&self.counts)
            .entry(session_id)
            .or_insert_with(|| watch::Sender::new(0))
            .subscribe()
    }
}

/// One subscriber's last sent agent entries and the signals that can change them.
pub(crate) struct AgentFeed {
    session_id: SessionId,
    pool: Arc<DatabaseReadPool>,
    providers: Arc<ProviderRegistry>,
    changes: AgentRowChanges,
    events: watch::Receiver<u64>,
    pending: Option<watch::Receiver<u64>>,
    sent: HashMap<AgentId, AgentSubscribeEntry>,
    // One read in join order, replaced on a newer wakeup even when the reader falls behind.
    snapshot: std::vec::IntoIter<AgentSubscribeEntry>,
}

impl Drop for AgentFeed {
    fn drop(&mut self) {
        let mut counts = lock(&self.changes.counts);
        drop(self.pending.take());
        if counts
            .get(&self.session_id)
            .is_some_and(|count| count.receiver_count() == 0)
        {
            counts.remove(&self.session_id);
        }
    }
}

/// Registers the agents stream. A session with no directory row opens no stream.
pub(crate) fn register_agent_subscribe(
    registry: &mut MethodRegistryBuilder,
    switches: &Arc<ProviderSwitches>,
    log: &Arc<EventLogService>,
) -> Result<(), RegistrationError> {
    let switches = Arc::clone(switches);
    let log = Arc::clone(log);
    registry.register_subscription::<AgentSubscribe, _>(
        move |request: AgentSubscribeRequest,
              _context: HandlerContext,
              subscription_id: SubscriptionId| {
            let session_id = request.session_id;
            let switches = Arc::clone(&switches);
            let events = log.change_count(&session_id);
            async move {
                let (agents, feed) = AgentFeed::open(&switches, session_id, events).await?;
                let feed: Box<dyn Feed<Emission = AgentSubscribeEntry>> = Box::new(feed);
                Ok((
                    AgentSubscribeResponse {
                        subscription_id,
                        agents,
                    },
                    feed,
                ))
            }
            .boxed()
        },
    )
}

impl AgentFeed {
    /// Follows both change counts before reading, so a commit during the opening read wakes
    /// the feed. Refuses an unknown session before opening the subscription.
    pub(crate) async fn open(
        switches: &ProviderSwitches,
        session_id: SessionId,
        events: watch::Receiver<u64>,
    ) -> Result<(Vec<AgentSubscribeEntry>, Self), HandlerError> {
        let mut feed = Self {
            session_id,
            pool: Arc::clone(&switches.pool),
            providers: Arc::clone(&switches.providers),
            changes: switches.agent_changes.clone(),
            events,
            pending: Some(switches.agent_changes.follow(session_id)),
            sent: HashMap::new(),
            snapshot: Vec::new().into_iter(),
        };
        let agents = feed
            .read_agents()
            .await?
            .ok_or_else(|| session_not_found(&session_id))?;
        feed.sent
            .extend(agents.iter().map(|agent| (agent.agent_id, agent.clone())));
        Ok((agents, feed))
    }

    async fn read_agents(&self) -> Result<Option<Vec<AgentSubscribeEntry>>, HandlerError> {
        let session_id = self.session_id;
        let rows = self
            .pool
            .read(ReadLength::Short, move |reader| {
                if !session_exists(reader, &session_id)? {
                    return Ok::<_, Box<dyn Error + Send + Sync>>(None);
                }
                Ok(Some(read_session_agents(reader, &session_id)?))
            })
            .await
            .map_err(HandlerError::Internal)?;
        Ok(rows.map(|rows| {
            // The lead joins first and owns the live provider session. No helper inherits
            // observations merely because it runs on the same provider.
            let mut observed = rows
                .first()
                .and_then(|lead| {
                    self.providers.drivers().find_map(|(provider, driver)| {
                        (provider == &lead.binding.provider_name).then(|| {
                            driver.observed_binding_for(&session_id, lead.binding.model_id.as_str())
                        })
                    })
                })
                .unwrap_or_default();
            rows.into_iter()
                .map(|row| compose_agent_entry(row, std::mem::take(&mut observed)))
                .collect()
        }))
    }
}

impl Feed for AgentFeed {
    type Emission = AgentSubscribeEntry;

    fn next<'a>(
        &'a mut self,
        gate: &'a dyn SendGate,
    ) -> BoxFuture<'a, Result<Option<Self::Emission>, HandlerError>> {
        async move {
            loop {
                let pending = self
                    .pending
                    .as_mut()
                    .expect("the feed still holds its count");
                if self.snapshot.len() == 0 {
                    let changed = tokio::select! {
                        changed = self.events.changed() => changed,
                        changed = pending.changed() => changed,
                    };
                    if changed.is_err() {
                        return Ok(None);
                    }
                }
                if gate.ready().await.is_err() {
                    return Ok(None);
                }
                if self.snapshot.len() == 0
                    || self.events.has_changed().unwrap_or(true)
                    || pending.has_changed().unwrap_or(true)
                {
                    self.events.mark_unchanged();
                    pending.mark_unchanged();
                    let Some(entries) = self.read_agents().await? else {
                        return Ok(None);
                    };
                    self.snapshot = entries.into_iter();
                }
                for entry in self.snapshot.by_ref() {
                    if self.sent.get(&entry.agent_id) != Some(&entry) {
                        self.sent.insert(entry.agent_id, entry.clone());
                        return Ok(Some(entry));
                    }
                }
            }
        }
        .boxed()
    }
}
