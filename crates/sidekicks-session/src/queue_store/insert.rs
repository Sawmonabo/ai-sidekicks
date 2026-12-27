//! The queue assigns a position and reports it in the same transaction as the send.
//! The receipt therefore describes the committed insertion even if a provider takes
//! the message before the send returns.

use std::borrow::Cow;
use std::sync::LazyLock;

use sidekicks_contracts::agent::tree::ChildHandle;
use sidekicks_contracts::release_manifest::Sha256Hex;
use sidekicks_contracts::run::queue::QueueItemState;
use sidekicks_contracts::trust_statement::DeviceId;
use sidekicks_contracts::wire::id::{ClientUuid, UuidText};
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_store::database::statement::{
    StatementBindings, StatementResult, WriteStatement, nullable_text_binding, text_binding,
};
use sidekicks_store::database::stored_column::returned_integer;

use super::{DELIVERY_TARGET_SQL, NewQueueItem, QueueItemRecord, RecordedQueueItemState};

// A repeated send key changes no row and refuses the whole write.
static INSERT_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "INSERT INTO queue_items
    (id, session_id, state, payload, target_run_id, device_id, child_handle, position,
     client_idempotency_key, request_digest, continue_at_version, created_at, updated_at)
  SELECT @id, @session_id, '{}', @payload, @target_run_id, @device_id, @child_handle,
    COALESCE(
      (SELECT position FROM queue_items WHERE id = @replaces_id),
      (SELECT MAX(position) + 1 FROM queue_items
        WHERE session_id = @session_id AND {}),
      0),
    @client_idempotency_key, @request_digest, (SELECT continue_at_version FROM queue_items
        WHERE id = @replaces_id AND target_run_id = @target_run_id), @now, @now
  WHERE NOT EXISTS (SELECT 1 FROM session_local_receipts
      WHERE message_id = @client_idempotency_key AND source_session_id = @session_id)
    AND NOT EXISTS (SELECT 1 FROM session_restore_resends
      WHERE session_id = @session_id AND client_idempotency_key = @client_idempotency_key
        AND (returned_at IS NOT NULL OR request_digest IS NULL
          OR request_digest IS NOT @request_digest OR device_id IS NOT @device_id
          OR @child_handle IS NOT NULL))
  ON CONFLICT (session_id, client_idempotency_key) DO NOTHING RETURNING position",
        <&'static str>::from(QueueItemState::Queued),
        *DELIVERY_TARGET_SQL
    )
});

/// Inserts `item` as `queued` and returns its position. Refused if its key was already spent.
pub fn insert_queue_item_statement(item: &NewQueueItem) -> WriteStatement {
    let payload =
        serde_json::to_string(&item.body).expect("a body of typed members serializes to JSON");
    WriteStatement {
        sql: Cow::Borrowed(INSERT_SQL.as_str()),
        bindings: StatementBindings::Named(vec![
            text_binding("@id", item.id.text().as_str()),
            text_binding("@session_id", item.session_id.text().as_str()),
            text_binding("@payload", &payload),
            text_binding("@target_run_id", item.target_run_id.text().as_str()),
            nullable_text_binding(
                "@child_handle",
                item.child_handle.as_ref().map(ChildHandle::as_str),
            ),
            nullable_text_binding("@device_id", item.device_id.as_ref().map(DeviceId::as_str)),
            nullable_text_binding(
                "@replaces_id",
                item.replaces_queue_item_id
                    .map(|id| id.text())
                    .as_ref()
                    .map(UuidText::as_str),
            ),
            nullable_text_binding(
                "@client_idempotency_key",
                item.client_idempotency_key.as_ref().map(ClientUuid::as_str),
            ),
            nullable_text_binding(
                "@request_digest",
                item.request_digest.as_ref().map(Sha256Hex::as_str),
            ),
            text_binding("@now", item.now.as_str()),
        ]),
        expected_row_count: Some(1),
    }
}

impl NewQueueItem {
    /// The committed insertion, using the writer's position from [`insert_queue_item_statement`].
    pub fn committed(self, insert: &StatementResult) -> QueueItemRecord {
        let position = returned_integer(&insert.rows[0], 0)
            .ok()
            .and_then(|value| u64::try_from(value).ok())
            .and_then(SafeInt::new)
            .expect("a committed insert returns one checked queue position");
        QueueItemRecord {
            id: self.id,
            session_id: self.session_id,
            device_id: self.device_id,
            state: RecordedQueueItemState::Queued,
            body: self.body,
            target_run_id: Some(self.target_run_id),
            child_handle: self.child_handle,
            position,
            client_idempotency_key: self.client_idempotency_key,
            created_at: self.now.clone(),
            updated_at: self.now,
            sent_now_id: None,
        }
    }
}
