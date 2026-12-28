//! A hosted delivery waits on its own conversation. An independent terminal
//! recipient keeps its verified provider route. No delivery lock crosses a wait.

use std::error::Error;

use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::ownership::ConversationWriter;
use sidekicks_ipc::redaction::RedactedError;
use sidekicks_provider::driver::session_messages::{WriterRead, require_desktop_writer};
use sidekicks_session::messaging::paused_queue::{
    MessageSource, PausedMessages, QueueHead, next_held,
};
use sidekicks_session::queue_store::QueueItemReader;
use sidekicks_std::mutex_lock::lock;
use sidekicks_store::database::connection::read_pool::ReadLength;
use tokio::sync::watch;

use super::send::SessionSendError;
use super::{SessionDirectory, SessionMessageService};

impl SessionDirectory {
    pub(super) fn delivery_head(
        &self,
        reader: &rusqlite::Connection,
        target: SessionId,
    ) -> Result<QueueHead, SessionSendError> {
        next_held(reader, target, || {
            Ok(self
                .addressed_lead(reader, target)?
                .map(|(_, reference)| reference))
        })
    }
}

impl SessionMessageService {
    pub(super) async fn delivery_head(
        &self,
        target: SessionId,
    ) -> Result<QueueHead, SessionSendError> {
        let directory = std::sync::Arc::clone(&self.directory);
        self.directory
            .pool
            .read(ReadLength::Short, move |reader| {
                directory.delivery_head(reader, target)
            })
            .await
    }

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

    /// A queued external event cannot steer a running turn, answer a question or
    /// enter a lead held by an undo or compaction.
    async fn lead_idle(&self, target: SessionId) -> Result<bool, SessionSendError> {
        self.directory
            .pool
            .read(ReadLength::Short, move |reader| {
                QueueItemReader::new(reader)
                    .can_start_daemon_turn(&target)
                    .map_err(SessionSendError::from)
            })
            .await
    }

    pub(super) fn lead_release(
        &self,
        target: SessionId,
    ) -> Result<Option<watch::Receiver<()>>, SessionSendError> {
        Ok(self
            .queue
            .upgrade()
            .ok_or(SessionSendError::Denied)?
            .delivery()
            .lead_release(target))
    }

    /// A previously accepted submission, answer or reminder stays in the existing
    /// queue. Only its first blocked delivery needs a waiter, even across a pause.
    pub(super) async fn can_drain(
        &self,
        target: SessionId,
        source: MessageSource,
    ) -> Result<bool, SessionSendError> {
        let idle = matches!(source, MessageSource::Event(_));
        if self
            .writer_for_delivery(target, WriterRead::Current)
            .await?
            == ConversationWriter::Available
            && (!idle || self.lead_release(target)?.is_none() && self.lead_idle(target).await?)
        {
            return Ok(true);
        }
        self.wait_for_writer(target, idle, None)?;
        Ok(false)
    }

    /// An idle admission lost a race. Observe the release, never loop on a
    /// provider's busy answer without a fresh signal.
    pub(super) fn wait_for_writer(
        &self,
        target: SessionId,
        idle: bool,
        changed: Option<watch::Receiver<u64>>,
    ) -> Result<(), SessionSendError> {
        if !lock(&self.waiting_for_writer).insert(target) {
            return Ok(());
        }
        let service = self.own.upgrade().ok_or(SessionSendError::Denied)?;
        tokio::spawn(async move {
            let ready = service
                .stop
                .run_until_cancelled(service.await_writer(target, idle, changed))
                .await;
            lock(&service.waiting_for_writer).remove(&target);
            match ready {
                Some(Ok(true)) => {
                    // Resume takes the delivery gate and checks the head, pause,
                    // writer and all outstanding receipts again before sending.
                    if let Err(error) = service.resume(target).await {
                        tracing::error!(
                            session_id = %target,
                            error = &RedactedError::new(error.as_ref()) as &(dyn Error + 'static),
                            "could not resume held messages"
                        );
                    }
                }
                Some(Err(error)) => {
                    tracing::error!(
                        session_id = %target,
                        error = &RedactedError::new(&error) as &(dyn Error + 'static),
                        "could not check the receiving conversation"
                    );
                }
                Some(Ok(false)) | None => {}
            }
        });
        Ok(())
    }

    async fn await_writer(
        &self,
        target: SessionId,
        idle: bool,
        after_busy: Option<watch::Receiver<u64>>,
    ) -> Result<bool, SessionSendError> {
        let mut blocked = after_busy.is_some();
        let mut changes = after_busy.unwrap_or_else(|| self.log.change_count(&target));
        let mut refreshes = self.list_feed.refreshes();
        while self.open_sessions.is_open(target) && self.accepting(target).await? {
            let head = self.delivery_head(target).await?;
            if (head.withheld && head.next.is_none()) || (blocked && !idle) {
                blocked = false;
                tokio::select! {
                    changed = changes.changed() => if changed.is_err() {return Ok(false);},
                    changed = refreshes.changed() => if changed.is_err() {return Ok(false);},
                }
                continue;
            }
            if idle {
                let release = self.lead_release(target)?;
                if blocked || release.is_some() || !self.lead_idle(target).await? {
                    blocked = false;
                    let released = async {
                        if let Some(mut release) = release {
                            // The last holder closes the sender.
                            drop(release.changed().await);
                        } else {
                            std::future::pending::<()>().await;
                        }
                    };
                    tokio::select! {
                        changed = changes.changed() => if changed.is_err() { return Ok(false); },
                        () = released => {}
                    }
                    continue;
                }
                // A revocation can remove the last external event while waiting for
                // another writer. Release the waiter without needing that writer to exit.
                if !head
                    .next
                    .is_some_and(|held| matches!(held.source, MessageSource::Event(_)))
                {
                    return Ok(true);
                }
            }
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
