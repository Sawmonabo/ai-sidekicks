//! Push follows the first decision of the same windows the desktop uses. A slow
//! post can coalesce change signals, so advance through committed decision batches,
//! then check the outstanding receipts against the latest projection.

use std::collections::HashMap;
use std::sync::{Arc, LazyLock};

use rusqlite::{Connection, OptionalExtension as _, Row};
use sidekicks_contracts::attention::PushNotice;
use sidekicks_contracts::device::DeviceNotificationSettingsUpdateRequest;
use sidekicks_contracts::machine::settings::{NotificationKind, RemoteControlOwner};
use sidekicks_contracts::trust_statement::{DeviceId, TrustStatementHash};
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_ipc::redaction::RedactedError;
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::database::statement::text_binding;
use sidekicks_store::database::stored_column::{
    StoredJsonFault, closed_word, safe_int_column, text_column,
};

use super::{AttentionService, AttentionServiceError, UndecidedEntry, priority};
use crate::attention::changes::{MACHINE_SCOPE_KEY, scope_version};
use crate::attention::gate::allowed_kind;
use crate::attention::moment::AttentionSubject;
use crate::attention::projection::statement;
use crate::attention::retention::ENTRY_SEQUENCE;

pub(in crate::attention) mod notices;
mod receipts;

/// Cursor, batch, recipients, current decision, count, active tags and iPhone withdrawals.
pub(super) const STATEMENT_CAPACITY: usize = 7;

/// One device's own keys and the approved notification to seal for it. Never logged.
pub struct DevicePush {
    /// The recipient established by the settings handoff.
    pub device_id: DeviceId,
    /// The last settings handed over by this device.
    pub settings: DeviceNotificationSettingsUpdateRequest,
    /// Only the recipient may see this payload.
    pub notice: PushNotice,
}

// Reuse the same parser when following a receipt, never including the raw
// subscription keys in a database failure.
fn device_settings(
    row: &Row<'_>,
    column: usize,
) -> rusqlite::Result<DeviceNotificationSettingsUpdateRequest> {
    text_column(row, column, |value| {
        serde_json::from_str(&value).map_err(StoredJsonFault::from)
    })
}

// The first decision of one closed batch. Banner resettlement never advances this cursor.
static BATCH: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT attention_entries.id, attention_entries.session_id,
            attention_entries.workflow_run_id, attention_entries.trigger, attention_entries.severity,
            attention_entries.resolved_at IS NOT NULL, {ENTRY_SEQUENCE},
            COALESCE(delivery.muted_at_decision, session_row.muted_at), delivery.push_version
       FROM attention_deliveries AS delivery
       JOIN attention_entries ON attention_entries.id = delivery.entry_id
       LEFT JOIN sessions AS session_row ON session_row.id = attention_entries.session_id
      WHERE delivery.push_version = (
        SELECT min(push_version) FROM attention_deliveries
         WHERE push_version > ?1 AND push_version <= ?2)"
    )
});

struct Batch {
    version: SafeInt<1>,
    entries: Vec<UndecidedEntry>,
}

impl Batch {
    fn read(reader: &Connection, after: u64, through: u64) -> rusqlite::Result<Option<Self>> {
        let mut statement = reader.prepare_cached(&BATCH)?;
        let mut rows = statement.query((after, through))?;
        let Some(first) = rows.next()? else {
            return Ok(None);
        };
        let version = safe_int_column(first, 8)?;
        let mut entries = vec![UndecidedEntry::of_row(first)?];
        while let Some(row) = rows.next()? {
            entries.push(UndecidedEntry::of_row(row)?);
        }
        Ok(Some(Self { version, entries }))
    }

    fn selected(
        &self,
        settings: &DeviceNotificationSettingsUpdateRequest,
    ) -> impl Iterator<Item = (&UndecidedEntry, NotificationKind)> {
        let mut windows = Windows::default();
        for entry in &self.entries {
            if let Some(kind) = allowed_kind(
                settings.notify_outside_the_app.then_some(settings.kinds),
                entry.trigger,
                entry.muted_at.is_some(),
                entry.is_resolved,
                false,
            ) {
                windows.add(
                    self.version.get(),
                    entry.subject,
                    kind,
                    priority(entry.severity, entry.sequence, &entry.id),
                    (entry, kind),
                );
            }
        }
        windows
            .ranked()
            .filter_map(|window| window.into_iter().next())
    }
}

/// Both device paths use one decision per subject and batch. The machine can
/// apply a push recipient's switches now. A live device applies its own.
pub(in crate::attention) struct Windows<'a, T> {
    subjects: HashMap<(u64, AttentionSubject), usize>,
    windows: Vec<Vec<Ranked<'a, T>>>,
}

struct Ranked<'a, T> {
    priority: (bool, Option<i64>, &'a str),
    item: T,
}

impl<T> Default for Windows<'_, T> {
    fn default() -> Self {
        Self {
            subjects: HashMap::new(),
            windows: Vec::new(),
        }
    }
}

impl<'a, T> Windows<'a, T> {
    pub(in crate::attention) fn add(
        &mut self,
        version: u64,
        subject: AttentionSubject,
        kind: NotificationKind,
        priority: (bool, Option<i64>, &'a str),
        item: T,
    ) {
        let index = self.windows.len();
        let window = if kind == NotificationKind::NotifyStep {
            index
        } else {
            *self.subjects.entry((version, subject)).or_insert(index)
        };
        if window == index {
            self.windows.push(Vec::new());
        }
        self.windows[window].push(Ranked { priority, item });
    }

    pub(in crate::attention) fn ranked(self) -> impl Iterator<Item = Vec<T>> {
        self.windows.into_iter().map(|mut window| {
            window.sort_unstable_by_key(|entry| std::cmp::Reverse(entry.priority));
            window.into_iter().map(|entry| entry.item).collect()
        })
    }
}

impl AttentionService {
    /// Replace this link's last handoff under its verified statement. The handoff covers
    /// only later decisions, so a connected device cannot replay earlier live notices.
    /// Fails if the link has gone or the writer refuses the update.
    pub async fn set_device_notifications(
        &self,
        owner: &RemoteControlOwner,
        device: &DeviceId,
        link: &TrustStatementHash,
        settings: &DeviceNotificationSettingsUpdateRequest,
    ) -> Result<(), AttentionServiceError> {
        let mut bindings = receipts::recipient(owner, device);
        let json = serde_json::to_string(settings).expect("typed device settings serialize");
        bindings.extend([
            text_binding("@link", link.as_str()),
            text_binding("@settings", &json),
        ]);
        self.writer
            .write(vec![statement(
                "INSERT INTO device_notification_settings
             (relay_origin, user_id, device_id, trusted_by_statement, settings, after_version)
             VALUES (@origin, @user, @device, @link, @settings,
                     COALESCE((SELECT version FROM attention_versions WHERE scope_key = ''), 0))
             ON CONFLICT (relay_origin, user_id, device_id) DO UPDATE SET
               web_after_moment = CASE WHEN trusted_by_statement = excluded.trusted_by_statement
                                       THEN web_after_moment END,
               trusted_by_statement = excluded.trusted_by_statement,
               settings = excluded.settings, after_version = excluded.after_version",
                bindings,
            )])
            .await?;
        Ok(())
    }

    /// Run inside one approved connection scope. A new scope starts at the current
    /// decision, never replaying notices raised while the computer was disabled.
    /// Previously delivered waits can still need withdrawal after a restart.
    pub async fn follow_push<F>(
        self: &Arc<Self>,
        owner: &RemoteControlOwner,
        send: impl Fn(DevicePush) -> F + Send + Sync,
    ) where
        F: Future<Output = bool> + Send,
    {
        let mut changes = self.follow(None);
        let mut after = *changes.borrow_and_update();
        if after == 0 {
            match self
                .pool
                .read(ReadLength::Short, |reader| {
                    Ok::<_, AttentionServiceError>(scope_version(reader, MACHINE_SCOPE_KEY)?)
                })
                .await
            {
                Ok(version) => after = version.get(),
                Err(error) => {
                    let diagnostic = RedactedError::new(&error);
                    tracing::warn!(
                        error = &diagnostic as &(dyn std::error::Error + 'static),
                        "Couldn't read the starting attention count for push"
                    );
                    if changes.changed().await.is_err() {
                        return;
                    }
                    after = *changes.borrow_and_update();
                }
            }
        }
        loop {
            let through = after.max(*changes.borrow_and_update());
            if let Err(error) = self.deliver_changes(owner, after, through, &send).await {
                tracing::warn!(
                    error = &error as &(dyn std::error::Error + 'static),
                    "Couldn't read or record push deliveries"
                );
            }
            after = through;
            if changes.changed().await.is_err() {
                return;
            }
        }
    }

    async fn deliver_changes<F>(
        self: &Arc<Self>,
        owner: &RemoteControlOwner,
        mut after: u64,
        through: u64,
        send: &(impl Fn(DevicePush) -> F + Sync),
    ) -> Result<(), AttentionServiceError>
    where
        F: Future<Output = bool> + Send,
    {
        while after < through {
            let Some(batch) = self
                .pool
                .read(ReadLength::Short, move |reader| {
                    Ok::<_, AttentionServiceError>(Batch::read(reader, after, through)?)
                })
                .await?
            else {
                break;
            };
            after = batch.version.get();
            // Keep only one subscription's keys while dispatching a batch. A new
            // handoff necessarily starts after this version.
            let mut previous = String::new();
            loop {
                let account = owner.account.clone();
                let next = self
                    .pool
                    .read(ReadLength::Short, move |reader| {
                        let mut query = reader.prepare_cached(
                            "SELECT device_id, settings FROM device_notification_settings
                          WHERE relay_origin = ?1 AND user_id = ?2 AND after_version < ?3
                            AND device_id > ?4 ORDER BY device_id LIMIT 1",
                        )?;
                        Ok::<_, AttentionServiceError>(
                            query
                                .query_row(
                                    (
                                        account.expected_relay_origin.as_str(),
                                        account.expected_user_id.text().as_str(),
                                        after,
                                        previous,
                                    ),
                                    |row| {
                                        Ok((
                                            text_column::<DeviceId, _>(row, 0, closed_word)?,
                                            device_settings(row, 1)?,
                                        ))
                                    },
                                )
                                .optional()?,
                        )
                    })
                    .await?;
                let Some((device, settings)) = next else {
                    break;
                };
                previous = device.as_str().to_owned();
                for (entry, kind) in batch.selected(&settings) {
                    let Some(push) = self
                        .visible_notice(owner, &device, &settings, entry, kind, batch.version)
                        .await?
                    else {
                        continue;
                    };
                    let receipt = receipts::record(owner, &push, &entry.id);
                    if send(push).await {
                        self.writer.write(receipt).await?;
                        self.arm_retirement().await;
                    }
                }
            }
        }
        self.withdraw_waits(owner, through, send).await
    }
}
