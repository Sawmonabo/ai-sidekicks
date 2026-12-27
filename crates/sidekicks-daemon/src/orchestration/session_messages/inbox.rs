//! An inbox belongs to the hosted session across changes of its lead, account or process.

use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};

use futures::stream::{FuturesUnordered, StreamExt as _};
use sidekicks_contracts::run::queue::QueueItemId;
use sidekicks_contracts::session::controls::methods::PermissionLevel;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::messaging::SessionMessageState;
use sidekicks_contracts::session::methods::UNTITLED_PROJECT_NAME;
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_provider::driver::session_messages::{
    SessionMessageDelivery, SessionMessageKind, SessionMessageSender, SessionMessageSent,
    SessionMessageTarget, WriterRead,
};
use sidekicks_provider::port::session_inbox_address::SessionInboxHost;
use sidekicks_provider::port::session_message_reading_publisher::{
    SessionInboxMessage, SessionInboxRoute,
};
use sidekicks_session::run::stored_leg::{LeadBinding, read_lead_binding};
use sidekicks_std::mutex_lock::lock;
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::database::session_place::read_session_place;
use sidekicks_workspace::wsl::distribution_place;
use tokio::sync::Notify;

use super::SessionMessageService;
use super::send::SessionSendError;

// Restore a bounded number of addresses at a time, off the daemon's startup path.
const CONCURRENT_BINDS: usize = 8;

impl SessionMessageService {
    /// Native processes take their original stream. Other providers receive a peer prompt
    /// under a local delivery id. Only the provider's actual echo records an arrival.
    pub(super) async fn receive_inbox(
        &self,
        target: SessionId,
        message: Option<SessionInboxMessage>,
    ) -> Result<SessionInboxRoute, SessionSendError> {
        let mut changes = self.log.change_count(&target);
        let delivery = message.map(|message| SessionMessageDelivery {
            target: SessionMessageTarget::Hosted(target),
            message_id: QueueItemId::try_from(mint_uuid_v7()).expect("a minted delivery id"),
            sender_name: message
                .from_name
                .unwrap_or_else(|| UNTITLED_PROJECT_NAME.to_owned()),
            sender: SessionMessageSender::External {
                address: message.from,
                message_id: message.message_id,
            },
            attachments: Vec::new(),
            kind: SessionMessageKind::Message {
                body: message.body,
                sender_level: PermissionLevel::Ask,
                hop_chain: message.hop_chain,
            },
        });
        loop {
            // Native forwarding may be acknowledging a daemon send that still
            // holds this gate. Only translated messages join its queue.
            let hold = match &delivery {
                Some(_) => Some(self.deliveries.acquire(target).await),
                None => None,
            };
            if !self.open_sessions.is_open(target) || !self.accepting(target).await? {
                return Ok(SessionInboxRoute::Consumed);
            }
            let Some(LeadBinding { lead, binding, .. }) = read_lead_binding(
                &self.directory.pool,
                &*self.directory.read_damaged_from_sequence,
                target,
                None,
                true,
            )
            .await
            .map_err(|error| SessionSendError::Internal(Box::new(error)))?
            else {
                return Ok(SessionInboxRoute::Consumed);
            };
            let driver = self
                .directory
                .providers
                .lookup(&lead.binding.provider_name)?;
            let Some(delivery) = &delivery else {
                // Only the initial route lookup has the original frame to forward. A
                // provider switch after translation must use the new driver's delivery.
                if let Some(leg) = &binding
                    && driver.session_inbox_addresser().is_some()
                {
                    driver
                        .require_leg_writer(target, leg, WriterRead::Current)
                        .await?;
                    return Ok(SessionInboxRoute::Forward);
                }
                return Ok(SessionInboxRoute::Consumed);
            };
            if self.paused(target).await? {
                // Leave the frame on its bounded connection. A pause must not transfer an
                // unverified sender into the queue of authenticated session exchanges.
                drop(hold);
                changes
                    .changed()
                    .await
                    .map_err(|error| SessionSendError::Internal(Box::new(error)))?;
                continue;
            }
            self.drain_running(target).await?;
            self.require_writer(target).await?;
            let outcome = self
                .states
                .watch_inbox(target, delivery.message_id.to_string());
            if let SessionMessageSent::Refused { words } =
                driver.deliver_session_message(delivery.clone()).await?
            {
                return Err(SessionSendError::Refused(words));
            }
            drop(hold);
            match outcome
                .await
                .map_err(|error| SessionSendError::Internal(Box::new(error)))?
            {
                SessionMessageState::Queued => {}
                SessionMessageState::Delivered => return Ok(SessionInboxRoute::Consumed),
                SessionMessageState::Sent
                | SessionMessageState::Held
                | SessionMessageState::Refused
                | SessionMessageState::NotDelivered
                | SessionMessageState::Replied => {
                    return Err(SessionSendError::Refused(
                        "The peer message was not delivered.".into(),
                    ));
                }
            }
        }
    }

    /// Bind existing sessions and follow later creates, closes, rebuilds and purges. The
    /// writer's callback only schedules work, so it never waits for a guest or a read.
    pub(super) fn restore_inboxes(&self) -> Result<(), SessionSendError> {
        let Some(host) = self
            .directory
            .providers
            .drivers()
            .find_map(|(_, driver)| driver.session_inbox_host().transpose())
            .transpose()?
        else {
            return Ok(());
        };
        let changes = Arc::new(Mutex::new(BTreeSet::new()));
        let changed = Arc::new(Notify::new());
        let pending = Arc::clone(&changes);
        let wake = Arc::clone(&changed);
        let open = self.open_sessions.follow_lifetimes(move |session_id| {
            lock(&pending).insert(session_id);
            wake.notify_one();
        });
        lock(&changes).extend(open);
        let service = self.own.clone();
        let stop = self.stop.clone();
        tokio::spawn(async move {
            let listen = async {
                let mut active = BTreeSet::new();
                let mut binds = FuturesUnordered::new();
                loop {
                    // A change during a bind leaves one follow-up for that session. A busy
                    // delivery must never take a second slot or hold up the next change.
                    while active.len() < CONCURRENT_BINDS {
                        let Some(session_id) = lock(&changes)
                            .extract_if(.., |id| !active.contains(id))
                            .next()
                        else {
                            break;
                        };
                        let Some(service) = service.upgrade() else {
                            return;
                        };
                        let host = Arc::clone(&host);
                        active.insert(session_id);
                        binds.push(async move {
                            if let Err(error) = service.sync_inbox(host, session_id).await {
                                tracing::error!(
                                    %session_id,
                                    error = &error as &(dyn std::error::Error + 'static),
                                    "could not update a session inbox"
                                );
                            }
                            session_id
                        });
                    }
                    tokio::select! {
                        Some(id) = binds.next(), if !active.is_empty() => {
                            active.remove(&id);
                        }
                        () = changed.notified(), if active.len() < CONCURRENT_BINDS => {}
                    }
                }
            };
            stop.run_until_cancelled(listen).await;
        });
        Ok(())
    }

    async fn sync_inbox(
        &self,
        host: Arc<dyn SessionInboxHost>,
        session_id: SessionId,
    ) -> Result<(), SessionSendError> {
        let _hold = self.deliveries.acquire(session_id).await;
        if self.open_sessions.is_open(session_id) {
            let place = self
                .directory
                .pool
                .read(ReadLength::Short, move |reader| {
                    read_session_place(reader, &session_id).map_err(SessionSendError::from)
                })
                .await?;
            host.listen(session_id, distribution_place(place.as_ref()).cloned())
                .await;
        } else {
            host.release(session_id);
        }
        Ok(())
    }
}
