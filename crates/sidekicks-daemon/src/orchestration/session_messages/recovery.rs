//! Follow the same provider turn after restart without replaying a send.

use std::error::Error;

use futures::future::{BoxFuture, select_all};
use sidekicks_contracts::event::envelope::DAEMON_SCOPE_SENTINEL_SESSION_ID;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::queue::QueueItemId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::messaging::{
    SessionMessageKind, SessionMessageState, SessionMessageUpdatedPayload, SessionWaitEnd,
};
use sidekicks_ipc::redaction::RedactedError;
use sidekicks_provider::driver::run_control::FindTakenMessagesParams;
use sidekicks_provider::driver::session_messages::{
    EventGrant, SessionMessageReceipt, TerminalTurn,
};
use sidekicks_provider::port::session_message_reading_publisher::{
    SessionMessageReading, SessionMessageReadingPublisher,
};
use sidekicks_session::messaging::paused_queue::{
    MessageSource, PendingSend, receiver_record, request_attempt,
};
use sidekicks_session::messaging::webhooks::WebhookTarget;
use sidekicks_session::run::read::RunStateReader;
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::events::session::read::session_read_bound;

use super::SessionMessageService;
use super::send::SessionSendError;
use super::states::SendContext;
use super::waits::HostedWait;

/// Work reserved before live callback admission. Provider reads wait for run recovery.
pub(crate) struct MessageRecovery {
    waits: Vec<sidekicks_session::messaging::waits::SessionWait>,
    pending: Vec<SessionMessageUpdatedPayload>,
    tasks: Vec<(SendContext, String)>,
    questions: Vec<(SessionId, QueueItemId)>,
}

impl SessionMessageService {
    /// Track the chain through the whole run, even when the message joined a running turn.
    pub(super) fn track_chain(&self, session: SessionId, run: RunId, chain: Vec<String>) {
        if !self.states.remember_chain(session, run, chain) {
            return;
        }
        let Some(service) = self.own.upgrade() else {
            return;
        };
        tokio::spawn(async move {
            let mut changed = service.log.change_count(&session);
            let mut deleted = service.log.change_count(&DAEMON_SCOPE_SENTINEL_SESSION_ID);
            loop {
                let live = service
                    .directory
                    .pool
                    .read(ReadLength::Short, move |reader| {
                        Ok::<_, SessionSendError>(
                            RunStateReader::new(reader)
                                .read_run(&run)?
                                .is_some_and(|row| {
                                    row.session_id == session && !row.state.is_terminal()
                                }),
                        )
                    })
                    .await;
                match live {
                    Ok(false) => break,
                    Err(error) => {
                        tracing::error!(
                            error = &RedactedError::new(&error) as &(dyn Error + 'static),
                            "could not follow the incoming session chain"
                        );
                        break;
                    }
                    Ok(true) => {}
                }
                tokio::select! {
                    ()=service.stop.cancelled()=>break,
                    result=changed.changed()=>if result.is_err(){break},
                    result=deleted.changed()=>if result.is_err(){break},
                }
            }
            service.states.release_chain(session, run);
        });
    }

    /// Recover the original sender and provider receipt for each in-flight message.
    pub(crate) async fn prepare_recovery(
        &self,
    ) -> Result<MessageRecovery, Box<dyn Error + Send + Sync>> {
        self.recover_outbox_files().await?;
        self.recover_notes().await?;
        let waits = self.reserve_waits().await?;
        let mut tasks = Vec::new();
        let mut pending = Vec::new();
        for PendingSend { send, receiver } in self.outstanding().await? {
            let sender = MessageSource::restore(&send.source_session_id, send.sender_origin)
                .map_err(|error| SessionSendError::Internal(Box::new(error)))?;
            let mut context = self.restore_sender(sender, &send).await?;
            context.terminal_receiver = receiver;
            if !send.is_terminal_target
                && matches!(&send.content, Some(SessionMessageKind::TaskResult { .. }))
            {
                tasks.push((context, send.message_id));
                continue;
            }
            let run = send.receiver_run_id.filter(|_| send.starts_turn);
            let turn = send
                .turn_record
                .clone()
                .or_else(|| run.map(|id| id.to_string()));
            if self.states.restore(&send, context, run, turn) {
                pending.push(send);
            }
        }
        let questions = self
            .directory
            .pool
            .read(ReadLength::Short, |reader| {
                sidekicks_session::messaging::receipts::pending_questions(reader)
                    .map_err(SessionSendError::from)
            })
            .await?;
        Ok(MessageRecovery {
            waits,
            pending,
            tasks,
            questions,
        })
    }

    /// Listen before looking up a terminal. A provider that starts its own
    /// observer takes over immediately. Others can be checked after a registry
    /// change or a new directory ownership reading.
    pub(super) fn terminal_changes(&self) -> Vec<BoxFuture<'static, ()>> {
        let mut changes = self
            .directory
            .providers
            .drivers()
            .map(|(_, driver)| driver.when_terminal_sessions_change())
            .collect::<Vec<_>>();
        let mut refreshes = self.list_feed.refreshes();
        changes.push(Box::pin(async move {
            let _closed = refreshes.changed().await;
        }));
        changes
    }

    /// Resume the startup snapshot only. Calls admitted since then own their own observers.
    pub(crate) async fn recover(
        self: &std::sync::Arc<Self>,
        restored: MessageRecovery,
        tasks: &crate::agent_tools::tasks::BackgroundTasks,
    ) -> Result<(), Box<dyn Error + Send + Sync>> {
        self.restore_inboxes()?;
        self.follow_restored(restored.waits).await?;
        for (context, message) in restored.tasks {
            self.recover_task_result(&context, message).await?;
        }
        tasks.recover_questions(restored.questions).await;
        self.follow_receipts(restored.pending);
        self.recover_deliveries().await?;
        self.arm_reminders().await;
        Ok(())
    }

    pub(super) fn follow_receipts(&self, pending: Vec<SessionMessageUpdatedPayload>) {
        // Register all members of merged turns before following any replies.
        // Provider reads are serialized off the startup path.
        if !pending.is_empty()
            && let Some(service) = self.own.upgrade()
        {
            tokio::spawn(async move {
                let mut remaining = pending
                    .into_iter()
                    .map(|mut send| {
                        let message =
                            matches!(send.content, Some(SessionMessageKind::Message { .. }));
                        // Only the original route and kind are needed between terminal readings.
                        if send.is_terminal_target {
                            send.content = None;
                            send.attachments.clear();
                        }
                        (send, message)
                    })
                    .collect::<Vec<_>>();
                while !remaining.is_empty() {
                    let mut changes = service.terminal_changes();
                    let mut delivered = Vec::new();
                    let mut awaiting_evidence = Vec::new();
                    for (mut send, message) in remaining {
                        if matches!(
                            send.state,
                            SessionMessageState::Sent
                                | SessionMessageState::Held
                                | SessionMessageState::Queued
                        ) {
                            let result = {
                                let recheck = service.recheck(&mut send, message, &mut changes);
                                service
                                    .stop
                                    .run_until_cancelled(std::pin::pin!(recheck))
                                    .await
                            };
                            match result {
                                None => return,
                                Some(Ok(true)) => {
                                    awaiting_evidence.push((send, message));
                                    continue;
                                }
                                Some(Ok(false)) => {}
                                Some(Err(error)) => {
                                    tracing::warn!(
                                        error =
                                            &RedactedError::new(&error) as &(dyn Error + 'static),
                                        "could not confirm a session message after restart"
                                    );
                                    if send.is_terminal_target
                                        && matches!(
                                            send.state,
                                            SessionMessageState::Sent
                                                | SessionMessageState::Held
                                                | SessionMessageState::Queued
                                        )
                                    {
                                        awaiting_evidence.push((send, message));
                                    }
                                    continue;
                                }
                            }
                        }
                        if send.state == SessionMessageState::Delivered
                            && send.starts_turn
                            && message
                        {
                            if let Some(run) = send.receiver_run_id
                                && let Some(SessionMessageKind::Message { hop_chain, .. }) =
                                    &send.content
                            {
                                service.track_chain(send.target_session_id, run, hop_chain.clone());
                            }
                            delivered.push(send);
                        }
                    }
                    for send in delivered {
                        service.follow_answer(send);
                    }
                    remaining = awaiting_evidence;
                    if remaining.is_empty()
                        || service
                            .stop
                            .run_until_cancelled(select_all(changes))
                            .await
                            .is_none()
                    {
                        return;
                    }
                }
            });
        }
    }

    // A normal send never goes back through dispatch here.
    // True means a terminal or a held reminder is waiting for fresh delivery evidence.
    async fn recheck(
        &self,
        send: &mut SessionMessageUpdatedPayload,
        message: bool,
        changes: &mut Vec<BoxFuture<'static, ()>>,
    ) -> Result<bool, SessionSendError> {
        let message_id = send.message_id.clone();
        let Some(context) = self.states.context(&message_id) else {
            return Ok(false);
        };
        let target = send.target_session_id;
        let id = QueueItemId::new(&message_id)
            .map_err(|error| SessionSendError::Internal(Box::new(error)))?;
        let mut opening = None;
        let mut receipt = None;
        let mut reminder = None;
        if !send.is_terminal_target {
            if (self.directory.read_damaged_from_sequence)(&target).is_some() {
                return Ok(false);
            }
            let bound =
                session_read_bound(&*self.directory.read_damaged_from_sequence, &target, None);
            let original = send.clone();
            let Some((row, run)) = self
                .directory
                .pool
                .read(ReadLength::Short, move |reader| {
                    receiver_record(reader, &original, bound).map_err(SessionSendError::from)
                })
                .await?
            else {
                return Ok(false);
            };
            opening = run;
            match row.state {
                SessionMessageState::Delivered => {
                    receipt = Some(SessionMessageReceipt::Delivered {
                        turn_record: row
                            .receiver_run_id
                            .filter(|_| row.starts_turn)
                            .map(|run| run.to_string()),
                    });
                }
                SessionMessageState::NotDelivered => receipt = Some(SessionMessageReceipt::Absent),
                SessionMessageState::Sent => {
                    // Codex can hold a reminder until a tool boundary without having
                    // written it yet. A still-running turn cannot prove absence.
                    if context.source == MessageSource::Hosted(target)
                        && matches!(row.content, Some(SessionMessageKind::Reminder { .. }))
                    {
                        reminder = Some(self.log.change_count(&target));
                    }
                }
                SessionMessageState::Held => {}
                SessionMessageState::Refused => {
                    let reading = SessionMessageReading::Refused {
                        message_id,
                        reason: row.reason,
                        drop_reason: None,
                    };
                    if let Some(change) = self.states.read(&reading, Some(send)) {
                        self.advance(change).await?;
                    }
                    return Ok(false);
                }
                SessionMessageState::Queued | SessionMessageState::Replied => return Ok(false),
            }
        }
        if send.is_terminal_target {
            // Reopen only the provider and home selected before handoff, including
            // when the process left the directory before the first echo.
            let (Some(reference), Some(receiver)) =
                (context.selected_conversation, &context.terminal_receiver)
            else {
                return Ok(false);
            };
            if (!send.by_person && target != reference)
                || (message
                    && context
                        .source
                        .peer_id()
                        .is_none_or(|id| id == reference || id == target))
            {
                return Ok(false);
            }
            let observed = if let Some(record) = &send.turn_record {
                let Ok(turn) = serde_json::from_str::<TerminalTurn>(record) else {
                    return Ok(false);
                };
                if !message
                    || !turn.belongs_to(reference, &receiver.provider)
                    || turn.conversation != receiver.conversation
                {
                    return Ok(false);
                }
                Some(turn.turn)
            } else {
                None
            };
            let driver = self.directory.providers.lookup(&receiver.provider)?;
            receipt = Some(
                driver
                    .terminal_message_receipt(
                        reference,
                        id,
                        message,
                        receiver.conversation.clone(),
                        observed,
                    )
                    .await?,
            );
        }
        let receipt = match receipt {
            Some(receipt) => receipt,
            None => match self.provider_receipt(&context, message, id, opening).await {
                Ok(receipt) => receipt,
                Err(error) if reminder.is_some() => {
                    tracing::warn!(
                        error = &RedactedError::new(&error) as &(dyn Error + 'static),
                        "could not confirm a reminder after restart"
                    );
                    SessionMessageReceipt::Unconfirmed
                }
                Err(error) => return Err(error),
            },
        };
        if let SessionMessageReceipt::Awaiting(changed) = receipt {
            changes.push(changed);
            return Ok(true);
        }
        if matches!(receipt, SessionMessageReceipt::Unconfirmed) {
            if let Some(mut changed) = reminder {
                changes.push(Box::pin(async move {
                    let _closed = changed.changed().await;
                }));
                return Ok(true);
            }
            return Ok(send.is_terminal_target);
        }
        // Only a verified absence in the original provider's history can give back
        // this claim. The ordinary queue owns pause, writer checks and the same id.
        let reading = if reminder.is_some() && matches!(receipt, SessionMessageReceipt::Absent) {
            SessionMessageReading::GivenBack { message_id }
        } else if let Some(reading) = receipt.reading(message_id, message) {
            reading
        } else {
            return Ok(false);
        };
        let Some(change) = self.states.read(&reading, Some(send)) else {
            return Ok(false);
        };
        send.state = change.state;
        send.starts_turn = change.starts_turn;
        if send.is_terminal_target {
            send.turn_record.clone_from(&change.turn_record);
        } else {
            send.receiver_run_id = change
                .turn_record
                .as_deref()
                .and_then(|id| RunId::new(id).ok());
        }
        self.advance(change).await?;
        Ok(false)
    }

    /// The queue transfer already committed the receipt and wait binding.
    /// Release its gate before the wait can send a wake in the opposite direction.
    pub(super) fn resume_receipt(
        &self,
        send: SessionMessageUpdatedPayload,
        context: SendContext,
        turn: Option<String>,
    ) {
        let reading = SessionMessageReading::Delivered {
            message_id: send.message_id.clone(),
            turn_record: turn.clone(),
        };
        let Some(change) = self.states.read(&reading, None) else {
            return;
        };
        let Some(service) = self.own.upgrade() else {
            return;
        };
        tokio::spawn(async move {
            drop(service.deliveries.acquire(send.target_session_id).await);
            if context.waiting
                && let Err(error) = service
                    .follow_delivery(&send.message_id, &context, turn)
                    .await
            {
                tracing::error!(
                    error = &RedactedError::new(&error) as &(dyn Error + 'static),
                    "could not follow a recovered delivery"
                );
            }
            if change.starts_turn {
                service.follow_answer(send);
            }
        });
    }

    pub(super) async fn request_attempt(
        &self,
        context: &SendContext,
        id: QueueItemId,
    ) -> Result<Option<WebhookTarget>, SessionSendError> {
        let session = context.target_session_id;
        let source = context.source;
        self.directory
            .pool
            .read(ReadLength::Short, move |reader| {
                request_attempt(reader, session, source, id).map_err(SessionSendError::from)
            })
            .await
    }

    pub(super) async fn provider_receipt(
        &self,
        context: &SendContext,
        message: bool,
        id: QueueItemId,
        opening: Option<RunId>,
    ) -> Result<SessionMessageReceipt, SessionSendError> {
        let listing = self.directory.read_entries().await?;
        let Some(entry) = Self::recipient(&listing, context, message) else {
            return Ok(SessionMessageReceipt::Unconfirmed);
        };
        let driver = self.directory.providers.lookup(&entry.provider)?;
        if matches!(
            context.source,
            MessageSource::Event(EventGrant::RequestWatch(_))
        ) {
            // An echo must belong to the provider and home that actually took the
            // attempt. A miss cannot establish absence after an account change.
            let Some(attempt) = self.request_attempt(context, id).await? else {
                return Ok(SessionMessageReceipt::Unconfirmed);
            };
            if entry.reference() != Some(attempt.conversation) || entry.provider != attempt.provider
            {
                return Ok(SessionMessageReceipt::Unconfirmed);
            }
        } else if context.selected_conversation.is_none() && opening.is_none() {
            // A first prompt may have had no conversation yet. Its own
            // checkpoint must then identify it before we can trust a match.
            return Ok(SessionMessageReceipt::Unconfirmed);
        }
        let found = driver
            .find_taken_messages(FindTakenMessagesParams {
                session_id: context.target_session_id,
                run_id: opening,
                target: None,
                message_ids: vec![id],
            })
            .await?;
        let current = self.directory.read_entries().await?;
        let Some(owner) = Self::recipient(&current, context, message) else {
            return Ok(SessionMessageReceipt::Unconfirmed);
        };
        if owner.reference() != entry.reference() || owner.provider != entry.provider {
            return Ok(SessionMessageReceipt::Unconfirmed);
        }
        Ok(if found.taken == [id] {
            SessionMessageReceipt::Delivered {
                turn_record: opening.map(|run| run.to_string()),
            }
        } else if found.unreadable.is_empty()
            && found.taken.is_empty()
            && context.selected_conversation.is_some()
        {
            SessionMessageReceipt::Absent
        } else {
            SessionMessageReceipt::Unconfirmed
        })
    }

    fn follow_answer(&self, send: SessionMessageUpdatedPayload) {
        let Some(service) = self.own.upgrade() else {
            return;
        };
        let target = send.target_session_id;
        let run = send.receiver_run_id.filter(|_| !send.is_terminal_target);
        let Some(turn_record) = run.map(|id| id.to_string()).or(send.turn_record) else {
            return;
        };
        let message_id = send.message_id;
        tokio::spawn(async move {
            let answer = async {
                if let Some(run) = run {
                    return service
                        .observe_hosted(target, HostedWait::Reply(run, &message_id))
                        .await;
                }
                if send.is_terminal_target
                    && let Ok(turn) = serde_json::from_str::<TerminalTurn>(&turn_record)
                    && let Some(reference) = send.receiver_conversation
                    && service
                        .states
                        .context(&message_id)
                        .and_then(|context| context.terminal_receiver)
                        .is_some_and(|receiver| {
                            turn.belongs_to(reference, &receiver.provider)
                                && turn.conversation == receiver.conversation
                        })
                    && (send.by_person || reference == target)
                {
                    let driver = service.directory.providers.lookup(&turn.provider)?;
                    return Ok(driver.wait_for_terminal_turn(reference, turn).await?);
                }
                Ok(None)
            };
            let Some(end) = service.stop.run_until_cancelled(answer).await else {
                return;
            };
            let reading = match end {
                Ok(Some(SessionWaitEnd::Finished { answer })) => SessionMessageReading::Answered {
                    message_id,
                    turn_record,
                    answer: Some(answer),
                },
                Ok(Some(SessionWaitEnd::Failed { notice })) => SessionMessageReading::Failed {
                    message_id,
                    turn_record,
                    notice,
                },
                Ok(Some(SessionWaitEnd::NotFound {})) => SessionMessageReading::Failed {
                    message_id,
                    turn_record,
                    notice: "The original receiving turn is no longer available.".into(),
                },
                Ok(
                    None | Some(SessionWaitEnd::NeedsPerson { .. } | SessionWaitEnd::Deleted {}),
                ) => return,
                Err(error) => {
                    tracing::warn!(
                        error = &RedactedError::new(&error) as &(dyn Error + 'static),
                        "could not read a session reply after restart"
                    );
                    return;
                }
            };
            service.publish(reading);
        });
    }
}
