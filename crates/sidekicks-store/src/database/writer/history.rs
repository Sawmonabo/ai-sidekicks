//! An imported history has to commit with its session and projections in one
//! savepoint. Keep the usual queue count for live events and bound replay by
//! the memory of one ordinary batch of maximum-size messages.

use std::borrow::Cow;
use std::mem::{size_of, size_of_val};

use rusqlite::types::Value;
use sidekicks_contracts::jsonrpc::framing::MAX_MESSAGE_BYTES;
use sidekicks_contracts::jsonrpc::page::PAGE_MAX_BYTES;

use super::{WRITE_QUEUE_CAPACITY, WriteError, messages::WriteJob, queue::BATCH_ENTRY_LIMIT};
use crate::database::statement::{StatementBindings, WriteStatement};
use crate::events::session::appender::UnsequencedEventEnvelope;

/// Maximum working set charged to an atomic session history. Readers use this
/// same limit while building the job, before holding a complete batch.
pub const HISTORY_BYTES: usize = BATCH_ENTRY_LIMIT * MAX_MESSAGE_BYTES;

/// A metadata document has no detached message bodies. Bound decoding to
/// one batch of maximum-size ordinary pages.
pub const METADATA_BYTES: usize = BATCH_ENTRY_LIMIT * PAGE_MAX_BYTES;

impl WriteJob {
    /// An oversize replay occupies one entire queue. Extra live writes cannot
    /// borrow capacity from a historical row in the same job.
    pub(crate) fn queue_size(&self) -> Result<usize, WriteError> {
        let size = self.events.len().max(1);
        if !self.events.iter().any(|row| row.envelope.is_historical()) {
            return if size > WRITE_QUEUE_CAPACITY {
                Err(WriteError::TooLarge { size })
            } else {
                Ok(size)
            };
        }
        let mut live = 0;
        let mut remaining = HISTORY_BYTES;
        let mut charge = |bytes| {
            remaining = remaining
                .checked_sub(bytes)
                .ok_or(WriteError::HistoryTooLarge)?;
            Ok::<_, WriteError>(())
        };
        for row in &self.events {
            let event = &row.envelope;
            if !event.is_historical() {
                live += 1;
            }
            charge(size_of_val(row) + size_of::<UnsequencedEventEnvelope>())?;
            charge(event.id.as_str().len() * 2)?;
            for id in [&event.actor, &event.correlation_id, &event.causation_id]
                .into_iter()
                .flatten()
            {
                charge(id.as_str().len())?;
            }
            charge(row.payload.capacity())?;
            charge(object_bytes(event.payload()))?;
            if let Some(body) = &row.content_payload {
                charge(body.len())?;
            }
        }
        for statement in &self.statements {
            charge(statement_bytes(statement))?;
        }
        if live > WRITE_QUEUE_CAPACITY {
            return Err(WriteError::TooLarge { size: live });
        }
        Ok(size.min(WRITE_QUEUE_CAPACITY))
    }
}

fn value_bytes(value: &serde_json::Value) -> usize {
    match value {
        serde_json::Value::String(text) => text.capacity(),
        serde_json::Value::Array(values) => {
            size_of_val(values.as_slice()) + values.iter().map(value_bytes).sum::<usize>()
        }
        serde_json::Value::Object(map) => object_bytes(map),
        serde_json::Value::Null | serde_json::Value::Bool(_) | serde_json::Value::Number(_) => 0,
    }
}

/// Charge the history budget for object entries and their nested allocations.
pub(crate) fn object_bytes(map: &serde_json::Map<String, serde_json::Value>) -> usize {
    map.iter()
        .map(|(key, value)| {
            size_of_val(key) + key.capacity() + size_of_val(value) + value_bytes(value)
        })
        .sum()
}

fn binding_bytes(value: &Value) -> usize {
    match value {
        Value::Text(text) => text.capacity(),
        Value::Blob(bytes) => bytes.capacity(),
        Value::Null | Value::Integer(_) | Value::Real(_) => 0,
    }
}

/// Charge the history budget for a statement, its owned SQL and its bound values.
pub(crate) fn statement_bytes(statement: &WriteStatement) -> usize {
    let sql = match &statement.sql {
        Cow::Borrowed(_) => 0,
        Cow::Owned(sql) => sql.capacity(),
    };
    size_of_val(statement)
        + sql
        + match &statement.bindings {
            StatementBindings::None => 0,
            StatementBindings::Positional(items) => {
                size_of_val(items.as_slice()) + items.iter().map(binding_bytes).sum::<usize>()
            }
            StatementBindings::Named(items) => {
                size_of_val(items.as_slice())
                    + items
                        .iter()
                        .map(|(_, value)| binding_bytes(value))
                        .sum::<usize>()
            }
        }
}
