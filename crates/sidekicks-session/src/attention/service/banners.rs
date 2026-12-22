//! The service keeps the notification connection on desktops whose click needs its sender alive.
//! The local desktop still decides when to post, including a workflow's foreground exception.

use std::collections::HashSet;
use std::error::Error;
use std::sync::LazyLock;

use sidekicks_contracts::attention::{
    AttentionBannerSettledState, AttentionBannerState, AttentionId, AttentionItem,
    AttentionTrigger, BannerDelivery, NOTIFY_MOMENT_PREFIX,
};
use sidekicks_platforms::{DesktopBanner, posted_banners};
use sidekicks_store::database::connection::read_pool::ReadLength;

use super::{AttentionService, AttentionServiceError};
use crate::attention::projection::raised_banner_states;
use crate::attention::read::read_attention_entry;

static STANDING_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT entry.moment_id, delivery.banner_state = '{pending}',
            entry.trigger <> '{notify}'
         FROM attention_deliveries AS delivery
         JOIN attention_entries AS entry ON entry.id = delivery.entry_id
         WHERE delivery.banner_state IN ({raised}) AND entry.resolved_at IS NULL",
        pending = <&'static str>::from(AttentionBannerState::Pending),
        notify = <&'static str>::from(AttentionTrigger::WorkflowNotify),
        raised = raised_banner_states(),
    )
});

/// Only the ids that might need a withdrawal, compared on each attention change.
#[derive(Default)]
pub(super) struct StandingBanners(HashSet<String>);

impl StandingBanners {
    /// Withdraw ended moments, including those deleted with their session. Check for an unattended
    /// pending entry at service start and when a desktop disconnects during delivery.
    pub(super) async fn reconcile(
        &mut self,
        service: &AttentionService,
        assess_pending: bool,
    ) -> Result<(), AttentionServiceError> {
        let Some(banners) = &service.launcher.banners else {
            return Ok(());
        };
        // Include a notification the previous poster managed to show but did not acknowledge.
        if assess_pending {
            match posted_banners().await {
                Ok(ids) => self.0.extend(
                    ids.into_iter()
                        .filter(|id| !id.starts_with(NOTIFY_MOMENT_PREFIX)),
                ),
                Err(error) => tracing::warn!(
                    error = &error as &(dyn Error + 'static),
                    "the desktop's earlier notifications could not be read"
                ),
            }
        }
        let (mut current, pending) = service
            .pool
            .read(ReadLength::Short, |reader| {
                let mut statement = reader.prepare_cached(&STANDING_SQL)?;
                let mut rows = statement.query([])?;
                let mut ids = HashSet::new();
                let mut pending = false;
                while let Some(row) = rows.next()? {
                    pending |= row.get::<_, bool>(1)?;
                    if row.get::<_, bool>(2)? {
                        ids.insert(row.get::<_, String>(0)?);
                    }
                }
                Ok::<_, AttentionServiceError>((ids, pending))
            })
            .await?;
        let has_poster = *service.launcher.follow_poster().borrow();
        if assess_pending && pending && !has_poster {
            service.launcher.request_start();
        }
        for id in self.0.drain() {
            if !current.contains(&id)
                && let Err(error) = banners.withdraw(id.clone(), has_poster).await
            {
                tracing::warn!(
                    error = &error as &(dyn Error + 'static),
                    "a desktop notification could not be withdrawn"
                );
                current.insert(id);
            }
        }
        self.0 = current;
        Ok(())
    }
}

impl AttentionService {
    /// How the elected desktop delivers a pending banner in this graphical session.
    pub async fn banner_delivery(&self) -> BannerDelivery {
        match &self.launcher.banners {
            Some(banners) => banners.delivery().await,
            None => BannerDelivery::Unavailable,
        }
    }

    /// Deliver over a service-owned connection while the persisted entry still allows it.
    pub(super) async fn post_if_requested(
        &self,
        entry_id: &AttentionId,
        state: AttentionBannerSettledState,
    ) -> Result<(AttentionBannerSettledState, Option<String>), AttentionServiceError> {
        if state != AttentionBannerSettledState::Posted {
            return Ok((state, None));
        }
        let Some(server) = self
            .launcher
            .banners
            .as_ref()
            .and_then(|banners| banners.server())
        else {
            return Ok((state, None));
        };
        let id = entry_id.as_str().to_owned();
        let Some((item, destination)) = self
            .pool
            .read(ReadLength::Short, move |reader| {
                Ok::<_, AttentionServiceError>(read_attention_entry(reader, &id)?)
            })
            .await?
        else {
            return Ok((AttentionBannerSettledState::Withheld, None));
        };
        let pending = Some(AttentionBannerState::Pending);
        let (moment, title, body, may_withdraw) = match item {
            AttentionItem::Moment(item)
                if item.banner_state == pending && item.resolved_at.is_none() =>
            {
                (item.moment_id, item.display_name, item.state_word, true)
            }
            AttentionItem::Notify(item) if item.banner_state == pending => {
                (item.moment_id, item.display_name, item.state_word, false)
            }
            AttentionItem::Moment(_)
            | AttentionItem::Notify(_)
            | AttentionItem::ProviderBuild(_) => {
                return Ok((AttentionBannerSettledState::Withheld, None));
            }
        };
        let banner = DesktopBanner {
            moment_id: moment.as_str().to_owned(),
            title: title.as_str().to_owned(),
            body: body.as_str().to_owned(),
            destination,
        };
        if let Err(error) = server.post(banner).await {
            tracing::warn!(
                error = &error as &(dyn Error + 'static),
                "the desktop notification server refused a notification"
            );
            return Ok((AttentionBannerSettledState::Withheld, None));
        }
        Ok((state, may_withdraw.then(|| moment.as_str().to_owned())))
    }
}
