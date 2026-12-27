//! Match a lead's waiting queue items with its provider's conversation at restart or stop.
//! A continue can send several messages under its first id. Each plan delivery has its own id.

use std::error::Error;

use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::queue::{PlanMessageKind, QueueItemId};
use sidekicks_contracts::run::state::RunState;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_provider::driver::contract::ProviderDriver;
use sidekicks_provider::driver::message_handing::PlanHandMoment;
use sidekicks_provider::driver::run_control::FindTakenMessagesParams;
use sidekicks_queue::delivery::QueueDelivery;
use sidekicks_session::queue_store::{QueueItemBody, QueueItemRecord};
use sidekicks_session::run::read::LiveRun;

/// The queue ids whose provider record can settle a pending delivery.
pub(crate) struct WaitingMessages {
    session_id: SessionId,
    run_id: RunId,
    messages: Vec<QueueItemId>,
    builds: Vec<QueueItemId>,
    seeds: Vec<QueueItemId>,
}

/// Recovery cannot leave an unanswered write to an in-memory hand that no
/// longer exists. Uncertain messages stay out of automatic delivery.
#[derive(Default)]
pub(crate) struct Receipts {
    /// Items the provider took.
    pub(crate) taken: Vec<QueueItemId>,
    /// Items whose record could not be read.
    pub(crate) unreadable: Vec<QueueItemId>,
}

impl WaitingMessages {
    /// A held continuation owns its own receipts. A seed can be in flight only at
    /// start, since admission commits with the run entering `running`.
    pub(crate) fn of(
        delivery: &QueueDelivery,
        live: &LiveRun,
        waiting: &[QueueItemRecord],
    ) -> Option<Self> {
        let (session_id, run_id) = (live.run.session_id, live.run_id);
        let held = delivery.held_continue_messages(session_id);
        let mut messages = Vec::new();
        let mut builds = Vec::new();
        let mut seeds = Vec::new();
        for item in waiting {
            if held.contains(&item.id) {
                continue;
            }
            match &item.body {
                QueueItemBody::Message(_) => messages.push(item.id),
                QueueItemBody::PlanMessage { plan_message, .. }
                    if item.target_run_id == Some(run_id) =>
                {
                    match plan_message.kind {
                        PlanMessageKind::Build => builds.push(item.id),
                        PlanMessageKind::Seed if live.run.state == RunState::Starting => {
                            seeds.push(item.id);
                        }
                        PlanMessageKind::Seed => {}
                    }
                }
                QueueItemBody::PlanMessage { .. }
                | QueueItemBody::Review { .. }
                | QueueItemBody::Compaction {} => {}
            }
        }
        (!messages.is_empty() || !builds.is_empty() || !seeds.is_empty()).then_some(Self {
            session_id,
            run_id,
            messages,
            builds,
            seeds,
        })
    }

    /// A continue, a build steer and a seed opening each need their own receipt.
    pub(crate) async fn read(
        self,
        driver: &dyn ProviderDriver,
        retry: Option<&QueueDelivery>,
    ) -> Receipts {
        let Self {
            session_id,
            run_id,
            messages,
            mut builds,
            seeds,
        } = self;
        if !builds.is_empty() && driver.message_handing().hands_plan_at == PlanHandMoment::AtTurnEnd
        {
            builds.clear();
        }
        let mut receipts = Receipts::default();
        let continuation = (!messages.is_empty()).then_some((messages, None));
        for (ids, kind) in continuation
            .into_iter()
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
            let result = driver
                .find_taken_messages(FindTakenMessagesParams {
                    session_id,
                    run_id: Some(run_id),
                    message_ids: ids.clone(),
                })
                .await;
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
                                    tracing::warn!(%session_id, %run_id, %error, "could not reserve a message retry");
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
                        error = &error as &(dyn Error + 'static),
                        "the provider could not confirm delivery of queued messages"
                    );
                    receipts.unreadable.extend(ids);
                }
            }
        }
        receipts
    }
}
