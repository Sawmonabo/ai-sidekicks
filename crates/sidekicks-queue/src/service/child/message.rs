//! Discussion uses the addressed conversation's ordinary queue. No actor can
//! turn a reply address into a new delegation or ask a parent to relay a message.

use std::sync::Arc;

use sidekicks_contracts::run::queue::QueueItemId;
use sidekicks_contracts::run::state::RunState;
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_provider::driver::callback_tool::BridgeScope;
use sidekicks_provider::driver::contract::params_and_results::ObservedBinding;
use sidekicks_session::agent_tree::controls::ChildRunControlError;
use sidekicks_session::agent_tree::discussion::{Discussion, Participant, resolve_discussion};
use sidekicks_session::agents::entry::compose_agent_entry;
use sidekicks_session::queue_store::{BridgeTask, QueueItemBody, QueueMessageBody};
use sidekicks_session::run::read::read_run_through;
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::events::log_service::admission::AppendCancellation;
use sidekicks_store::events::session::read::session_read_bound;

use super::{AgentRunStart, BridgeMessage, BridgeRecipient, ChildFollowup, child_message};
use crate::error::QueueError;
use crate::recorder::SendRoute;
use crate::refusals::queue_item_not_found;
use crate::send::{QueueSendItem, QueueSendMessage, SendTarget};
use crate::service::RunQueue;
use crate::service::receipts::SendKey;

impl RunQueue {
    /// Message-only discovery and delivery must agree about direct access. A
    /// provider can keep an interrupted helper at its own native callback.
    pub fn accepts_discussion(&self, target: &Discussion) -> bool {
        let Ok(driver) = self.providers.lookup(&target.agent.binding.provider_name) else {
            return false;
        };
        target.participant != Participant::Native
            || (!driver.needs_helper_followup(target.run_id)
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
        if !current.is_some_and(|current| {
            current.run_id == expected.run_id
                && current.route == expected.route
                && current.agent == expected.agent
                && current.participant == expected.participant
                && current.state.is_terminal() == expected.state.is_terminal()
                && self.accepts_discussion(&current)
        }) {
            return Err(QueueError::Canceled);
        }
        Ok(())
    }

    /// One receipt follows a discussion message through a steer or another
    /// turn. A retry after its turn ends still returns the first receipt.
    pub async fn message_peer(
        &self,
        target: Discussion,
        message: BridgeMessage,
        scope: Option<Arc<BridgeScope>>,
        cancel: AppendCancellation,
    ) -> Result<QueueItemId, QueueError> {
        let session_id = target.agent.session_id;
        let run_id = target.run_id;
        let lead = matches!(target.participant, Participant::Lead(_));
        let key = SendKey {
            id: message.key.clone(),
            digest: message.request_digest.clone(),
        };
        let hold = self.session_lock.hold_checked(session_id).await?;
        if let Some(item) = key.read_for(&self.pool, session_id, !lead).await? {
            if item.device_id.is_some()
                || item
                    .body
                    .as_message()
                    .and_then(|body| body.agent_message.as_deref())
                    != Some(&target.route)
            {
                return Err(queue_item_not_found(item.id).into());
            }
            return Ok(item.id);
        }
        QueueError::check_admission(Some(&cancel))?;
        self.refuse_unchangeable(session_id).await?;
        if matches!(target.participant, Participant::Direct(_))
            && target.state.is_terminal()
            && target.state != RunState::Interrupted
        {
            // The original run supplies parentage and payer. Its sender can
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
                        previous: run_id,
                        discussion: Some(Box::new(target)),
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
            let entry = compose_agent_entry(target.agent, ObservedBinding::default());
            scope.guard(&self.providers, &entry, cancel)?
        } else {
            cancel
        };
        if let Participant::Lead(provider_account_id) = target.participant {
            self.lost_folders
                .refuse_lost_folder(session_id, None)
                .await?;
            let mut body = QueueMessageBody::words(message.content);
            body.agent_message = Some(Box::new(target.route));
            let message = QueueSendMessage {
                mentions: Vec::new(),
                item_id: QueueItemId::try_from(mint_uuid_v7())
                    .expect("a minted UUID is an item id"),
                provider_account_id,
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
                    Some(SendTarget::Discussion(cancel)),
                )
                .await?;
            return Ok(written.item.id);
        }
        let mut item = child_message(
            session_id,
            run_id,
            target.route.recipient.clone(),
            message.content,
            key,
            None,
            None,
        );
        if let QueueItemBody::Message(body) = &mut item.body {
            body.agent_message = Some(Box::new(target.route));
        }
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
        } else if read_run_through::<QueueError>(&self.pool, run_id)
            .await?
            .is_some_and(|run| !matches!(run.state, RunState::Queued | RunState::Starting))
        {
            self.delivery.accept_send(&hold, &saved, run_id).await?;
        }
        Ok(saved.id)
    }
}
