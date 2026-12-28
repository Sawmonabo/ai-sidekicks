//! A session's pause, delivery and resume share a gate. New sends cannot pass the queue's
//! head, and a provider reading cannot overtake the event declaring the send.

mod admission;
mod drain;
mod events;

use std::sync::Arc;

use futures::FutureExt;
use futures::future::BoxFuture;
use sidekicks_contracts::run::control::RunSessionSend;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::queue::QueueItemId;
use sidekicks_contracts::run::state::RunState;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::links::SessionLinkKind;
use sidekicks_contracts::session::messaging::{SessionMessageState, SessionMessageUpdatedPayload};
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::session_messages::{
    EventGrant, SessionMessageDelivery, SessionMessageKind, SessionMessageSender,
    SessionMessageSent, SessionMessageTarget,
};
use sidekicks_provider::port::run_pause::ContinuedMessagesError;
use sidekicks_session::directory::lookups::session_exists;
use sidekicks_session::links::recorded::{RecordedSessionLink, recorded_session_link_statement};
use sidekicks_session::messaging::SessionMessagingError;
use sidekicks_session::messaging::exchanges::{composer_statements, count_message_statement};
use sidekicks_session::messaging::paused_queue::{
    HeldMessage, MessageSource, PausedMessages, PendingSend, delivered_statement,
    enqueue_statement, has_message_body, held_for, is_open_send, open_send_statement, open_sends,
    queued_targets, read_open_send,
};
use sidekicks_session::messaging::receipts::TaskCaller;
use sidekicks_session::queue_store::{session_takes_messages, session_takes_messages_statement};
use sidekicks_session::run::read::{LiveRun, RunStateReader};
use sidekicks_std::keyed_lock::KeyHold;
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::database::statement::WriteStatement;
use sidekicks_store::events::log_service::{EventAppendError, EventLogAppendOptions};
use sidekicks_store::events::session::appender::UnsequencedEventEnvelope;

use super::SessionMessageService;
use super::send::{SessionSendError, ToolSender, admit_sender};
use super::states::{SendContext, SendMove};
use crate::daemon::process::session_services::SessionServices;
use crate::orchestration::session_directory::{SessionDirectoryEntry, SessionDirectoryListing};

/// Events that must commit together, including the queue or exchange changes they announce.
pub(super) type MessageAppend = (UnsequencedEventEnvelope, EventLogAppendOptions);

/// The receiving log may already have the body from an earlier queue event.
pub(super) struct ReceiverEvent {
    pub(super) run_id: Option<RunId>,
    pub(super) already_recorded: bool,
}

#[derive(Clone, Copy)]
pub(super) enum Progress<'a> {
    Initial(&'a [WriteStatement]),
    Peer(
        &'a [WriteStatement],
        &'a sidekicks_store::events::log_service::admission::AppendCancellation,
    ),
    Submission {
        tool: Option<&'a ToolSender>,
        claim: Option<&'a WriteStatement>,
    },
    Continued(&'a HeldMessage),
    Reading(&'a str),
    Recovering(&'a str),
}

/// A canceled send lost its authority before admission. Keep every other store failure.
pub(super) fn delivery_append_error(error: EventAppendError) -> SessionSendError {
    if matches!(error, EventAppendError::Canceled) {
        SessionSendError::Denied
    } else {
        SessionSendError::Event(error.into())
    }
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
    pub(super) async fn outstanding(&self) -> Result<Vec<PendingSend>, SessionSendError> {
        let sends = self
            .directory
            .pool
            .read(ReadLength::Long, |reader| {
                open_sends(reader).map_err(SessionSendError::from)
            })
            .await?;
        for PendingSend { send, .. } in &sends {
            let source = MessageSource::restore(&send.source_session_id, send.sender_origin)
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
                        &SendContext::restored(held.source, &held.send),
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

    /// Whether the lead is pausing or paused. Fails if its live runs cannot be read.
    pub(crate) async fn paused(&self, target: SessionId) -> Result<bool, SessionSendError> {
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
        task: &TaskCaller,
        id: QueueItemId,
        body: String,
        receipt: WriteStatement,
    ) -> Result<bool, SessionSendError> {
        debug_assert!(!task.child);
        let terminal = task.terminal.as_ref();
        let _hold = self.deliveries.acquire(session).await;
        // A terminal's id belongs to its provider. Looking up the id alone can pick the
        // wrong conversation when another provider or a hosted session uses the same id.
        let delivery = SessionMessageDelivery {
            message_id: id,
            target: if terminal.is_some() {
                SessionMessageTarget::Terminal(session.to_string())
            } else {
                SessionMessageTarget::Caller {
                    session_id: session,
                    conversation: task.conversation,
                }
            },
            sender: SessionMessageSender::Session(session),
            sender_name: session.to_string(),
            attachments: Vec::new(),
            kind: SessionMessageKind::TaskResult { body },
        };
        if let Some(provider) = terminal {
            let driver = self.directory.providers.lookup(provider)?;
            // There is no terminal transcript. Claim the notification before the
            // provider can take it, leaving no permission to resend after a crash.
            self.writer
                .write(vec![receipt])
                .await
                .map_err(SessionMessagingError::from)?;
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
            source: MessageSource::Hosted(session),
            target_session_id: session,
            sender_name: delivery.sender_name.clone(),
            target_name: session.to_string(),
            selected_conversation: Some(task.conversation),
            is_terminal_target: false,
            terminal_receiver: None,
            run_id: Some(task.run),
            tool_call_id: None,
            waiting: false,
            composer_mentions: None,
            composer_attachments: Vec::new(),
        };
        let send = payload_of(delivery, &context, SessionMessageState::Queued, None);
        self.write_move(send, &context, None, Progress::Initial(&[receipt]))
            .await?;
        if !self.paused(session).await? {
            self.drain_running(session).await?;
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

    // The same conversation must own both the receipt lookup and the next handoff.
    pub(super) fn recipient<'a>(
        listing: &'a SessionDirectoryListing,
        context: &SendContext,
        message: bool,
    ) -> Option<&'a SessionDirectoryEntry> {
        let target = context.target_session_id;
        listing.entries.iter().find(|entry| {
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
                && (!message
                    || context
                        .source
                        .peer_id()
                        .is_some_and(|source| !entry.identifies(&source)))
        })
    }

    pub(super) async fn hand_over(
        &self,
        mut delivery: SessionMessageDelivery,
        context: &SendContext,
        sender: Option<&ToolSender>,
        new_message: bool,
    ) -> Result<SessionMessageSent, SessionSendError> {
        let target = context.target_session_id;
        let task_changed = matches!(delivery.kind, SessionMessageKind::TaskResult { .. })
            .then(|| self.log.change_count(&target));
        let listing = self.directory.read_entries().await?;
        if new_message && context.composer_mentions.is_some() {
            self.require_writer(context.source.peer_id().ok_or(SessionSendError::Denied)?)
                .await?;
        }
        if !context.is_terminal_target {
            if new_message {
                self.require_writer(target).await?;
            } else if !self.can_drain(target, context.source).await? {
                return Ok(SessionMessageSent::Queued);
            }
        }
        let Some(entry) = Self::recipient(
            &listing,
            context,
            matches!(delivery.kind, SessionMessageKind::Message { .. }),
        ) else {
            if matches!(delivery.kind, SessionMessageKind::RequestUpdate { .. }) {
                // A lead switch can briefly leave no hosted entry. Nothing was sent.
                return Err(SessionSendError::RequestRefresh(
                    sidekicks_ipc::registry::HandlerError::Canceled,
                ));
            }
            if let Some(changed) = task_changed {
                self.wait_for_writer(target, false, Some(changed))?;
                return Ok(SessionMessageSent::Queued);
            }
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
        if matches!(context.source, MessageSource::Remote(_))
            && matches!(delivery.kind, SessionMessageKind::Message { .. })
        {
            self.check_remote_handoff(context, delivery.message_id)
                .await?;
        }
        admit_sender(sender).await?;
        let id = delivery.message_id;
        let result = match driver.deliver_session_message(delivery).await {
            // The message left the sender. Transfer it out of the dispatch queue
            // and keep the very same receipt ready for a late echo or recovery.
            Err(DriverError::Unanswered(_))
                if !matches!(
                    context.source,
                    MessageSource::Event(EventGrant::RequestWatch(_))
                ) =>
            {
                SessionMessageSent::Sent
            }
            result => result?,
        };
        if result == SessionMessageSent::Sent {
            self.states.accepted(&id.to_string());
            if task_changed.is_some() {
                let _subscribers = self.incoming.send(target);
            }
        } else if result == SessionMessageSent::Queued
            && let Some(changed) = task_changed
        {
            self.wait_for_writer(target, false, Some(changed))?;
        }
        Ok(result)
    }

    /// Record an answer a provider's held call consumed without starting another turn.
    pub(super) async fn record_held_reply(
        &self,
        delivery: SessionMessageDelivery,
        context: &SendContext,
    ) -> Result<(), SessionSendError> {
        let _hold = self.deliveries.acquire(context.target_session_id).await;
        if self
            .receipt(
                delivery.message_id,
                &delivery.sender,
                &delivery.target,
                context.source,
            )
            .await?
            .is_some()
        {
            return Ok(());
        }
        let send = payload_of(delivery, context, SessionMessageState::Delivered, None);
        self.write_move(send, context, None, Progress::Initial(&[]))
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
        let hold = self
            .deliveries
            .acquire_all(context.source.peer_id().into_iter().chain([target]))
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
            if matches!(context.source, MessageSource::Remote(_))
                && context.is_terminal_target
                && let Ok(id) = QueueItemId::new(&change.message_id)
                && self
                    .delivery(id)
                    .await?
                    .is_some_and(|row| !row.binding.outgoing && row.binding.terminal)
            {
                return self.record_remote_terminal(change).await;
            }
            // A reply still in flight when an exchange was interrupted cannot restart it.
            return Ok(false);
        };
        send.state = change.state;
        send.reason.clone_from(&change.reason);
        send.receiver_run_id = receiver_run_id;
        send.receiver_turn_number = change.peer_turn_number;
        send.starts_turn = change.starts_turn;
        if context.is_terminal_target {
            send.turn_record.clone_from(&change.turn_record);
        }
        if send.target_session_id != target
            || send.source_session_id != context.source.address()
            || send.receiver_conversation != context.selected_conversation
            || send.is_terminal_target != context.is_terminal_target
            || send.sender_origin != context.source.origin()
        {
            return Ok(false);
        }
        // Keep the original open until the opposite handoff owns its receipt.
        // A crash between these writes follows the same turn and finds the same answer id.
        if let Some(reply) = change.reply() {
            self.arrive_held(&hold, reply).await?;
        }
        self.write_move(send, context, receiver_run_id, Progress::Reading(&event_id))
            .await?;
        if change.state == SessionMessageState::Queued && !context.is_terminal_target {
            self.states.queued(&change.message_id);
            self.drain(target).await?;
        }
        Ok(true)
    }

    pub(super) async fn write_move(
        &self,
        mut send: SessionMessageUpdatedPayload,
        context: &SendContext,
        receiver_run_id: Option<RunId>,
        progress: Progress<'_>,
    ) -> Result<WireInstant, SessionSendError> {
        if matches!(context.source, MessageSource::Event(_)) && send.reason.is_some() {
            // Provider diagnostics can contain an echo of the external payload.
            send.reason = Some("The original conversation could not accept this event.".into());
        }
        let source = context.source.peer_id();
        let target = context.target_session_id;
        let initial = matches!(
            progress,
            Progress::Initial(_) | Progress::Submission { .. } | Progress::Peer(..)
        );
        if !initial {
            send.queued_for_resume = send.state == SessionMessageState::Queued
                && !context.is_terminal_target
                && self.paused(target).await?;
        }
        let arrival = (!initial
            && !context.is_terminal_target
            && matches!(
                send.state,
                SessionMessageState::Queued | SessionMessageState::Delivered
            ))
        .then(|| send.message_id.clone());
        let (sender_exists, receiver_exists, already_recorded) = self
            .directory
            .pool
            .read(ReadLength::Short, move |reader| {
                Ok::<_, SessionSendError>((
                    match source {
                        Some(id) => session_exists(reader, &id)?,
                        None => false,
                    },
                    session_exists(reader, &target)?,
                    match arrival {
                        Some(id) => has_message_body(reader, target, &id)?,
                        None => false,
                    },
                ))
            })
            .await?;
        let sender = matches!(context.source, MessageSource::Hosted(_)) && sender_exists;
        let receiver =
            !context.is_terminal_target && receiver_exists && (!sender || source != Some(target));
        let mut events = self.delivery_events(
            &send,
            sender,
            initial,
            receiver.then_some(ReceiverEvent {
                run_id: receiver_run_id,
                already_recorded,
            }),
        )?;
        let Some((envelope, options)) = events.first_mut() else {
            if matches!(context.source, MessageSource::Event(_))
                || matches!(context.source, MessageSource::Remote(_))
                    && matches!(send.content, Some(SessionMessageKind::Message { .. }))
            {
                return Err(SessionSendError::Denied);
            }
            if !context.is_terminal_target {
                return Err(SessionSendError::Denied);
            }
            return self.write_terminal(send, context, progress, initial).await;
        };
        let created_at = WireInstant::try_from(envelope.occurred_at.as_str().to_owned())
            .map_err(|error| SessionSendError::Internal(Box::new(error)))?;
        let writes = &mut options.transactional_prelude;
        if initial
            && matches!(
                send.state,
                SessionMessageState::Sent | SessionMessageState::Queued
            )
            && let Some(source) = source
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
            Progress::Initial(receipt) | Progress::Peer(receipt, _) => {
                writes.extend_from_slice(receipt);
                envelope.id.as_str()
            }
            Progress::Submission { tool, claim } => {
                writes.extend(claim.cloned());
                if send.state == SessionMessageState::Queued {
                    writes.extend(tool.and_then(|sender| sender.wait.clone()));
                }
                envelope.id.as_str()
            }
            Progress::Reading(id) | Progress::Recovering(id) => id,
            Progress::Continued(held) => held.source_event_id.as_str(),
        };
        if send.state == SessionMessageState::Delivered {
            // A steer can carry the run that absorbed it without opening a turn.
            let run = send
                .receiver_run_id
                .filter(|_| send.starts_turn)
                .map(|id| id.to_string());
            writes.extend(super::waits::wait_receipt(
                context,
                &send.message_id,
                send.turn_record.as_deref().or(run.as_deref()),
            ));
        }
        if send.state == SessionMessageState::Queued && !context.is_terminal_target {
            writes.push(session_takes_messages_statement(&target));
            // A provider explicitly returning a message has not taken it.
            // Only recovery of a lost answer transfers a pending reservation.
            writes.push(enqueue_statement(
                target,
                context.source,
                event_id,
                matches!(progress, Progress::Recovering(_)),
            ));
        }
        // Transfer the attempt count before removing the previous receipt.
        writes.push(open_send_statement(
            &send,
            event_id,
            envelope.id.as_str(),
            context.terminal_receiver.as_ref(),
        ));
        if matches!(context.source, MessageSource::Remote(_))
            && !initial
            && matches!(
                send.content,
                None | Some(SessionMessageKind::Message { .. })
            )
        {
            writes.push(super::peers::progress(&send)?);
        }
        if let Progress::Continued(held) = progress {
            writes.push(delivered_statement(held));
        }
        let count = match (&send.content, send.state) {
            (Some(SessionMessageKind::Message { .. }), SessionMessageState::Sent) => {
                // A provider giving back a send already counted it on its first handoff.
                !matches!(progress, Progress::Continued(held)
                    if held.send.state == SessionMessageState::Sent)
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
        if count
            && sender
            && receiver
            && !send.by_person
            && let Some(source) = source
        {
            writes.push(count_message_statement(
                source,
                target,
                envelope.id.as_str(),
            ));
        }
        if sender && !initial {
            writes.extend(Self::sender_notice(context, &send));
        }
        if let Progress::Submission {
            tool: Some(tool), ..
        } = progress
        {
            events[0].1.cancel_before_queue = Some(tool.cancel.clone());
        }
        if let Progress::Peer(_, cancel) = progress {
            events[0].1.cancel_before_queue = Some(cancel.clone());
        }
        self.log
            .append_together(events)
            .await
            .map_err(delivery_append_error)?;
        self.list_feed.refresh(source.into_iter().chain([target]));
        if matches!(context.source, MessageSource::Remote(_)) {
            self.receipt_changed();
        }
        if matches!(progress, Progress::Continued(_))
            && matches!(
                send.state,
                SessionMessageState::NotDelivered | SessionMessageState::Refused
            )
        {
            self.states.close(&send.message_id);
            self.end_queued_wait(
                &send.message_id,
                context,
                send.reason
                    .as_deref()
                    .unwrap_or("The message was not delivered."),
            );
        }
        if sender {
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

    /// Publish after commit so a reader following the notification can find the new state.
    pub(super) fn publish_progress(
        &self,
        context: &SendContext,
        state: SessionMessageState,
        reason: Option<String>,
        initial: bool,
        open: bool,
    ) {
        if let (MessageSource::Hosted(session_id), Some(run_id), Some(tool_call_id)) =
            (context.source, context.run_id, &context.tool_call_id)
        {
            self.run_states.publish_session_send(
                RunSessionSend {
                    session_id,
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
            drop(service.deliveries.acquire(context.target_session_id).await);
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

pub(super) fn payload_of(
    delivery: SessionMessageDelivery,
    context: &SendContext,
    state: SessionMessageState,
    reason: Option<String>,
) -> SessionMessageUpdatedPayload {
    SessionMessageUpdatedPayload {
        message_id: delivery.message_id.to_string(),
        source_session_id: context.source.address(),
        target_session_id: context.target_session_id,
        source_name: context.sender_name.clone(),
        target_name: context.target_name.clone(),
        waiting: context.waiting,
        queued_for_resume: false,
        sender_origin: context.source.origin(),
        receiver_conversation: context.selected_conversation,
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
