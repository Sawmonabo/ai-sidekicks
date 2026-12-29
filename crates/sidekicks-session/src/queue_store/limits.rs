//! A release belongs to one limit end. Before receipts settle, neither an
//! apparent waiting message nor an apparently empty queue is final.

use std::borrow::Cow;
use std::sync::LazyLock;

use rusqlite::named_params;
use sidekicks_contracts::agent::tree::ChildHandle;
use sidekicks_contracts::event::registry::SessionEventType;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::queue::QueueItemState;
use sidekicks_contracts::run::state::RunState;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::trust_statement::DeviceId;
use sidekicks_contracts::wire::id::ClientUuid;
use sidekicks_store::database::statement::{
    StatementBindings, WriteStatement, nullable_text_binding, text_binding,
};
use sidekicks_store::database::stored_column::{closed_word, optional_text_column, text_column};
use sidekicks_store::events::session::read::readable_event_sql;

use super::QueueItemReader;

/// The release of one interrupted or stopped turn.
#[derive(Clone)]
pub struct LimitRelease {
    /// The run that reached the limit.
    pub run_id: RunId,
    /// The interrupted or stopped version of that run.
    pub version: i64,
    /// Identifies this release independently of client-generated message keys.
    pub key: ClientUuid,
    /// The device that pressed Continue or raised the limit.
    pub device: DeviceId,
    /// The original child queue, absent on the lead.
    pub handle: Option<ChildHandle>,
    /// A token stop needs a new run. Step and spend limits rest the same run.
    pub is_stopped: bool,
    /// The owner already has a later message for this helper, behind its original queue.
    pub has_waiting_relay: bool,
}

/// Record a raise once. A fresh Continue press can replace a canceled grant
/// on the same step stop, while a later end must receive its own press.
pub fn request_limit_release(
    session_id: SessionId,
    key: &ClientUuid,
    device: &DeviceId,
    handle: Option<&ChildHandle>,
) -> WriteStatement {
    WriteStatement {
        sql: Cow::Borrowed(
            "INSERT INTO queue_limit_releases(end_event_id, session_id, device_id, child_handle)
             VALUES (@key, @session, @device, @child)
             ON CONFLICT(end_event_id) DO UPDATE SET consumed=0, device_id=excluded.device_id
             WHERE consumed=1 AND EXISTS (
                SELECT 1 FROM session_events e JOIN runs r ON e.run_id=r.run_id
                WHERE e.id=@key AND e.session_id=@session AND r.run_version=e.run_version
                  AND json_extract(e.payload,'$.trigger')='stepLimit')",
        ),
        bindings: StatementBindings::Named(vec![
            text_binding("@key", key.as_str()),
            text_binding("@session", session_id.text().as_str()),
            text_binding("@device", device.as_str()),
            nullable_text_binding("@child", handle.map(ChildHandle::as_str)),
        ]),
        expected_row_count: None,
    }
}

/// Retires a request whose end is gone or whose work is already done.
pub fn forget_limit_release(key: &ClientUuid) -> WriteStatement {
    WriteStatement {
        sql: Cow::Borrowed("UPDATE queue_limit_releases SET consumed=1 WHERE end_event_id=@key"),
        bindings: StatementBindings::Named(vec![text_binding("@key", key.as_str())]),
        expected_row_count: None,
    }
}

impl LimitRelease {
    /// Consume with the write it authorized. A later turn of the same run is ineligible.
    pub fn consume(&self) -> WriteStatement {
        WriteStatement {
            sql: Cow::Borrowed(
                "UPDATE queue_limit_releases SET consumed=1
                 WHERE end_event_id=@key AND consumed=0 AND EXISTS (
                   SELECT 1 FROM session_events e JOIN runs r ON e.run_id=r.run_id
                   WHERE e.id=@key AND e.session_id=queue_limit_releases.session_id
                     AND r.session_id=e.session_id AND r.run_version=e.run_version)",
            ),
            bindings: StatementBindings::Named(vec![text_binding("@key", self.key.as_str())]),
            expected_row_count: Some(1),
        }
    }
}

/// Only a readable end that still holds its run can continue it.
pub enum PendingLimit {
    /// The original turn is still at this limit.
    Current(LimitRelease),
    /// The request can be retired without starting anything.
    Expired(ClientUuid),
}

impl QueueItemReader<'_> {
    /// Read actual requests. An interrupted turn alone never authorizes a continuation.
    pub fn pending_limits(
        &self,
        session_id: SessionId,
        bound: i64,
    ) -> rusqlite::Result<Vec<PendingLimit>> {
        static READ: LazyLock<String> = LazyLock::new(|| {
            format!(
            "SELECT q.end_event_id, q.device_id, q.child_handle, e.run_id, r.run_version, r.state,
                    q.child_handle IS NOT NULL AND EXISTS (
                        SELECT 1 FROM queue_items i
                        WHERE i.session_id=q.session_id AND i.child_handle=q.child_handle
                          AND i.state='{queued}' AND i.target_run_id <> e.run_id
                          AND json_extract(i.payload,'$.followup.childRunId')=e.run_id),
                    q.child_handle IS NOT NULL AND EXISTS (
                        SELECT 1 FROM queue_items original
                        WHERE original.session_id=q.session_id
                          AND original.child_handle=q.child_handle
                          AND original.target_run_id=e.run_id AND original.state='{queued}')
             FROM queue_limit_releases q
             LEFT JOIN session_events e ON e.session_id=q.session_id AND e.id=q.end_event_id AND {}
             LEFT JOIN runs r ON r.session_id=q.session_id AND r.run_id=e.run_id
               AND r.run_version=e.run_version AND (
                 (r.state='{}' AND e.type='{}'
                     AND json_extract(e.payload, '$.trigger') IN ('stepLimit','spendLimit'))
                 OR (r.state='{}' AND e.type='{}'
                     AND json_extract(e.payload, '$.trigger')='tokenLimit'))
             WHERE q.session_id=@session AND q.consumed=0
             ORDER BY q.child_handle IS NOT NULL, e.sequence",
            readable_event_sql("e"),
            <&'static str>::from(RunState::Interrupted),
            SessionEventType::AgentRunInterrupted.as_str(),
            <&'static str>::from(RunState::Stopped),
            SessionEventType::AgentRunStopped.as_str(),
            queued = <&'static str>::from(QueueItemState::Queued),
        )
        });
        let mut statement = self.reader.prepare_cached(&READ)?;
        let session = session_id.text();
        let params = named_params! {
            "@session": session.as_str(),
            "@read_bound": bound,
        };
        statement
            .query_map(params, |row| {
                let key = text_column(row, 0, ClientUuid::new)?;
                let Some(version) = row.get(4)? else {
                    return Ok(PendingLimit::Expired(key));
                };
                // A later relay replaces synthetic Continue words only. Earlier
                // messages on the original run still require this exact grant.
                let has_waiting_relay = row.get(6)?;
                if has_waiting_relay && !row.get::<_, bool>(7)? {
                    return Ok(PendingLimit::Expired(key));
                }
                Ok(PendingLimit::Current(LimitRelease {
                    run_id: text_column(row, 3, |text| RunId::new(&text))?,
                    version,
                    key,
                    device: text_column(row, 1, closed_word::<DeviceId>)?,
                    handle: optional_text_column(row, 2, closed_word::<ChildHandle>)?,
                    is_stopped: text_column(row, 5, closed_word::<RunState>)? == RunState::Stopped,
                    has_waiting_relay,
                }))
            })?
            .collect()
    }
}
