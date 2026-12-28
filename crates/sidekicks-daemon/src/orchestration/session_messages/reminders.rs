//! One wall-clock timer covers reminders across sessions, including overdue notes on restart.

use std::error::Error;
use std::sync::Arc;
use std::time::SystemTime;

use futures::future::BoxFuture;
use jiff::Timestamp;
use jiff::tz::TimeZone;
use sidekicks_contracts::run::queue::QueueItemId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_ipc::redaction::RedactedError;
use sidekicks_provider::driver::session_messages::{
    SessionMessageDelivery, SessionMessageKind, SessionMessageSender, SessionMessageTarget,
};
use sidekicks_provider::port::session_message_reading_publisher::{
    SessionMessageReading, SessionMessageReadingPublisher,
};
use sidekicks_session::messaging::SessionMessagingError;
use sidekicks_session::messaging::paused_queue::{MessageSource, read_open_send};
use sidekicks_std::scheduler::armed_instant::{ArmedInstant, InstantJob};
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::events::session::ownership::SESSION_WRITES;

use super::SessionMessageService;
use super::send::SessionSendError;

impl SessionMessageService {
    /// Persist before rearming, so an interruption between the two loses no reminder.
    pub(crate) async fn remind(
        self: &Arc<Self>,
        session: SessionId,
        note: FreeFormText<{ usize::MAX }>,
        due: Timestamp,
    ) -> Result<(), SessionMessagingError> {
        self.reminders.set(&session, note, due).await?;
        self.arm_reminders().await;
        Ok(())
    }

    // The driver may reach a boundary before its handoff has returned. The same
    // delivery gate orders this read after the transfer from the queue to the open send.
    pub(super) async fn read_reminder(
        &self,
        session: SessionId,
        id: QueueItemId,
    ) -> Result<Option<SessionMessageDelivery>, SessionSendError> {
        let _hold = self.deliveries.acquire(session).await;
        let key = id.to_string();
        let Some(context) = self.states.context(&key) else {
            return Ok(None);
        };
        let source = MessageSource::Hosted(session);
        if self.stop.is_cancelled()
            || context.source != source
            || context.target_session_id != session
            || !self.accepting(session).await?
        {
            return Ok(None);
        }
        if self.paused(session).await? || !self.can_drain(session, source).await? {
            self.publish(SessionMessageReading::GivenBack { message_id: key });
            return Ok(None);
        }
        self.directory
            .pool
            .read(ReadLength::Short, move |reader| {
                let Some((_, send)) = read_open_send(reader, &key)? else {
                    return Ok(None);
                };
                let Some(kind @ SessionMessageKind::Reminder { .. }) = send.content else {
                    return Err(SessionSendError::Denied);
                };
                if send.message_id != key
                    || send.receiver_conversation != context.selected_conversation
                    || send.target_session_id != session
                    || send.source_session_id != source.address()
                    || send.sender_origin != source.origin()
                    || send.is_terminal_target
                {
                    return Err(SessionSendError::Denied);
                }
                Ok(Some(SessionMessageDelivery {
                    target: SessionMessageTarget::Hosted(session),
                    sender: SessionMessageSender::Session(session),
                    sender_name: send.source_name,
                    message_id: id,
                    attachments: send.attachments,
                    kind,
                }))
            })
            .await
    }

    /// Refresh after a committed schedule, ownership change or session purge.
    pub(crate) async fn arm_reminders(self: &Arc<Self>) {
        let _arming = self.arming.lock().await;
        match self.reminders.earliest_due().await {
            Ok(next) => ArmedInstant::arm(
                self,
                next.map(|due| {
                    SystemTime::from(due.timestamp().expect("a stored reminder has a time"))
                }),
            ),
            Err(error) => {
                tracing::warn!(
                    error = &RedactedError::new(&error) as &(dyn Error + 'static),
                    "could not refresh the next reminder"
                );
                // A later job cannot cover an earlier reminder that just committed.
                ArmedInstant::schedule_retry_after_failure(self);
            }
        }
    }
}

impl InstantJob for SessionMessageService {
    fn armed_instant(&self) -> &ArmedInstant {
        &self.alarm
    }

    fn fire(
        self: Arc<Self>,
        instant: SystemTime,
    ) -> BoxFuture<'static, Result<(), Box<dyn std::error::Error + Send + Sync>>> {
        Box::pin(async move {
            let mut failure = None;
            // Freeze the cutoff for this pass. A failed delivery stays for retry without
            // preventing other overdue notes, even those with the very same deadline.
            let through = Timestamp::try_from(instant)?.max(Timestamp::now());
            let mut after = None;
            loop {
                let page = self.reminders.due_by(through, after).await?;
                if page.is_empty() {
                    break;
                }
                after = page.last().cloned();
                for key in page {
                    if self.stop.is_cancelled() {
                        return Ok(());
                    }
                    // Capture can start after the page read. Recheck the durable owner
                    // under admission and keep the hold through receipt and removal.
                    let _owner = SESSION_WRITES.read(key.session_id).await;
                    let Some(due) = self.reminders.read(key).await? else {
                        continue;
                    };
                    let when = |time: &sidekicks_contracts::wire::instant::WireInstant| {
                        time.timestamp()
                            .expect("a stored reminder has a time")
                            .to_zoned(TimeZone::system())
                    };
                    let message = SessionMessageKind::Reminder {
                        set_at: when(&due.set_at),
                        due_at: when(&due.due_at),
                        note: due.note.into_string(),
                    };
                    match self
                        .arrive(
                            due.session_id,
                            false,
                            MessageSource::Hosted(due.session_id),
                            "Reminder".into(),
                            message,
                            due.id.message_id(),
                        )
                        .await
                    {
                        Ok(()) => {
                            self.reminders.remove(due.id).await?;
                        }
                        Err(error) => {
                            failure = Some(error);
                        }
                    }
                }
            }
            if let Some(error) = failure {
                return Err(error.into());
            }
            self.arm_reminders().await;
            Ok(())
        })
    }

    fn rearm(self: Arc<Self>) -> BoxFuture<'static, ()> {
        Box::pin(async move {
            self.arm_reminders().await;
        })
    }
}
