//! A hosted delivery waits on its own conversation. An independent terminal
//! recipient keeps its verified provider route. No delivery lock crosses a wait.

use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::ownership::ConversationWriter;
use sidekicks_provider::driver::session_messages::{WriterRead, require_desktop_writer};
use sidekicks_session::messaging::paused_queue::PausedMessages;
use sidekicks_std::mutex_lock::lock;

use super::SessionMessageService;
use super::send::SessionSendError;

impl SessionMessageService {
    async fn writer_for_delivery(
        &self,
        target: SessionId,
        read: WriterRead,
    ) -> Result<ConversationWriter, SessionSendError> {
        let sessions = self.sessions.upgrade().ok_or(SessionSendError::Denied)?;
        sessions
            .conversation_writer(target, read)
            .await
            .map_err(|error| SessionSendError::Internal(Box::new(error)))
    }

    /// A new desktop submission may not join a queue held for another writer.
    pub(super) async fn require_writer(&self, target: SessionId) -> Result<(), SessionSendError> {
        let owner = self
            .writer_for_delivery(target, WriterRead::Current)
            .await?;
        Ok(require_desktop_writer(target, owner)?)
    }

    /// A previously accepted submission, answer or reminder stays in the existing
    /// queue. Only its first blocked delivery needs a waiter, even across a pause.
    pub(super) async fn can_drain(&self, target: SessionId) -> Result<bool, SessionSendError> {
        if self
            .writer_for_delivery(target, WriterRead::Current)
            .await?
            == ConversationWriter::Available
        {
            return Ok(true);
        }
        if !lock(&self.waiting_for_writer).insert(target) {
            return Ok(false);
        }
        let service = self.own.upgrade().ok_or(SessionSendError::Denied)?;
        tokio::spawn(async move {
            let ready = service
                .stop
                .run_until_cancelled(service.await_writer(target))
                .await;
            lock(&service.waiting_for_writer).remove(&target);
            match ready {
                Some(Ok(true)) => {
                    // Resume takes the delivery gate and checks the head, pause,
                    // writer and all outstanding receipts again before sending.
                    if let Err(error) = service.resume(target).await {
                        tracing::error!(session_id = %target, %error, "could not resume held messages");
                    }
                }
                Some(Err(error)) => {
                    tracing::error!(session_id = %target, %error, "could not check the receiving conversation");
                }
                Some(Ok(false)) | None => {}
            }
        });
        Ok(false)
    }

    async fn await_writer(&self, target: SessionId) -> Result<bool, SessionSendError> {
        let mut changes = self.log.change_count(&target);
        let mut refreshes = self.list_feed.refreshes();
        while self.open_sessions.is_open(target) && self.accepting(target).await? {
            let writer = self
                .writer_for_delivery(target, WriterRead::Current)
                .await?;
            if writer == ConversationWriter::Available {
                return Ok(true);
            }
            let released = async {
                if writer == ConversationWriter::External
                    && self
                        .writer_for_delivery(target, WriterRead::AfterExit)
                        .await?
                        == ConversationWriter::Available
                {
                    return Ok::<_, SessionSendError>(());
                }
                // Unverified ownership (including a failed exit observation)
                // needs new evidence, never another immediate attempt.
                refreshes
                    .changed()
                    .await
                    .map_err(|error| SessionSendError::Internal(Box::new(error)))
            };
            tokio::select! {
                changed = changes.changed() => if changed.is_err() { return Ok(false); },
                result = released => result?,
            }
        }
        Ok(false)
    }
}
