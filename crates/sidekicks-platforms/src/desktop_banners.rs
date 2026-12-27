//! The part of desktop notification delivery that must outlive the desktop process.

#[cfg(not(target_os = "linux"))]
use crate::Spawner;
use futures_util::future::BoxFuture;
use sidekicks_contracts::app_link::AppLinkTarget;
#[cfg(not(target_os = "linux"))]
use sidekicks_contracts::attention::BannerDelivery;

/// A notification with no transcript text and a typed destination.
pub struct DesktopBanner {
    /// Replacement and withdrawal key.
    pub moment_id: String,
    /// Session or workflow name.
    pub title: String,
    /// The state or a Notify step's notice.
    pub body: String,
    /// Where a click goes, including after the desktop exits.
    pub destination: AppLinkTarget,
}

/// The service keeps a notification connection on desktops whose actions need a live sender.
pub trait NotificationServer: Send + Sync {
    /// Post or replace one moment. Fails if the desktop refuses the notification.
    fn post(&self, banner: DesktopBanner) -> BoxFuture<'_, std::io::Result<()>>;
}

/// The desktop posts directly. On Windows the service can also remove an earlier toast.
#[cfg(not(target_os = "linux"))]
pub struct DesktopBanners;

#[cfg(not(target_os = "linux"))]
impl DesktopBanners {
    /// No permanent connection to the operating system is needed here.
    pub fn new(_: Spawner) -> Self {
        Self
    }

    /// This system delivers through the desktop.
    pub fn delivery(&self) -> std::future::Ready<BannerDelivery> {
        std::future::ready(BannerDelivery::Desktop)
    }

    /// The desktop posts directly on systems that own the click after the process exits.
    pub fn server(&self) -> Option<&dyn NotificationServer> {
        None
    }

    /// Removes a previous post from Windows notification history while no desktop runs.
    pub async fn withdraw(&self, moment_id: String, has_poster: bool) -> std::io::Result<()> {
        #[cfg(target_os = "windows")]
        if !has_poster {
            return tokio::task::spawn_blocking(move || {
                crate::service::withdraw_banner(&moment_id, &moment_id)
            })
            .await
            .map_err(std::io::Error::other)?;
        }
        #[cfg(not(target_os = "windows"))]
        drop((moment_id, has_poster));
        Ok(())
    }
}

/// Restores the keys of earlier notifications on systems that keep accessible toast history.
/// Fails if the operating system refuses the read.
pub async fn posted_banners() -> std::io::Result<std::collections::HashSet<String>> {
    #[cfg(target_os = "windows")]
    return tokio::task::spawn_blocking(crate::service::posted_banners)
        .await
        .map_err(std::io::Error::other)?;
    #[cfg(not(target_os = "windows"))]
    Ok(std::collections::HashSet::new())
}
