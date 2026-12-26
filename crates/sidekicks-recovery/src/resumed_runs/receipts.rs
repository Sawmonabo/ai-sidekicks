//! Match a lead's waiting queue items with its provider's conversation at restart or stop.
//! A continue can send several messages under its first id. Each build steer has its own id.

use std::error::Error;

use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::queue::{PlanMessageKind, QueueItemId};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_provider::driver::contract::ProviderDriver;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::message_handing::PlanHandMoment;
use sidekicks_provider::driver::run_control::FindTakenMessagesParams;
use sidekicks_queue::delivery::QueueDelivery;
use sidekicks_session::queue_store::{QueueItemBody, QueueItemRecord};

/// The queue ids whose provider record can settle a pending delivery.
pub(crate) struct WaitingMessages {
    session_id: SessionId,
    run_id: RunId,
    messages: Vec<QueueItemId>,
    builds: Vec<QueueItemId>,
}

/// An unanswered continue waits for its next settle. A build steer has no surviving hand
/// after restart, so a failed lookup must keep that item out of automatic delivery.
#[derive(Default)]
pub(crate) struct Receipts {
    /// Items the provider took.
    pub(crate) taken: Vec<QueueItemId>,
    /// Items whose record could not be read.
    pub(crate) unreadable: Vec<QueueItemId>,
}

impl WaitingMessages {
    /// Selects the same messages as a continue and the build instructions addressed to this
    /// run. A held continuation owns its own receipts.
    pub(crate) fn of(
        delivery: &QueueDelivery,
        session_id: SessionId,
        run_id: RunId,
        waiting: Vec<QueueItemRecord>,
    ) -> Option<Self> {
        let held = delivery.held_continue_messages(session_id);
        let mut messages = Vec::new();
        let mut builds = Vec::new();
        for item in waiting {
            if held.contains(&item.id) {
                continue;
            }
            match item.body {
                QueueItemBody::Message(_) => messages.push(item.id),
                QueueItemBody::PlanMessage { plan_message, .. }
                    if plan_message.kind == PlanMessageKind::Build
                        && item.target_run_id == Some(run_id) =>
                {
                    builds.push(item.id);
                }
                QueueItemBody::PlanMessage { .. }
                | QueueItemBody::Review { .. }
                | QueueItemBody::Compaction {} => {}
            }
        }
        (!messages.is_empty() || !builds.is_empty()).then_some(Self {
            session_id,
            run_id,
            messages,
            builds,
        })
    }

    /// Checks each possible write separately. A record of a continue proves nothing about a
    /// build instruction that might still be waiting behind it.
    pub(crate) async fn read(self, driver: &dyn ProviderDriver) -> Receipts {
        let Self {
            session_id,
            run_id,
            messages,
            mut builds,
        } = self;
        if !builds.is_empty() && driver.message_handing().hands_plan_at == PlanHandMoment::AtTurnEnd
        {
            builds.clear();
        }
        let mut receipts = Receipts::default();
        let continuation = (!messages.is_empty()).then_some((messages, false));
        for (ids, is_build) in continuation
            .into_iter()
            .chain(builds.into_iter().map(|id| (vec![id], true)))
        {
            let result = driver
                .find_taken_messages(FindTakenMessagesParams {
                    session_id,
                    run_id,
                    message_ids: ids.clone(),
                })
                .await;
            match result {
                Ok(found) => receipts.taken.extend(found.taken),
                Err(error) => {
                    tracing::warn!(
                        %session_id,
                        %run_id,
                        error = &error as &(dyn Error + 'static),
                        "the provider could not confirm delivery of queued messages"
                    );
                    if is_build || !matches!(error, DriverError::Unanswered(_)) {
                        receipts.unreadable.extend(ids);
                    }
                }
            }
        }
        receipts
    }
}
