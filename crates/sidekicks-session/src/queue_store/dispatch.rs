//! The physical write a provider can echo, including one retry of an absent write.

use std::sync::LazyLock;

use rusqlite::types::Value;
use sidekicks_contracts::run::queue::{QueueItemId, QueueItemState};
use sidekicks_contracts::run::queued::ChildRunProvenance;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_store::database::session_scope::SessionScopedSql;
use sidekicks_store::database::statement::{
    StatementBindings, WriteStatement, nullable_text_binding, text_binding,
};
use sidekicks_store::database::stored_column::optional_text_column;

use super::{QueueItemReader, QueueItemRecord};
use crate::run::read::{SessionRun, session_run_of_row};

// A provider's terminal event can commit before the queue records its echo.
// The pending physical write owns the lookup regardless of the run's state.
static PENDING_HELPER_DISPATCHES: LazyLock<SessionScopedSql> = LazyLock::new(|| {
    SessionScopedSql::new("queue_items.session_id", |scope| {
        format!(
            "SELECT DISTINCT runs.run_id, runs.session_id
             FROM queue_items JOIN runs ON runs.run_id = queue_items.target_run_id
               AND runs.session_id = queue_items.session_id
             WHERE queue_items.state = '{}' AND queue_items.child_handle IS NOT NULL
               AND queue_items.provider_message_id IS NOT NULL
               AND (runs.reached_by = '{}' OR
                    (queue_items.device_id IS NOT NULL
                     AND json_type(queue_items.payload, '$.followup') = 'object'
                     AND queue_items.delivery_retry IS NOT 0)) {scope}",
            <&'static str>::from(QueueItemState::Queued),
            <&'static str>::from(ChildRunProvenance::ProviderSubagent),
        )
    })
});

/// A queue item can be unsent, sent once, or retried under its original physical id.
#[derive(Clone, Copy)]
pub struct Dispatch {
    /// The last write, shared only by the messages in one physical input.
    pub provider_id: Option<QueueItemId>,
    /// Unset until history confirms absence. False until the retry is reserved.
    pub retry_used: Option<bool>,
}

impl QueueItemReader<'_> {
    /// The runs with outstanding helper writes, including the owning conversation
    /// of a relay, across startup or in one session after a projection rebuild.
    pub fn pending_helper_dispatches(
        &self,
        session: Option<&SessionId>,
    ) -> rusqlite::Result<Vec<SessionRun>> {
        PENDING_HELPER_DISPATCHES.query(self.reader, session, session_run_of_row)
    }

    /// A device relay needs its owner's record only after a physical write.
    /// A reserved but unused retry already has proof the first write was absent.
    pub fn relay_needs_receipt(&self, item: &QueueItemRecord) -> rusqlite::Result<bool> {
        if item.relay().is_none() {
            return Ok(false);
        }
        let dispatch = self.dispatch(item.session_id, item.id)?;
        Ok(dispatch.provider_id.is_some() && dispatch.retry_used != Some(false))
    }

    /// The last write, or a row with no id for a message still held locally.
    pub fn dispatch(&self, session_id: SessionId, item: QueueItemId) -> rusqlite::Result<Dispatch> {
        self.reader.prepare_cached(
            "SELECT provider_message_id, delivery_retry FROM queue_items WHERE session_id = ?1 AND id = ?2"
        )?.query_row([session_id.to_string(), item.to_string()], |row| {
            Ok(Dispatch {
                provider_id: optional_text_column(row, 0, |text| QueueItemId::new(&text))?,
                retry_used: row.get(1)?,
            })
        })
    }
}

impl Dispatch {
    /// Compare both the write and its retry reservation. A retry never changes the id,
    /// so comparing only the id would permit a second writer after an intervening retry.
    pub fn change(
        self,
        session_id: SessionId,
        item: QueueItemId,
        provider_id: QueueItemId,
        retry_used: Option<bool>,
    ) -> WriteStatement {
        WriteStatement {
            sql: "UPDATE queue_items SET provider_message_id = @next, delivery_retry = @retry
                  WHERE session_id = @session AND id = @item AND state = @queued
                    AND provider_message_id IS @previous AND delivery_retry IS @prior_retry"
                .into(),
            bindings: StatementBindings::Named(vec![
                text_binding("@session", session_id.text().as_str()),
                text_binding("@item", item.text().as_str()),
                text_binding("@queued", <&'static str>::from(QueueItemState::Queued)),
                nullable_text_binding(
                    "@previous",
                    self.provider_id.map(|id| id.to_string()).as_deref(),
                ),
                text_binding("@next", provider_id.text().as_str()),
                (
                    "@prior_retry".into(),
                    self.retry_used
                        .map(i64::from)
                        .map_or(Value::Null, Value::Integer),
                ),
                (
                    "@retry".into(),
                    retry_used
                        .map(i64::from)
                        .map_or(Value::Null, Value::Integer),
                ),
            ]),
            expected_row_count: Some(1),
        }
    }
}
