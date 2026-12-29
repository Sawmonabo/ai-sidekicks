//! Discussion uses the addressed conversation's ordinary queue. No actor can
//! turn a reply address into a new delegation or ask a parent to relay a message.

use std::sync::Arc;

use sidekicks_contracts::run::queue::{MessageContent, QueueItemId};
use sidekicks_contracts::run::state::RunState;
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_provider::driver::callback_tool::BridgeScope;
use sidekicks_provider::driver::contract::params_and_results::ObservedBinding;
use sidekicks_provider::outbound_text::OutboundTextOrigin;
use sidekicks_session::agent_tree::controls::ChildRunControlError;
use sidekicks_session::agent_tree::discussion::{Discussion, Participant, resolve_discussion};
use sidekicks_session::agents::entry::compose_agent_entry;
use sidekicks_session::queue_store::{BridgeTask, NewQueueItem, QueueItemBody, QueueMessageBody};
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::events::log_service::admission::AppendCancellation;
use sidekicks_store::events::session::read::session_read_bound;

use super::{AgentRunStart, BridgeMessage, BridgeRecipient, ChildFollowup, child_message};
use crate::error::QueueError;
use crate::read;
use crate::recorder::SendRoute;
use crate::refusals::queue_item_not_found;
use crate::send::{QueueSendItem, QueueSendMessage, SendDestination, SendTarget};
use crate::service::RunQueue;
use crate::service::receipts::SendKey;

mod idle;

impl RunQueue {
    /// Message-only discovery and delivery must agree about direct access. A
    /// provider can keep an interrupted helper at its own native callback.
    pub async fn accepts_discussion(&self, target: &Discussion) -> bool {
        if let Participant::Native(helper) = &target.participant
            && target.state == RunState::Completed
        {
            let Ok(driver) = self.providers.lookup(&target.agent.binding.provider_name) else {
                return false;
            };
            return driver.idle_helper(helper.clone()).await.is_some();
        }
        self.accepts_queue_input(target)
    }

    fn accepts_queue_input(&self, target: &Discussion) -> bool {
        let Ok(driver) = self.providers.lookup(&target.agent.binding.provider_name) else {
            return false;
        };
        !matches!(target.participant, Participant::Native(_))
            || (driver.can_steer_helper(target.run_id, OutboundTextOrigin::SystemNarration)
                && (!target.state.is_terminal()
                    || (target.state == RunState::Interrupted
                        && driver.has_held_helper(target.run_id))))
    }

    // Re-resolve under the session hold after preparation. Even a newer turn
    // of the same name must not take an input approved for another agent.
    pub(super) async fn check_discussion(&self, expected: &Discussion) -> Result<(), QueueError> {
        let session = expected.agent.session_id;
        let sender = expected.route.sender_run_id;
        let recipient = expected.route.recipient.clone();
        let bound = session_read_bound(&*self.read_damaged_from_sequence, &session, None);
        let current = self
            .pool
            .read(ReadLength::Short, move |reader| {
                let snapshot = reader.unchecked_transaction()?;
                resolve_discussion(&snapshot, session, bound, sender, &recipient)
                    .map_err(|error| QueueError::Child(Box::new(ChildRunControlError::Tree(error))))
            })
            .await?;
        if !current.is_some_and(|mut current| {
            // A payer landing updates the projection timestamp without changing the
            // recipient. Compare every binding and grant field, including an explicit pin.
            if current.agent.binding.provider_account_id.is_none() {
                current
                    .agent
                    .updated_at
                    .clone_from(&expected.agent.updated_at);
            }
            current.run_id == expected.run_id
                && current.route.same_address(&expected.route)
                && current.agent == expected.agent
                && current.participant == expected.participant
                && (current.state == expected.state
                    || (!current.state.is_terminal() && !expected.state.is_terminal()))
        }) {
            return Err(QueueError::Canceled);
        }
        Ok(())
    }

    /// One receipt follows a discussion message through a steer or another
    /// turn. A retry after its turn ends still returns the first receipt.
    pub async fn message_peer(
        &self,
        mut target: Box<Discussion>,
        message: BridgeMessage,
        scope: Option<Arc<BridgeScope>>,
        cancel: AppendCancellation,
    ) -> Result<QueueItemId, QueueError> {
        let session_id = target.agent.session_id;
        let run_id = target.run_id;
        let key = SendKey {
            id: message.key.clone(),
            digest: message.request_digest.clone(),
        };
        let hold = self.session_lock.hold_checked(session_id).await?;
        if let Some(id) = self.discussion_receipt(&target, &key).await? {
            return Ok(id);
        }
        QueueError::check_admission(Some(&cancel))?;
        self.refuse_unchangeable(session_id).await?;
        if matches!(target.participant, Participant::Direct)
            && target.state.is_terminal()
            && target.state != RunState::Interrupted
        {
            // The original run supplies parentage. Its sender can
            // be a different sibling. Dispatch reacquires the hold and
            // repeats the relationship, grant, limit and receipt checks.
            drop(hold);
            let (_, item) = self
                .dispatch(
                    AgentRunStart::Bridge {
                        session_id,
                        caller: target.route.sender_run_id,
                        recipient: BridgeRecipient::Open(target.agent.agent_id),
                        message,
                        task: BridgeTask::default(),
                        scope,
                        cancel,
                    },
                    Some(ChildFollowup {
                        steer: None,
                        previous: run_id,
                        discussion: Some(target),
                        release: None,
                        helper: None,
                        replaces: None,
                    }),
                )
                .await?;
            return Ok(item.id);
        }
        self.check_discussion(&target).await?;
        let cancel = if let Some(scope) = scope {
            let entry = compose_agent_entry(target.agent.clone(), ObservedBinding::default());
            let (cancel, grant) =
                scope.guard(&self.providers, &entry, Some(session_id), None, cancel)?;
            target.route.grant = Some(Box::new(grant));
            cancel
        } else {
            cancel
        };
        if matches!(target.participant, Participant::Native(_))
            && target.state == RunState::Completed
        {
            drop(hold);
            return self
                .message_idle_helper(*target, key, message.content, cancel)
                .await;
        }
        if !self.accepts_queue_input(&target) {
            return Err(QueueError::Canceled);
        }
        if let Participant::Lead = target.participant {
            self.lost_folders
                .refuse_lost_folder(session_id, None)
                .await?;
            let current = self.admission.work_target(session_id).await?;
            if current.provider != target.agent.binding.provider_name {
                return Err(QueueError::Canceled);
            }
            let provider_account_id = current.launch.provider_account_id;
            let mut body = QueueMessageBody::words(message.content);
            body.agent_message = Some(Box::new(target.route));
            let message = QueueSendMessage {
                item_id: QueueItemId::try_from(mint_uuid_v7())
                    .expect("a minted UUID is an item id"),
                destination: SendDestination::Addressed(provider_account_id),
                run_config: self.admission.lead_run_config(session_id).await?,
                body,
                client_idempotency_key: key,
            };
            let written = self
                .sends
                .send(
                    &hold,
                    QueueSendItem::Message {
                        message,
                        device_id: None,
                    },
                    Some(SendTarget::Guarded(cancel)),
                )
                .await?;
            return Ok(written.item.id);
        }
        let item = discussion_item(&target, key, message.content);
        let attempted = item.id;
        let interrupted = target.state == RunState::Interrupted;
        let route = if interrupted {
            SendRoute::InterruptedChild
        } else {
            SendRoute::LiveRun
        };
        let saved = self
            .sends
            .send_child(&hold, item, None, route, None, Some(cancel))
            .await?;
        if saved.id != attempted || self.admission.reached_limit(session_id).await?.is_some() {
            return Ok(saved.id);
        }
        if interrupted {
            self.lifecycle.settle_ended_run(session_id, run_id);
        } else if read::run_state(&self.pool, run_id)
            .await?
            .is_some_and(|state| !matches!(state, RunState::Queued | RunState::Starting))
        {
            self.delivery.accept_send(&hold, &saved, run_id).await?;
        }
        Ok(saved.id)
    }

    async fn discussion_receipt(
        &self,
        target: &Discussion,
        key: &SendKey,
    ) -> Result<Option<QueueItemId>, QueueError> {
        let child = !matches!(target.participant, Participant::Lead);
        let Some(item) = key
            .read_for(&self.pool, target.agent.session_id, child)
            .await?
        else {
            return Ok(None);
        };
        if item.device_id.is_some()
            || item
                .body
                .as_message()
                .and_then(|body| body.agent_message.as_deref())
                .is_none_or(|route| !route.same_address(&target.route))
        {
            return Err(queue_item_not_found(item.id).into());
        }
        Ok(Some(item.id))
    }
}

fn discussion_item(target: &Discussion, key: SendKey, content: MessageContent) -> NewQueueItem {
    let mut item = child_message(
        target.agent.session_id,
        target.run_id,
        target.route.recipient.clone(),
        content,
        key,
        None,
        None,
    );
    if let QueueItemBody::Message(body) = &mut item.body {
        body.agent_message = Some(Box::new(target.route.clone()));
    }
    item
}
