//! A session's pause, delivery and resume share a gate. New sends cannot pass the queue's
//! head, and a provider reading cannot overtake the event declaring the send.

use std::sync::Arc;

use futures::FutureExt;
use futures::future::BoxFuture;
use sidekicks_contracts::event::session::SessionEvent;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::run::control::RunSessionSend;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::queue::QueueItemId;
use sidekicks_contracts::run::state::RunState;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::links::SessionLinkKind;
use sidekicks_contracts::session::messaging::{SessionMessageState, SessionMessageUpdatedPayload};
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::run_control::FindTakenMessagesParams;
use sidekicks_provider::driver::session_messages::{
    SessionMessageDelivery, SessionMessageKind, SessionMessageSender, SessionMessageSent,
    SessionMessageTarget,
};
use sidekicks_provider::port::run_pause::ContinuedMessagesError;
use sidekicks_provider::port::session_message_reading_publisher::SessionMessageArrival;
use sidekicks_session::directory::lookups::{session_exists, session_exists_statement};
use sidekicks_session::driver_resolution::read_session_driver;
use sidekicks_session::links::recorded::{RecordedSessionLink, recorded_session_link_statement};
use sidekicks_session::messaging::exchanges::{composer_statements, count_message_statement};
use sidekicks_session::messaging::paused_queue::{
    HeldMessage, PausedMessages, attempt_statement, delivered_statement, enqueue_statement,
    held_for, is_open_send, next_held, open_send_statement, open_sends, queued_targets,
    read_open_send,
};
use sidekicks_session::queue_store::{session_takes_messages, session_takes_messages_statement};
use sidekicks_session::run::read::{LiveRun, RunStateReader};
use sidekicks_std::keyed_lock::KeyHold;
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::database::statement::WriteStatement;
use sidekicks_store::events::log_service::{EventAppendError, EventLogAppendOptions};
use sidekicks_store::events::session::appender::{
    SessionEventAppendError, SessionEventDraft, SessionEventLinkage, UnsequencedEventEnvelope,
};

use super::SessionMessageService;
use super::send::{SessionSendError, ToolSender, admit_sender};
use super::states::{SendContext, SendMove};
use crate::daemon::process::session_services::SessionServices;

/// Events that must commit together, including the queue or exchange changes they announce.
pub(super) type MessageAppend = (UnsequencedEventEnvelope, EventLogAppendOptions);

#[derive(Clone, Copy)]
enum Progress<'a> {
    Initial(Option<&'a WriteStatement>),
    Pending(&'a ToolSender),
    Continued(&'a HeldMessage),
    Reading(&'a str),
    Recovering(&'a str),
}

impl PausedMessages for SessionMessageService {
    fn hold(&self, session_id: SessionId) -> BoxFuture<'_, KeyHold<'_, SessionId>> {
        self.deliveries.acquire(session_id).boxed()
    }

    fn resume(&self, session_id: SessionId) -> BoxFuture<'_, Result<(), ContinuedMessagesError>> {
        async move {
            let _hold = self.deliveries.acquire(session_id).await;
            Ok(self.drain(session_id).await?)
        }
        .boxed()
    }
}

impl SessionMessageService {
    /// Register a weak reference because the provider ports already keep the service alive.
    pub(super) fn register_controls(self: &Arc<Self>, session: &SessionServices) {
        let messages: Arc<dyn PausedMessages> = self.clone();
        session.pauses.set_messages(Arc::downgrade(&messages));
    }

    /// Provider-owned sends whose outcome may arrive after a restart.
    pub(super) async fn outstanding(
        &self,
    ) -> Result<Vec<SessionMessageUpdatedPayload>, SessionSendError> {
        let sends = self
            .directory
            .pool
            .read(ReadLength::Long, |reader| {
                open_sends(reader).map_err(SessionSendError::from)
            })
            .await?;
        for send in &sends {
            let source = SessionId::new(&send.source_session_id)
                .map_err(|error| SessionSendError::Internal(Box::new(error)))?;
            self.publish_progress(
                &SendContext::restored(source, send),
                send.state,
                send.reason.clone(),
                true,
                true,
            );
        }
        Ok(sends)
    }

    /// Resume queues whose receivers continued before the daemon stopped.
    pub(super) async fn recover_deliveries(&self) -> Result<(), SessionSendError> {
        let targets = self
            .directory
            .pool
            .read(ReadLength::Short, |reader| {
                queued_targets(reader).map_err(SessionSendError::from)
            })
            .await?;
        for target in targets {
            let _hold = self.deliveries.acquire(target).await;
            if self.paused(target).await? {
                let queue = self
                    .directory
                    .pool
                    .read(ReadLength::Short, move |reader| {
                        held_for(reader, target, None).map_err(SessionSendError::from)
                    })
                    .await?;
                for held in queue
                    .into_iter()
                    .filter(|item| !item.handed_over && item.send.target_session_id == target)
                {
                    self.publish_progress(
                        &SendContext::restored(held.source_session_id, &held.send),
                        SessionMessageState::Queued,
                        None,
                        true,
                        true,
                    );
                }
            } else if self.accepting(target).await? {
                self.drain_running(target).await?;
            }
        }
        Ok(())
    }

    /// Read the lead's pause state before handing it a message.
    async fn lead_run(&self, session_id: SessionId) -> Result<Option<LiveRun>, SessionSendError> {
        self.directory
            .pool
            .read(ReadLength::Short, move |reader| {
                Ok(RunStateReader::new(reader)
                    .list_live_runs(Some(&session_id))?
                    .into_iter()
                    .find(|live| live.is_lead() && live.run.state != RunState::Queued))
            })
            .await
    }

    pub(super) async fn accepting(&self, target: SessionId) -> Result<bool, SessionSendError> {
        self.directory
            .pool
            .read(ReadLength::Short, move |reader| {
                session_takes_messages(reader, &target).map_err(SessionSendError::from)
            })
            .await
    }

    pub(super) async fn paused(&self, target: SessionId) -> Result<bool, SessionSendError> {
        Ok(self
            .lead_run(target)
            .await?
            .is_some_and(|live| matches!(live.run.state, RunState::Pausing | RunState::Paused)))
    }

    /// Route a terminal result to the calling provider or commit a hosted receipt with its
    /// queued notification. Returns false for a closed session and fails on delivery errors.
    pub(crate) async fn queue_task_result(
        &self,
        session: SessionId,
        run: RunId,
        id: QueueItemId,
        terminal: Option<&ProviderId>,
        body: String,
        receipt: Option<&WriteStatement>,
    ) -> Result<bool, SessionSendError> {
        let _hold = self.deliveries.acquire(session).await;
        // A terminal's id belongs to its provider. Looking up the id alone can pick the
        // wrong conversation when another provider or a hosted session uses the same id.
        let delivery = SessionMessageDelivery {
            message_id: id,
            target: if terminal.is_some() {
                SessionMessageTarget::Terminal(session.to_string())
            } else {
                SessionMessageTarget::Hosted(session)
            },
            sender: SessionMessageSender::Session(session),
            sender_name: session.to_string(),
            attachments: Vec::new(),
            kind: SessionMessageKind::TaskResult { body },
        };
        if let Some(provider) = terminal {
            let driver = self.directory.providers.lookup(provider)?;
            if let SessionMessageSent::Refused { words } =
                driver.deliver_session_message(delivery).await?
            {
                return Err(SessionSendError::Refused(words));
            }
            let _subscribers = self.incoming.send(session);
            return Ok(true);
        }
        if !self.accepting(session).await? {
            return Ok(false);
        }
        // The result belongs to the calling session, even for a question on another session.
        let context = SendContext {
            sender_session_id: session,
            target_session_id: session,
            sender_name: delivery.sender_name.clone(),
            target_name: session.to_string(),
            selected_conversation: None,
            is_terminal_target: false,
            is_terminal_caller: false,
            run_id: Some(run),
            tool_call_id: None,
            waiting: false,
            composer_mentions: None,
            composer_attachments: Vec::new(),
        };
        let send = payload_of(delivery, &context, SessionMessageState::Queued, None);
        self.write_move(send, &context, None, Progress::Initial(receipt))
            .await?;
        if !self.paused(session).await? {
            self.drain_running(session).await?;
            let _subscribers = self.incoming.send(session);
        }
        Ok(true)
    }

    /// Recover a task that was handed off but never echoed. A worker resumed in this daemon
    /// may already have handed off a fresh result while the restart sweep was running.
    pub(super) async fn recover_task_result(
        &self,
        context: &SendContext,
        id: String,
    ) -> Result<(), SessionSendError> {
        let target = context.target_session_id;
        let _hold = self.deliveries.acquire(target).await;
        if self.states.context(&id).is_some() || !self.accepting(target).await? {
            return Ok(());
        }
        let pending = self
            .directory
            .pool
            .read(ReadLength::Short, move |reader| {
                read_open_send(reader, &id).map_err(SessionSendError::from)
            })
            .await?;
        if let Some((event_id, mut send)) = pending {
            send.state = SessionMessageState::Queued;
            self.write_move(send, context, None, Progress::Recovering(&event_id))
                .await?;
        }
        Ok(())
    }

    /// Hand a delivery to a running or idle receiver, or queue it without waking a paused one.
    pub(super) async fn deliver(
        &self,
        delivery: SessionMessageDelivery,
        context: &SendContext,
        sender: Option<&ToolSender>,
    ) -> Result<(WireInstant, SessionMessageSent), SessionSendError> {
        let id = delivery.message_id.to_string();
        let target = context.target_session_id;
        let app_record = !context.is_terminal_target || context.composer_mentions.is_some();
        let result = if app_record && !self.accepting(target).await? {
            SessionMessageSent::Refused {
                words: "The receiving session is closed or deleted.".to_owned(),
            }
        } else if !context.is_terminal_target && self.paused(target).await? {
            admit_sender(sender).await?;
            SessionMessageSent::Queued
        } else {
            // A continue may have moved to running just before the gate opened.
            if !context.is_terminal_target {
                self.drain_running(target).await?;
            }
            self.hand_over(delivery.clone(), context, sender).await?
        };
        let (state, reason) = initial_state(&result);
        let send = payload_of(delivery, context, state, reason);
        // After the driver accepts the message its receipt belongs to the delivery.
        let progress = match sender {
            Some(held) if result != SessionMessageSent::Sent => Progress::Pending(held),
            _ => Progress::Initial(sender.and_then(|sender| sender.wait.as_ref())),
        };
        let created_at = self.write_move(send, context, None, progress).await?;
        if result == SessionMessageSent::Queued {
            self.states.close(&id);
        }
        Ok((created_at, result))
    }

    async fn hand_over(
        &self,
        mut delivery: SessionMessageDelivery,
        context: &SendContext,
        sender: Option<&ToolSender>,
    ) -> Result<SessionMessageSent, SessionSendError> {
        let target = context.target_session_id;
        let listing = self.directory.read_entries().await?;
        let verified = listing.entries.iter().find(|entry| {
            let Some(owner) = entry.recipient() else {
                return false;
            };
            let address_matches = if context.composer_mentions.is_some() {
                entry.has_record && entry.id == target.text().as_str()
            } else {
                owner == target
            };
            address_matches
                && entry.origin.is_typed_in_terminal() == context.is_terminal_target
                && context
                    .selected_conversation
                    .is_none_or(|reference| entry.reference() == Some(reference))
                && (!matches!(&delivery.kind, SessionMessageKind::Message { .. })
                    || !entry.identifies(&context.sender_session_id))
        });
        let Some(entry) = verified else {
            return Ok(SessionMessageSent::Refused {
                words: "The receiving conversation changed or its owner could not be verified."
                    .into(),
            });
        };
        if context.is_terminal_target {
            // Keep the original app address on a person's receipt and mentions. Only the
            // driver needs the live route, which it must check against its original home.
            delivery.target = SessionMessageTarget::Terminal(
                entry.recipient().expect("verified recipient").to_string(),
            );
        }
        let driver = self.directory.providers.lookup(&entry.provider)?;
        admit_sender(sender).await?;
        let id = delivery.message_id;
        let result = driver.deliver_session_message(delivery).await?;
        if result == SessionMessageSent::Sent {
            self.states.accepted(&id.to_string());
        }
        Ok(result)
    }

    async fn drain(&self, target: SessionId) -> Result<(), SessionSendError> {
        if self.accepting(target).await? && !self.paused(target).await? {
            self.drain_running(target).await?;
        }
        Ok(())
    }

    pub(super) async fn drain_running(&self, target: SessionId) -> Result<(), SessionSendError> {
        while !self.stop.is_cancelled() {
            let next = self
                .directory
                .pool
                .read(ReadLength::Short, move |reader| {
                    next_held(reader, target).map_err(SessionSendError::from)
                })
                .await?;
            let Some(held) = next else { break };
            if held.send.target_session_id != target
                || held.send.source_session_id != held.source_session_id.text().as_str()
            {
                return Err(SessionSendError::Internal(
                    "The queued message belongs to another exchange.".into(),
                ));
            }
            let context = SendContext::restored(held.source_session_id, &held.send);
            let delivery = SessionMessageDelivery {
                target: SessionMessageTarget::Hosted(target),
                message_id: QueueItemId::new(&held.send.message_id)
                    .map_err(|error| SessionSendError::Internal(Box::new(error)))?,
                sender: context.sender(),
                sender_name: held.send.source_name.clone(),
                attachments: held.send.attachments.clone(),
                kind: held.send.content.clone().ok_or_else(|| {
                    SessionSendError::Internal("a queued send has no contents".into())
                })?,
            };
            let mut send = held.send.clone();
            if held.attempts > 0 {
                // A restart can lose a provider answer even before the handoff
                // event commits. Never treat a failed lookup as an absent id.
                let (_, _, driver) = read_session_driver::<SessionSendError>(
                    &self.directory.pool,
                    &self.directory.providers,
                    &*self.directory.read_damaged_from_sequence,
                    target,
                )
                .await?;
                let lookup = driver
                    .find_taken_messages(FindTakenMessagesParams {
                        session_id: target,
                        run_id: send.receiver_run_id,
                        message_ids: vec![delivery.message_id],
                    })
                    .await;
                match lookup {
                    Ok(result) if result.taken == [delivery.message_id] => {
                        send.state = SessionMessageState::Delivered;
                    }
                    Ok(result)
                        if result.unreadable.is_empty()
                            && result.taken.is_empty()
                            && held.attempts == 1 => {}
                    Ok(_) => {
                        send.state = SessionMessageState::NotDelivered;
                        send.reason = Some("The provider could not confirm delivery.".to_owned());
                    }
                    Err(error) => {
                        tracing::warn!(error = &error as &(dyn std::error::Error + 'static), session_id = %target, "could not verify a queued message");
                        send.state = SessionMessageState::NotDelivered;
                        send.reason = Some("The provider could not confirm delivery.".to_owned());
                    }
                }
                if matches!(
                    send.state,
                    SessionMessageState::Delivered | SessionMessageState::NotDelivered
                ) {
                    self.write_move(send, &context, None, Progress::Continued(&held))
                        .await?;
                    continue;
                }
            }
            self.writer
                .write(vec![attempt_statement(&held, true)])
                .await
                .map_err(sidekicks_session::messaging::SessionMessagingError::from)?;
            self.states.open(&delivery, context.clone(), None);
            match self.hand_over(delivery, &context, None).await {
                Ok(SessionMessageSent::Queued) => {
                    self.states.close(&send.message_id);
                    self.writer
                        .write(vec![attempt_statement(&held, false)])
                        .await
                        .map_err(sidekicks_session::messaging::SessionMessagingError::from)?;
                    break;
                }
                Ok(result) => (send.state, send.reason) = initial_state(&result),
                Err(error @ SessionSendError::Driver(DriverError::Unanswered(_))) => {
                    // A transport failure can come after the provider took the message.
                    // Keep its original id for the history check on the next drain.
                    self.states.close(&send.message_id);
                    tracing::warn!(
                        error = &error as &(dyn std::error::Error + 'static),
                        session_id = %target,
                        "could not confirm a message, leaving it queued"
                    );
                    break;
                }
                Err(error) => {
                    send.state = SessionMessageState::NotDelivered;
                    send.reason = Some(error.to_string());
                }
            }
            if send.state != SessionMessageState::Sent {
                self.states.close(&send.message_id);
            }
            self.write_move(send, &context, None, Progress::Continued(&held))
                .await?;
        }
        Ok(())
    }

    /// Record an answer a provider's held call consumed without starting another turn.
    pub(super) async fn record_held_reply(
        &self,
        delivery: SessionMessageDelivery,
        context: &SendContext,
    ) -> Result<(), SessionSendError> {
        let _hold = self.deliveries.acquire(context.target_session_id).await;
        let send = payload_of(delivery, context, SessionMessageState::Delivered, None);
        self.write_move(send, context, None, Progress::Initial(None))
            .await?;
        Ok(())
    }

    /// Advance an existing send in order. A provider can return a message to a pause that
    /// already continued, in which case the very same gate takes it off the queue again.
    pub(super) async fn record_state(
        &self,
        change: &SendMove,
        receiver_run_id: Option<RunId>,
    ) -> Result<bool, SessionSendError> {
        let context = &change.context;
        let target = context.target_session_id;
        let _hold = self
            .deliveries
            .acquire_all([context.sender_session_id, target])
            .await;
        let message_id = change.message_id.clone();
        let pending = self
            .directory
            .pool
            .read(ReadLength::Short, move |reader| {
                read_open_send(reader, &message_id).map_err(SessionSendError::from)
            })
            .await?;
        let Some((event_id, mut send)) = pending else {
            // A reply still in flight when an exchange was interrupted cannot restart it.
            return Ok(context.is_terminal_caller && context.is_terminal_target);
        };
        send.state = change.state;
        send.reason.clone_from(&change.reason);
        send.receiver_run_id = receiver_run_id;
        send.receiver_turn_number = change.peer_turn_number;
        send.starts_turn = change.starts_turn;
        if context.is_terminal_target {
            send.turn_record.clone_from(&change.turn_record);
        }
        self.write_move(send, context, receiver_run_id, Progress::Reading(&event_id))
            .await?;
        if change.state == SessionMessageState::Queued {
            self.states.close(&change.message_id);
            self.drain(target).await?;
        }
        Ok(true)
    }

    /// A terminal provider may report an arrival the daemon did not send.
    pub(super) async fn record_arrival(
        &self,
        arrival: SessionMessageArrival,
    ) -> Result<(), SessionSendError> {
        let target = arrival.session_id;
        let _hold = self.deliveries.acquire(target).await;
        let payload = SessionMessageUpdatedPayload {
            message_id: arrival.message_id,
            source_session_id: arrival.from_session.unwrap_or_else(|| arrival.from.clone()),
            source_name: arrival.from_name.unwrap_or(arrival.from),
            target_session_id: target,
            target_name: target.to_string(),
            is_terminal_caller: true,
            is_terminal_target: false,
            starts_turn: arrival.is_turn_start,
            receiver_run_id: arrival.run_id,
            receiver_turn_number: arrival.peer_turn_number,
            turn_record: None,
            waiting: false,
            state: SessionMessageState::Delivered,
            reason: None,
            content: arrival.body.map(|body| SessionMessageKind::Answer { body }),
            attachments: arrival.attachments,
            run_id: arrival.run_id,
            tool_call_id: None,
            by_person: false,
        };
        let draft = SessionEventDraft::of_session(
            target,
            &SessionEvent::SessionMessageUpdated(Box::new(payload)),
        )?;
        self.appender
            .append(
                draft,
                SessionEventLinkage {
                    transactional_prelude: vec![session_takes_messages_statement(&target)],
                    ..Default::default()
                },
            )
            .await?;
        Ok(())
    }

    async fn write_move(
        &self,
        send: SessionMessageUpdatedPayload,
        context: &SendContext,
        receiver_run_id: Option<RunId>,
        progress: Progress<'_>,
    ) -> Result<WireInstant, SessionSendError> {
        let source = context.sender_session_id;
        let target = context.target_session_id;
        let initial = matches!(progress, Progress::Initial(_) | Progress::Pending(_));
        let (sender_exists, receiver_exists) = self
            .directory
            .pool
            .read(ReadLength::Short, move |reader| {
                Ok::<_, SessionSendError>((
                    session_exists(reader, &source)?,
                    session_exists(reader, &target)?,
                ))
            })
            .await?;
        let sender = !context.is_terminal_caller && sender_exists;
        let receiver =
            !context.is_terminal_target && receiver_exists && (!sender || source != target);
        let mut events = self.delivery_events(&send, sender, receiver, initial, receiver_run_id)?;
        let Some((envelope, options)) = events.first_mut() else {
            if context.is_terminal_caller
                && context.is_terminal_target
                && let Progress::Initial(Some(wait)) = progress
            {
                self.writer
                    .write(vec![wait.clone()])
                    .await
                    .map_err(sidekicks_session::messaging::SessionMessagingError::from)?;
            }
            return Ok(WireInstant::now());
        };
        let created_at = WireInstant::try_from(envelope.occurred_at.as_str().to_owned())
            .map_err(|error| SessionSendError::Internal(Box::new(error)))?;
        let writes = &mut options.transactional_prelude;
        if initial
            && matches!(
                send.state,
                SessionMessageState::Sent | SessionMessageState::Queued
            )
            && let Some(mentions) = &context.composer_mentions
        {
            let occurred_at = created_at.as_str();
            writes.extend(composer_statements(
                source,
                mentions
                    .iter()
                    .copied()
                    .filter(|id| *id != target)
                    .collect(),
                occurred_at,
            ));
            if sender && receiver_exists && source != target {
                writes.push(recorded_session_link_statement(&RecordedSessionLink {
                    source_session_id: source,
                    target_session_id: target,
                    kind: SessionLinkKind::Messaged,
                    occurred_at: occurred_at.to_owned(),
                }));
            }
            writes.extend(
                sidekicks_session::queue_store::staged_set::unstage_statement(
                    source,
                    &context.composer_attachments,
                ),
            );
        }
        let event_id = match progress {
            Progress::Initial(receipt) => {
                writes.extend(receipt.cloned());
                envelope.id.as_str()
            }
            Progress::Pending(tool) => {
                if send.state == SessionMessageState::Queued {
                    writes.extend(tool.wait.clone());
                }
                envelope.id.as_str()
            }
            Progress::Reading(id) | Progress::Recovering(id) => id,
            Progress::Continued(held) => held.source_event_id.as_str(),
        };
        if send.state == SessionMessageState::Delivered {
            let run = send.receiver_run_id.map(|id| id.to_string());
            writes.extend(super::waits::wait_receipt(
                context,
                &send.message_id,
                send.turn_record.as_deref().or(run.as_deref()),
            ));
        }
        if send.state == SessionMessageState::Queued {
            writes.push(session_takes_messages_statement(&target));
            // A provider explicitly returning a message has not taken it.
            // Only recovery of a lost answer transfers a pending reservation.
            writes.push(enqueue_statement(
                target,
                source,
                event_id,
                matches!(progress, Progress::Recovering(_)),
            ));
        }
        // Transfer the attempt count before removing the previous receipt.
        writes.push(open_send_statement(&send, event_id, envelope.id.as_str()));
        if let Progress::Continued(held) = progress {
            writes.push(delivered_statement(held));
        }
        let count = match (&send.content, send.state) {
            (Some(SessionMessageKind::Message { .. }), SessionMessageState::Sent) => {
                // A provider giving back a send already counted it on its first handoff.
                !matches!(progress, Progress::Continued(held) if held.send.state == SessionMessageState::Sent)
            }
            (
                Some(
                    SessionMessageKind::Answer { .. }
                    | SessionMessageKind::WakeUp(
                        sidekicks_provider::driver::session_messages::SessionWaitEnd::Finished {
                            ..
                        },
                    ),
                ),
                SessionMessageState::Delivered,
            ) => true,
            _ => false,
        };
        if count && sender && receiver && !send.by_person {
            writes.push(count_message_statement(
                source,
                target,
                envelope.id.as_str(),
            ));
        }
        if sender && !initial {
            writes.extend(Self::sender_notice(
                context,
                send.state,
                send.reason.as_deref(),
            ));
        }
        if let Progress::Pending(tool) = progress {
            events[0].1.cancel_before_queue = Some(tool.cancel.clone());
        }
        self.log
            .append_together(events)
            .await
            .map_err(|error| match error {
                EventAppendError::Canceled => SessionSendError::Denied,
                other => SessionSendError::Event(other.into()),
            })?;
        self.list_feed.refresh([source, target]);
        if sender {
            if matches!(progress, Progress::Continued(_))
                && matches!(
                    send.state,
                    SessionMessageState::NotDelivered | SessionMessageState::Refused
                )
            {
                self.end_queued_wait(
                    &send.message_id,
                    context,
                    send.reason
                        .as_deref()
                        .unwrap_or("The message was not delivered."),
                );
            }
            self.publish_progress(
                context,
                send.state,
                send.reason.clone(),
                initial,
                is_open_send(&send),
            );
        }
        Ok(created_at)
    }

    /// Build just the hosted sides. The first local event is the durable copy. A receiver
    /// needs the words at queueing and delivery, never on each subsequent change.
    pub(super) fn delivery_events(
        &self,
        send: &SessionMessageUpdatedPayload,
        sender: bool,
        receiver: bool,
        initial: bool,
        receiver_run_id: Option<RunId>,
    ) -> Result<Vec<MessageAppend>, SessionSendError> {
        let mut events = Vec::with_capacity(2);
        if sender {
            let source = SessionId::new(&send.source_session_id)
                .map_err(|error| SessionSendError::Internal(Box::new(error)))?;
            let mut payload = send.clone();
            if !initial && source != send.target_session_id {
                payload.content = None;
                payload.attachments.clear();
            }
            events.push(self.message_event(source, payload)?);
        }
        if receiver {
            let mut payload = send.clone();
            payload.run_id = receiver_run_id;
            payload.tool_call_id = None;
            if (sender || !initial)
                && !matches!(
                    send.state,
                    SessionMessageState::Queued | SessionMessageState::Delivered
                )
            {
                payload.content = None;
                payload.attachments.clear();
            }
            events.push(self.message_event(send.target_session_id, payload)?);
        }
        Ok(events)
    }

    fn message_event(
        &self,
        session_id: SessionId,
        send: SessionMessageUpdatedPayload,
    ) -> Result<MessageAppend, SessionSendError> {
        let correlation_id = FreeFormText::new(send.message_id.clone())
            .map_err(|error| SessionSendError::Internal(Box::new(error)))?;
        let draft = SessionEventDraft::of_session(
            session_id,
            &SessionEvent::SessionMessageUpdated(Box::new(send)),
        )?;
        Ok(self.appender.envelope_of(
            draft,
            SessionEventLinkage {
                correlation_id: Some(correlation_id),
                transactional_prelude: vec![session_exists_statement(&session_id)],
                ..Default::default()
            },
        )?)
    }

    /// Publish after commit so a reader following the notification can find the new state.
    pub(super) fn publish_progress(
        &self,
        context: &SendContext,
        state: SessionMessageState,
        reason: Option<String>,
        initial: bool,
        open: bool,
    ) {
        if let (Some(run_id), Some(tool_call_id)) = (context.run_id, &context.tool_call_id) {
            self.run_states.publish_session_send(
                RunSessionSend {
                    session_id: context.sender_session_id,
                    run_id,
                    tool_call_id: tool_call_id.clone(),
                    peer_session_id: context.target_session_id,
                    state,
                    reason,
                },
                open,
            );
            if !initial {
                self.notify_sender(context, state);
            }
        }
    }

    /// Release a wait outside the queue's gate because it can itself send a wake-up.
    pub(super) fn end_queued_wait(&self, id: &str, context: &SendContext, reason: &str) {
        if !context.waiting {
            return;
        }
        let Some(service) = self.own.upgrade() else {
            return;
        };
        let context = context.clone();
        let id = id.to_owned();
        let reason = reason.to_owned();
        tokio::spawn(async move {
            if let Err(error) = service.fail_queued_wait(&id, &context, &reason).await {
                tracing::error!(
                    error = &error as &(dyn std::error::Error + 'static),
                    "could not release a wait on an undelivered session message"
                );
            }
        });
    }
}

fn initial_state(result: &SessionMessageSent) -> (SessionMessageState, Option<String>) {
    match result {
        SessionMessageSent::Sent => (SessionMessageState::Sent, None),
        SessionMessageSent::Queued => (SessionMessageState::Queued, None),
        SessionMessageSent::Refused { words } => {
            (SessionMessageState::Refused, Some(words.clone()))
        }
    }
}

fn payload_of(
    delivery: SessionMessageDelivery,
    context: &SendContext,
    state: SessionMessageState,
    reason: Option<String>,
) -> SessionMessageUpdatedPayload {
    SessionMessageUpdatedPayload {
        message_id: delivery.message_id.to_string(),
        source_session_id: context.sender_session_id.to_string(),
        target_session_id: context.target_session_id,
        source_name: context.sender_name.clone(),
        target_name: context.target_name.clone(),
        waiting: context.waiting,
        is_terminal_caller: context.is_terminal_caller,
        is_terminal_target: context.is_terminal_target,
        starts_turn: false,
        receiver_run_id: None,
        receiver_turn_number: None,
        turn_record: None,
        state,
        attachments: delivery.attachments,
        content: Some(delivery.kind),
        reason,
        run_id: context.run_id,
        tool_call_id: context.tool_call_id.clone(),
        by_person: context.composer_mentions.is_some(),
    }
}
