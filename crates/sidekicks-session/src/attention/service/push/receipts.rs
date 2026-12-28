//! Each accepted visible post records a receipt. A replacement and its
//! predecessor change together.

use std::borrow::Cow;
use std::sync::Arc;

use rusqlite::types::Value;
use rusqlite::{Connection, OptionalExtension as _};
use sidekicks_contracts::attention::{
    AttentionId, AttentionSeverity, PushNotice, ResolvedWebWait, WEB_PUSH_ACTIVE_WAIT_LIMIT,
    WEB_PUSH_RESOLVED_WAIT_LIMIT, WebPushUpdate, WebPushWaits,
};
use sidekicks_contracts::machine::settings::{NotificationKind, RemoteControlOwner};
use sidekicks_contracts::trust_statement::DeviceId;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::wire::list::BoundedVec;
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::database::statement::{
    WriteStatement, json_list_binding, nullable_text_binding, text_binding,
};
use sidekicks_store::database::stored_column::{closed_word, safe_int_column, text_column};

use super::notices::{collapse_id, waiting_count};
use super::{AttentionService, AttentionServiceError, DevicePush, device_settings};
use crate::attention::changes::{MACHINE_SCOPE_KEY, scope_version};
use crate::attention::projection::statement;

// A workflow can have several open requests under one tag. Once the last resolves,
// repeat exact withdrawals, including for a replacement the browser may never see.
// Prefer unreported receipts before rotating through older ones until retirement.
const WEB_WAITS: &str = "SELECT delivery.collapse_id, delivery.web_decision
       FROM push_deliveries AS delivery
      WHERE delivery.relay_origin = ?1 AND delivery.user_id = ?2 AND delivery.device_id = ?3
        AND delivery.web_machine = ?4 AND delivery.web_decision IS NOT NULL
        AND NOT EXISTS (
          SELECT 1 FROM attention_entries AS entry
           WHERE entry.moment_id = delivery.moment_id AND entry.resolved_at IS NULL
             AND entry.severity = ?5)
      ORDER BY delivery.web_reports, delivery.sent_at, delivery.entry_id
      LIMIT ?6";

/// Read a complete set of active tags, or exact receipts if the set cannot fit.
pub(super) fn web_update(
    reader: &Connection,
    owner: &RemoteControlOwner,
    device: &DeviceId,
    decision: SafeInt<1>,
) -> rusqlite::Result<WebPushUpdate> {
    let mut query = reader.prepare_cached(
        "SELECT DISTINCT moment_id FROM attention_entries
          WHERE severity = ?1 AND resolved_at IS NULL LIMIT ?2",
    )?;
    let active = query
        .query_map(
            (
                <&'static str>::from(AttentionSeverity::Actionable),
                WEB_PUSH_ACTIVE_WAIT_LIMIT + 1,
            ),
            |row| {
                let moment = text_column(row, 0, AttentionId::new)?;
                Ok(collapse_id(owner.machine_id.as_str(), &moment))
            },
        )?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let waits = match BoundedVec::new(active) {
        Some(collapse_ids) => WebPushWaits::Active { collapse_ids },
        None => resolved_waits(reader, owner, device)?,
    };
    Ok(WebPushUpdate {
        decision,
        version: scope_version(reader, MACHINE_SCOPE_KEY)?,
        waits,
    })
}

fn resolved_waits(
    reader: &Connection,
    owner: &RemoteControlOwner,
    device: &DeviceId,
) -> rusqlite::Result<WebPushWaits> {
    let mut query = reader.prepare_cached(WEB_WAITS)?;
    let waits = query
        .query_map(
            (
                owner.account.expected_relay_origin.as_str(),
                owner.account.expected_user_id.text().as_str(),
                device.as_str(),
                owner.machine_id.as_str(),
                <&'static str>::from(AttentionSeverity::Actionable),
                WEB_PUSH_RESOLVED_WAIT_LIMIT,
            ),
            |row| {
                Ok(ResolvedWebWait {
                    collapse_id: text_column(row, 0, closed_word)?,
                    decision: safe_int_column(row, 1)?,
                })
            },
        )?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(WebPushWaits::Resolved {
        receipts: BoundedVec::new(waits).expect("the query limits resolved waits"),
    })
}

/// The exact account and linked device for both a handoff and its receipts.
pub(super) fn recipient(
    owner: &RemoteControlOwner,
    device: &DeviceId,
) -> Vec<(Cow<'static, str>, Value)> {
    vec![
        text_binding("@origin", owner.account.expected_relay_origin.as_str()),
        text_binding("@user", owner.account.expected_user_id.text().as_str()),
        text_binding("@device", device.as_str()),
    ]
}

/// Prepare the receipt before consuming the push, for commit only on success.
pub(super) fn record(
    owner: &RemoteControlOwner,
    push: &DevicePush,
    entry: &str,
) -> Vec<WriteStatement> {
    let PushNotice::Show {
        kind,
        moment_id,
        collapse_id,
        web,
        ..
    } = &push.notice
    else {
        unreachable!("only a visible push records a receipt")
    };
    let mut bindings = recipient(owner, &push.device_id);
    bindings.push(text_binding("@collapse", collapse_id.as_str()));
    let replace = statement(
        "UPDATE push_deliveries SET state = 'replaced'
          WHERE relay_origin = @origin AND user_id = @user AND device_id = @device
            AND state = 'sent' AND collapse_id = @collapse",
        bindings.clone(),
    );
    let waiting = *kind == NotificationKind::WaitingOnYou;
    let web_wait = web.as_ref().filter(|_| waiting);
    bindings.extend([
        text_binding("@entry", entry),
        text_binding("@moment", moment_id.as_str()),
        text_binding("@at", WireInstant::now().as_str()),
        (
            Cow::Borrowed("@wait"),
            Value::Integer(i64::from(waiting && web.is_none())),
        ),
        nullable_text_binding("@machine", web_wait.map(|_| owner.machine_id.as_str())),
        (
            Cow::Borrowed("@decision"),
            Value::from(web_wait.map(|update| i64::from(update.decision))),
        ),
    ]);
    let insert = statement(
        "INSERT INTO push_deliveries
            (relay_origin, user_id, device_id, entry_id, moment_id, collapse_id, withdrawable,
             web_machine, web_decision, state, sent_at)
         SELECT @origin, @user, @device, @entry, @moment, @collapse, @wait,
                @machine, @decision, 'sent', @at
         FROM device_notification_settings
         WHERE relay_origin = @origin AND user_id = @user AND device_id = @device",
        bindings,
    );
    let mut statements = vec![replace, insert];
    if let Some(WebPushWaits::Resolved { receipts }) = web.as_ref().map(|update| &update.waits)
        && !receipts.as_slice().is_empty()
    {
        let mut bindings = recipient(owner, &push.device_id);
        bindings.extend([
            text_binding("@machine", owner.machine_id.as_str()),
            json_list_binding("@waits", receipts),
        ]);
        statements.push(statement(
            "UPDATE push_deliveries SET web_reports = web_reports + 1
              WHERE relay_origin = @origin AND user_id = @user AND device_id = @device
                AND web_machine = @machine AND web_decision IS NOT NULL
                AND (collapse_id, web_decision) IN (
                  SELECT json_extract(value, '$.collapseId'), json_extract(value, '$.decision')
                    FROM json_each(@waits))",
            bindings,
        ));
    }
    statements
}

// Leave a resolved receipt standing until any open successor of its moment
// has gone through this device's gate. Replaced rows can never withdraw.
const RESOLVED: &str =
    "SELECT delivery.device_id, delivery.entry_id, delivery.moment_id,
            delivery.collapse_id, recipient.settings
       FROM push_deliveries AS delivery
       JOIN device_notification_settings AS recipient USING (relay_origin, user_id, device_id)
      WHERE delivery.relay_origin = ?1 AND delivery.user_id = ?2
        AND delivery.withdrawable AND delivery.state = 'sent'
        AND NOT EXISTS (
          SELECT 1 FROM attention_entries AS entry
            LEFT JOIN attention_deliveries AS decision ON decision.entry_id = entry.id
           WHERE entry.moment_id = delivery.moment_id AND entry.resolved_at IS NULL
             AND (entry.id = delivery.entry_id OR decision.entry_id IS NULL OR decision.push_version > ?3))
      LIMIT 1";

impl AttentionService {
    /// Claim each resolved iPhone wait once and send a background removal.
    pub(super) async fn withdraw_waits(
        self: &Arc<Self>,
        owner: &RemoteControlOwner,
        through: u64,
        send: &impl AsyncFn(DevicePush) -> bool,
    ) -> Result<(), AttentionServiceError> {
        loop {
            let target = owner.clone();
            let next = self
                .pool
                .read(ReadLength::Short, move |reader| {
                    let snapshot = reader.unchecked_transaction()?;
                    let resolved = snapshot
                        .prepare_cached(RESOLVED)?
                        .query_row(
                            (
                                target.account.expected_relay_origin.as_str(),
                                target.account.expected_user_id.text().as_str(),
                                through,
                            ),
                            |row| {
                                let device_id = text_column(row, 0, closed_word)?;
                                let entry: String = row.get(1)?;
                                let moment_id = text_column(row, 2, AttentionId::new)?;
                                let collapse_id = text_column(row, 3, closed_word)?;
                                let settings = device_settings(row, 4)?;
                                Ok((device_id, entry, moment_id, collapse_id, settings))
                            },
                        )
                        .optional()?;
                    let Some((device_id, entry, moment_id, collapse_id, settings)) = resolved
                    else {
                        return Ok::<_, AttentionServiceError>(None);
                    };
                    let count = waiting_count(&snapshot, &settings)?;
                    snapshot.commit()?;
                    let notice = PushNotice::Withdraw {
                        machine_id: target.machine_id,
                        collapse_id,
                        moment_id,
                        waiting_count: count,
                    };
                    Ok(Some((
                        entry,
                        DevicePush {
                            device_id,
                            settings,
                            notice,
                        },
                    )))
                })
                .await?;
            let Some((entry, push)) = next else {
                return Ok(());
            };

            // Consume before the background post so even a lost reply or crash cannot
            // issue a second withdrawal. A revocation can already have removed the row.
            let mut bindings = recipient(owner, &push.device_id);
            bindings.push(text_binding("@entry", &entry));
            let claim = statement(
                "DELETE FROM push_deliveries
                  WHERE relay_origin = @origin AND user_id = @user AND device_id = @device
                    AND entry_id = @entry AND state = 'sent' AND withdrawable",
                bindings,
            );
            let applied = self.writer.write(vec![claim]).await?;
            if applied[0].row_count == 1 && push.settings.web_push_keys.is_none() {
                send(push).await;
            }
        }
    }
}
