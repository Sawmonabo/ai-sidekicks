//! Bound the expanded data and per-item overhead of file and test result parsing.

use serde_json::Value;
use sidekicks_contracts::workflow::definition::item::WorkflowItem;
use tokio_util::sync::CancellationToken;

use super::items::data_item;

// A short CSV row can repeat a huge header, as a short Markdown section can repeat front matter.
const EXPANDED_BYTES: usize = 512 * 1024 * 1024;

/// Ordered items from one source with a shared memory allowance.
pub(super) struct Rows {
    items: Vec<WorkflowItem>,
    cancel: CancellationToken,
    room: usize,
}

impl Rows {
    /// Starts a new parse that stops when the step is canceled.
    pub(super) fn new(cancel: CancellationToken) -> Self {
        Self {
            items: Vec::new(),
            cancel,
            room: EXPANDED_BYTES,
        }
    }

    /// Takes the completed records in source order.
    pub(super) fn into_items(self) -> Vec<WorkflowItem> {
        self.items
    }

    /// Charges the next item before keeping it. Fails if canceled or out of space.
    pub(super) fn push(&mut self, value: Value) -> Result<(), &'static str> {
        if self.cancel.is_cancelled() {
            return Err("Parsing was canceled.");
        }
        self.room = self
            .room
            .checked_sub(size_of::<WorkflowItem>() + value_bytes(&value))
            .ok_or("The parsed items are too large to hold together.")?;
        self.items.push(data_item(value));
        Ok(())
    }
}

/// Storage for a JSON value and its nested strings, fields and array elements.
pub(super) fn value_bytes(value: &Value) -> usize {
    size_of::<Value>()
        + match value {
            Value::String(text) => text.len(),
            Value::Array(items) => items.iter().map(value_bytes).sum(),
            Value::Object(fields) => fields
                .iter()
                .map(|(key, value)| size_of::<String>() + key.len() + value_bytes(value))
                .sum(),
            Value::Null | Value::Bool(_) | Value::Number(_) => 0,
        }
}
