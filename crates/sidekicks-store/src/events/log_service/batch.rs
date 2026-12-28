//! Compose a whole batch before queueing. A transfer can validate the same
//! batch while a refusal can still return ownership to the original device.

use super::{
    ComposedWrite, EventAppendError, EventLogAppendOptions, EventLogAppendReceipt, EventLogService,
    SESSION_APPEND_LOCK, SessionId, UnsequencedEventEnvelope, WriteJob, committed,
};

impl EventLogService {
    /// Appends each of `appends`, its preceding events before it, in one write that stores all of
    /// them or none, and returns once it committed, with one receipt per append in the given order.
    /// Each append may be of another session, its rows at that session's next sequences; every
    /// session's append lock is held, taken in session-id order whatever the given order, while
    /// the write is queued. Each append is checked and refused as [`EventLogService::append`]
    /// says; a refused statement's index counts across the whole write's statements, which keep
    /// the given order.
    pub async fn append_together(
        &self,
        appends: Vec<(UnsequencedEventEnvelope, EventLogAppendOptions)>,
    ) -> Result<Vec<EventLogAppendReceipt>, EventAppendError> {
        self.prepare_together(appends)?.await
    }

    /// Refuse invalid or oversized batches before taking locks. Await the returned
    /// future to queue the batch and receive its commit result.
    pub(crate) fn prepare_together(
        &self,
        appends: Vec<(UnsequencedEventEnvelope, EventLogAppendOptions)>,
    ) -> Result<
        impl Future<Output = Result<Vec<EventLogAppendReceipt>, EventAppendError>> + '_,
        EventAppendError,
    > {
        let session_ids: Vec<SessionId> = appends
            .iter()
            .map(|(envelope, _)| envelope.session_id())
            .collect();
        let mut joined = ComposedWrite {
            cancellations: Vec::new(),
            job: WriteJob {
                statements: Vec::new(),
                events: Vec::new(),
            },
            receipts: Vec::with_capacity(appends.len()),
        };
        for (envelope, options) in appends {
            let write = self.compose_write(envelope, options)?;
            joined.cancellations.extend(write.cancellations);
            let row_offset = joined.job.events.len();
            let statement_offset = joined.job.statements.len();
            joined.job.statements.extend(write.job.statements);
            joined.job.events.extend(write.job.events);
            for mut place in write.receipts {
                place.row_index += row_offset;
                place.prelude.start += statement_offset;
                place.prelude.end += statement_offset;
                joined.receipts.push(place);
            }
        }
        joined.job.queue_size()?;
        Ok(async move {
            let waiting = SESSION_APPEND_LOCK.acquire_all(session_ids);
            let holds = if joined.cancellations.is_empty() {
                waiting.await
            } else {
                let canceled = joined
                    .cancellations
                    .iter()
                    .map(|cancel| Box::pin(cancel.token.cancelled()));
                tokio::select! {
                    _ = futures::future::select_all(canceled) => return Err(EventAppendError::Canceled),
                    holds = waiting => holds,
                }
            };
            let queued = self.enqueue(joined);
            // Let go once queued, so the commit is awaited outside the locks.
            drop(holds);
            committed(queued?).await
        })
    }
}
