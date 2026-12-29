//! Match waiting queue items with their provider conversation at restart or stop.
//! A continue can send several messages under its first id. Each plan delivery has its own id.

use std::error::Error;

use sidekicks_contracts::run::queue::{PlanMessageKind, QueueItemId};
use sidekicks_contracts::run::state::RunState;
use sidekicks_ipc::redaction::RedactedError;
use sidekicks_provider::driver::contract::ProviderDriver;
use sidekicks_provider::driver::message_handing::PlanHandMoment;
use sidekicks_queue::delivery::QueueDelivery;
use sidekicks_queue::provider_session::held_run_continue::HeldContinueMessages;
use sidekicks_session::queue_store::{QueueItemBody, QueueItemRecord};
use sidekicks_session::run::engine::settle::WaitingReceipts;
use sidekicks_session::run::pause::find_run_receipts;
use sidekicks_session::run::read::{LiveRun, SessionRun};
use sidekicks_store::database::connection::read_pool::DatabaseReadPool;

/// The queue ids whose provider record can settle a pending delivery.
pub(crate) struct WaitingMessages {
    /// The session and run the provider should have received the inputs on.
    pub(crate) target: SessionRun,
    messages: Vec<QueueItemId>,
    relays: Vec<QueueItemId>,
    builds: Vec<QueueItemId>,
    seeds: Vec<QueueItemId>,
}

impl WaitingMessages {
    fn new(target: SessionRun) -> Self {
        Self {
            target,
            messages: Vec::new(),
            relays: Vec::new(),
            builds: Vec::new(),
            seeds: Vec::new(),
        }
    }

    // A relay needs the receiving run's exact binding. Ordinary lead input
    // can span turns and must remain readable even if that binding is missing.
    fn add_message(&mut self, item: &QueueItemRecord) {
        if item.relay().is_some() {
            self.relays.push(item.id);
        } else {
            self.messages.push(item.id);
        }
    }

    /// Outstanding helper writes already exclude held and unsent items.
    /// Their physical recipient can have ended before the receipt arrived.
    pub(crate) fn dispatched(target: SessionRun, writes: &[QueueItemRecord]) -> Self {
        let mut pending = Self::new(target);
        for item in writes {
            pending.add_message(item);
        }
        pending
    }

    /// A held continuation owns its own receipts. A seed can be in flight only at
    /// start, since admission commits with the run entering `running`.
    pub(crate) fn of(
        held: &HeldContinueMessages,
        live: &LiveRun,
        waiting: &[QueueItemRecord],
    ) -> Option<Self> {
        let (session_id, run_id) = (live.run.session_id, live.run_id);
        let mut pending = Self::new(SessionRun { session_id, run_id });
        for item in waiting {
            if held.contains(&item.id) {
                continue;
            }
            match &item.body {
                QueueItemBody::Message(_) => pending.add_message(item),
                QueueItemBody::PlanMessage { plan_message, .. }
                    if item.target_run_id == Some(run_id) =>
                {
                    match plan_message.kind {
                        PlanMessageKind::Build => pending.builds.push(item.id),
                        PlanMessageKind::Seed if live.run.state == RunState::Starting => {
                            pending.seeds.push(item.id);
                        }
                        PlanMessageKind::Seed => {}
                    }
                }
                QueueItemBody::PlanMessage { .. }
                | QueueItemBody::Review { .. }
                | QueueItemBody::Compaction {} => {}
            }
        }
        (!pending.messages.is_empty()
            || !pending.relays.is_empty()
            || !pending.builds.is_empty()
            || !pending.seeds.is_empty())
        .then_some(pending)
    }

    /// The driver was unavailable. It cannot prove that any handoff failed.
    pub(crate) fn unreadable(self) -> WaitingReceipts {
        WaitingReceipts {
            taken: Vec::new(),
            unreadable: self
                .messages
                .into_iter()
                .chain(self.relays)
                .chain(self.builds)
                .chain(self.seeds)
                .collect(),
        }
    }

    /// A continue, a build steer and a seed opening each need their own receipt.
    pub(crate) async fn read(
        self,
        reads: &DatabaseReadPool,
        driver: &dyn ProviderDriver,
        retry: Option<&QueueDelivery>,
    ) -> WaitingReceipts {
        let Self {
            target: SessionRun { session_id, run_id },
            messages,
            relays,
            mut builds,
            seeds,
        } = self;
        if !builds.is_empty() && driver.message_handing().hands_plan_at == PlanHandMoment::AtTurnEnd
        {
            builds.clear();
        }
        let mut receipts = WaitingReceipts::default();
        // The driver resolves each logical id to its original physical opener,
        // including when a continue carried both ordinary input and relays.
        for (ids, kind) in [messages, relays]
            .into_iter()
            .filter(|ids| !ids.is_empty())
            .map(|ids| (ids, None))
            .chain(
                builds
                    .into_iter()
                    .map(|id| (vec![id], Some(PlanMessageKind::Build))),
            )
            .chain(
                seeds
                    .into_iter()
                    .map(|id| (vec![id], Some(PlanMessageKind::Seed))),
            )
        {
            let result = find_run_receipts(reads, driver, session_id, run_id, ids.clone()).await;
            match result {
                Ok(found) => {
                    for id in ids {
                        if found.taken.contains(&id) {
                            receipts.taken.push(id);
                        } else if found.unreadable.contains(&id)
                            || kind == Some(PlanMessageKind::Seed)
                        {
                            receipts.unreadable.push(id);
                        } else if let Some(delivery) = retry {
                            match delivery.allow_delivery_retry(session_id, id).await {
                                Ok(true) => {}
                                Ok(false) => receipts.unreadable.push(id),
                                Err(error) => {
                                    let error = RedactedError::new(&error);
                                    tracing::warn!(
                                        %session_id, %run_id,
                                        error = &error as &(dyn Error + 'static),
                                        "could not reserve a message retry"
                                    );
                                    receipts.unreadable.push(id);
                                }
                            }
                        }
                    }
                }
                Err(error) => {
                    tracing::warn!(
                        %session_id,
                        %run_id,
                        error = &RedactedError::new(&error) as &(dyn Error + 'static),
                        "the provider could not confirm delivery of queued messages"
                    );
                    receipts.unreadable.extend(ids);
                }
            }
        }
        receipts
    }
}
