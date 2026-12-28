//! Each accepted visible post records a receipt. A replacement and its
//! predecessor change together.

use std::borrow::Cow;
use std::sync::Arc;

use rusqlite::OptionalExtension as _;
use rusqlite::types::Value;
use sidekicks_contracts::attention::{AttentionId, PushNotice};
use sidekicks_contracts::machine::settings::{NotificationKind, RemoteControlOwner};
use sidekicks_contracts::trust_statement::DeviceId;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::database::statement::{WriteStatement, nullable_text_binding, text_binding};
use sidekicks_store::database::stored_column::{closed_word, text_column};

use super::notices::waiting_count;
use super::{AttentionService, AttentionServiceError, DevicePush, device_settings};
use crate::attention::projection::statement;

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
    bindings.extend([
        text_binding("@entry", entry),
        text_binding("@moment", moment_id.as_str()),
        text_binding("@at", WireInstant::now().as_str()),
        (
            Cow::Borrowed("@wait"),
            Value::Integer(i64::from(waiting && web.is_none())),
        ),
    ]);
    let insert = statement(
        "INSERT INTO push_deliveries
            (relay_origin, user_id, device_id, entry_id, moment_id, collapse_id, withdrawable,
             state, sent_at)
         SELECT @origin, @user, @device, @entry, @moment, @collapse, @wait, 'sent', @at
         FROM device_notification_settings
         WHERE relay_origin = @origin AND user_id = @user AND device_id = @device",
        bindings,
    );
    let mut statements = vec![replace, insert];
    if let Some(update) = web {
        // Advance only the link and interval selected for this post. A full read
        // resets a prior cursor even if the active set shrank during a rotation.
        let mut bindings = recipient(owner, &push.device_id);
        bindings.extend([
            (
                Cow::Borrowed("@decision"),
                Value::Integer(update.decision.into()),
            ),
            nullable_text_binding(
                "@after",
                update.waits.after.as_ref().map(AttentionId::as_str),
            ),
            nullable_text_binding(
                "@through",
                update.waits.through.as_ref().map(AttentionId::as_str),
            ),
        ]);
        statements.push(statement(
            "UPDATE device_notification_settings SET web_after_moment = @through
              WHERE relay_origin = @origin AND user_id = @user AND device_id = @device
                AND after_version < @decision AND web_after_moment IS NOT @through
                AND (web_after_moment IS @after OR (@after IS NULL AND @through IS NULL))",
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
    pub(super) async fn withdraw_waits<F>(
        self: &Arc<Self>,
        owner: &RemoteControlOwner,
        through: u64,
        send: &(impl Fn(DevicePush) -> F + Sync),
    ) -> Result<(), AttentionServiceError>
    where
        F: Future<Output = bool> + Send,
    {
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
