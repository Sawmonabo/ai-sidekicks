//! Read the same public name and state as the banner immediately before posting.

use rusqlite::OptionalExtension as _;
use sidekicks_contracts::attention::{
    AttentionId, AttentionItem, AttentionSeverity, PushNotice, WEB_PUSH_ACTIVE_WAIT_LIMIT,
    WebPushUpdate, WebPushWaits,
};
use sidekicks_contracts::machine::settings::{NotificationKind, RemoteControlOwner};
use sidekicks_contracts::push::PushCollapseId;
use sidekicks_contracts::trust_statement::DeviceId;
use sidekicks_contracts::wire::base64::Base64UrlText;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::wire::list::BoundedVec;
use sidekicks_store::database::stored_column::{
    optional_text_column, safe_int_column, text_column,
};

use super::{
    AttentionService, AttentionServiceError, Connection, DeviceNotificationSettingsUpdateRequest,
    DevicePush, ReadLength, UndecidedEntry,
};
use crate::attention::changes::{MACHINE_SCOPE_KEY, scope_version};
use crate::attention::read::read_attention_entry;

impl AttentionService {
    /// Project the selected entry and recheck the recipient before a visible post.
    pub(super) async fn visible_notice(
        &self,
        owner: &RemoteControlOwner,
        device: &DeviceId,
        settings: &DeviceNotificationSettingsUpdateRequest,
        entry: &UndecidedEntry,
        kind: NotificationKind,
        version: SafeInt<1>,
    ) -> Result<Option<DevicePush>, AttentionServiceError> {
        let id = entry.id.clone();
        let owner = owner.clone();
        let device = device.clone();
        let settings = settings.clone();
        let presence = self.presence.clone();
        self.pool
            .read(ReadLength::Short, move |reader| {
                let snapshot = reader.unchecked_transaction()?;
                // A slow earlier delivery may have crossed a new connection, mute,
                // revocation or change of settings. Do not post the old decision.
                let Some(cursor) = snapshot
                    .prepare_cached(
                        "SELECT recipient.web_after_moment
                   FROM device_notification_settings AS recipient
                   JOIN attention_entries AS entry ON entry.id = ?4
                   LEFT JOIN sessions ON sessions.id = entry.session_id
                   WHERE recipient.relay_origin = ?1 AND recipient.user_id = ?2
                     AND recipient.device_id = ?3 AND recipient.after_version < ?5
                     AND entry.resolved_at IS NULL AND (?6 OR sessions.muted_at IS NULL)",
                    )?
                    .query_row(
                        (
                            owner.account.expected_relay_origin.as_str(),
                            owner.account.expected_user_id.text().as_str(),
                            device.as_str(),
                            id.as_str(),
                            version.get(),
                            !matches!(kind, NotificationKind::Finished | NotificationKind::Failed),
                        ),
                        |row| optional_text_column(row, 0, AttentionId::new),
                    )
                    .optional()?
                else {
                    return Ok(None);
                };
                let Some((item, _)) = read_attention_entry(&snapshot, &id)? else {
                    return Ok(None);
                };
                let (session_id, workflow_run_id, moment_id, display_name, state_word, at) =
                    match item {
                        AttentionItem::Moment(item) => (
                            item.session_id,
                            item.workflow_run_id,
                            item.moment_id,
                            item.display_name,
                            item.state_word,
                            item.created_at,
                        ),
                        AttentionItem::Notify(item) => (
                            item.session_id,
                            Some(item.run_id),
                            item.moment_id,
                            item.display_name,
                            item.state_word,
                            item.created_at,
                        ),
                        AttentionItem::ProviderBuild(_) => return Ok(None),
                    };
                let waiting_count = waiting_count(&snapshot, &settings)?;
                let web = settings
                    .web_push_keys
                    .as_ref()
                    .map(|_| web_update(&snapshot, owner.machine_id.as_str(), version, cursor))
                    .transpose()?;
                snapshot.commit()?;
                if presence.read().devices.iter().any(|connected| {
                    connected.device_id == device
                        || (connected.app_visible && kind != NotificationKind::NotifyStep)
                }) {
                    return Ok(None);
                }
                let collapse_id = collapse_id(owner.machine_id.as_str(), &moment_id);
                Ok(Some(DevicePush {
                    device_id: device,
                    settings,
                    notice: PushNotice::Show {
                        machine_id: owner.machine_id,
                        machine_name: None,
                        session_id,
                        workflow_run_id,
                        collapse_id,
                        moment_id,
                        display_name,
                        state_word,
                        kind,
                        web: web.map(Box::new),
                        waiting_count,
                        at,
                    },
                }))
            })
            .await
    }
}

// Include every active moment whenever it fits. Otherwise cover one complete
// interval, including the gaps left by deleted or resolved waits. The final
// interval extends beyond the last remaining wait, even when it is empty.
fn web_update(
    reader: &Connection,
    machine: &str,
    decision: SafeInt<1>,
    cursor: Option<AttentionId>,
) -> rusqlite::Result<WebPushUpdate> {
    let mut active = active_moments(reader, "")?;
    let after = if active.len() > WEB_PUSH_ACTIVE_WAIT_LIMIT
        && let Some(cursor) = cursor
    {
        active = active_moments(reader, cursor.as_str())?;
        Some(cursor)
    } else {
        None
    };
    let through = if active.len() > WEB_PUSH_ACTIVE_WAIT_LIMIT {
        active.truncate(WEB_PUSH_ACTIVE_WAIT_LIMIT);
        active.last().cloned()
    } else {
        None
    };
    let tags = active
        .iter()
        .map(|moment| collapse_id(machine, moment))
        .collect();
    Ok(WebPushUpdate {
        decision,
        version: scope_version(reader, MACHINE_SCOPE_KEY)?,
        waits: WebPushWaits {
            after,
            through,
            collapse_ids: BoundedVec::new(tags).expect("the active interval fits one notice"),
        },
    })
}

// A workflow's requests share one tag. Read one extra distinct moment to
// distinguish an exact fit from an interval that needs an upper bound.
fn active_moments(reader: &Connection, after: &str) -> rusqlite::Result<Vec<AttentionId>> {
    reader
        .prepare_cached(
            "SELECT DISTINCT moment_id FROM attention_entries
          WHERE severity = ?1 AND resolved_at IS NULL AND moment_id > ?2
          ORDER BY moment_id LIMIT ?3",
        )?
        .query_map(
            (
                <&'static str>::from(AttentionSeverity::Actionable),
                after,
                WEB_PUSH_ACTIVE_WAIT_LIMIT + 1,
            ),
            |row| text_column(row, 0, AttentionId::new),
        )?
        .collect()
}

/// This machine's contribution to a device's badge, only when requested.
pub(super) fn waiting_count(
    reader: &Connection,
    settings: &DeviceNotificationSettingsUpdateRequest,
) -> rusqlite::Result<Option<SafeInt<0>>> {
    if !settings.count_on_app_icon {
        return Ok(None);
    }
    reader
        .prepare_cached(
            "SELECT count(*) FROM attention_entries WHERE severity = ?1 AND resolved_at IS NULL",
        )?
        .query_row(
            [<&'static str>::from(AttentionSeverity::Actionable)],
            |row| safe_int_column(row, 0),
        )
        .map(Some)
}

// A topic belongs to one machine and one stable moment, independent of its
// state or its mutable display name. Web Push allows 32 base64url characters.
pub(in crate::attention) fn collapse_id(machine: &str, moment: &AttentionId) -> PushCollapseId {
    let key = serde_json::to_vec(&(machine, moment)).expect("ids serialize");
    let hash = blake3::hash(&key);
    let topic = Base64UrlText::<32, 32>::encode(&hash.as_bytes()[..24])
        .expect("24 bytes encode as 32 characters");
    PushCollapseId::new(topic.as_str().to_owned()).expect("the topic is base64url")
}
