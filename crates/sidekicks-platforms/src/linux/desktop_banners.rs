//! The notification server associates actions and withdrawals with the sender's bus connection.
//! Keep one in the service so a click still opens its session after the desktop exits.

use std::collections::HashMap;
use std::error::Error;
use std::io;
use std::sync::Arc;
use std::time::Duration;

use futures_util::StreamExt as _;
use futures_util::future::BoxFuture;
use sidekicks_contracts::app_identity::APP_DISPLAY_NAME;
use sidekicks_contracts::app_link::compose_app_link;
use sidekicks_contracts::attention::BannerDelivery;
use tokio::sync::Mutex;
use tokio::task::JoinHandle;
use zbus::Proxy;
use zbus::proxy::{Builder, CacheProperties, SignalStream};
use zbus::zvariant::Value;

use crate::desktop_banners::{DesktopBanner, NotificationServer};
use crate::linux::windowless_app::{DesktopProgram, start_desktop};
use crate::spawner::Spawner;

const SERVER: &str = "org.freedesktop.Notifications";
const OBJECT: &str = "/org/freedesktop/Notifications";
// A missing desktop or a stuck session bus must not keep a windowless app alive.
const SERVER_WAIT: Duration = Duration::from_secs(3);

/// The service's persistent connection, opened only while a local desktop needs it.
pub struct DesktopBanners {
    spawner: Spawner,
    server: Mutex<Option<Server>>,
}

struct Server {
    proxy: Proxy<'static>,
    icon: String,
    supports_markup: bool,
    standing: Arc<Mutex<HashMap<String, Posted>>>,
    signals: JoinHandle<()>,
}

struct Posted {
    id: u32,
    address: String,
}

impl DesktopBanners {
    /// Notification clicks start the same desktop on the service's spawner.
    pub fn new(spawner: Spawner) -> Self {
        Self {
            spawner,
            server: Mutex::new(None),
        }
    }

    /// The desktop decides when to post, the service owns the connection.
    pub fn server(&self) -> Option<&dyn NotificationServer> {
        Some(self)
    }

    /// Reports whether this Linux session has a notification server, including on WSL.
    pub async fn delivery(&self) -> BannerDelivery {
        let mut server = self.server.lock().await;
        if server
            .as_ref()
            .is_some_and(|server| !server.signals.is_finished())
        {
            return BannerDelivery::Service;
        }
        match bounded(Server::open(self.spawner.clone())).await {
            Ok(opened) => {
                *server = Some(opened);
                BannerDelivery::Service
            }
            Err(error) => {
                tracing::debug!(
                    error = &error as &(dyn Error + 'static),
                    "Linux desktop notifications are unavailable"
                );
                BannerDelivery::Unavailable
            }
        }
    }

    /// Posts or replaces a moment, returning the notification server's refusal on failure.
    async fn notify(&self, banner: DesktopBanner) -> io::Result<()> {
        if self.delivery().await == BannerDelivery::Unavailable {
            return Err(io::ErrorKind::Unsupported.into());
        }
        let server = self.server.lock().await;
        let server = server
            .as_ref()
            .expect("delivery opened the notification server");
        // Keep a close or click sent with the reply behind the insertion of its id.
        let mut standing = server.standing.lock().await;
        let previous = standing.get(&banner.moment_id).map_or(0, |post| post.id);
        let body = if server.supports_markup {
            banner
                .body
                .replace('&', "&amp;")
                .replace('<', "&lt;")
                .replace('>', "&gt;")
        } else {
            banner.body
        };
        let hints = HashMap::from([("suppress-sound", Value::from(true))]);
        let actions = vec!["default", "Open"];
        let id: u32 = bounded(async {
            server
                .proxy
                .call(
                    "Notify",
                    &(
                        APP_DISPLAY_NAME,
                        previous,
                        &server.icon,
                        banner.title,
                        body,
                        actions,
                        hints,
                        -1_i32,
                    ),
                )
                .await
                .map_err(io::Error::other)
        })
        .await?;
        standing.insert(
            banner.moment_id,
            Posted {
                id,
                address: compose_app_link(&banner.destination),
            },
        );
        Ok(())
    }

    /// Removes a moment by its server id. A notification already dismissed needs no action.
    pub async fn withdraw(&self, moment_id: String, _: bool) -> io::Result<()> {
        let server = self.server.lock().await;
        let Some(server) = server.as_ref() else {
            return Ok(());
        };
        let mut standing = server.standing.lock().await;
        if let Some(post) = standing.get(&moment_id) {
            bounded(async {
                server
                    .proxy
                    .call::<_, _, ()>("CloseNotification", &(post.id,))
                    .await
                    .map_err(io::Error::other)
            })
            .await?;
            standing.remove(&moment_id);
        }
        Ok(())
    }
}

impl NotificationServer for DesktopBanners {
    fn post(&self, banner: DesktopBanner) -> BoxFuture<'_, io::Result<()>> {
        Box::pin(self.notify(banner))
    }
}

impl Server {
    async fn open(spawner: Spawner) -> io::Result<Self> {
        let desktop = tokio::task::spawn_blocking(DesktopProgram::locate)
            .await
            .map_err(io::Error::other)??;
        let connection = zbus::Connection::session()
            .await
            .map_err(io::Error::other)?;
        let proxy: Proxy<'static> = Builder::new(&connection)
            .destination(SERVER)
            .map_err(io::Error::other)?
            .path(OBJECT)
            .map_err(io::Error::other)?
            .interface(SERVER)
            .map_err(io::Error::other)?
            .cache_properties(CacheProperties::No)
            .build()
            .await
            .map_err(io::Error::other)?;
        let capabilities: Vec<String> = proxy
            .call("GetCapabilities", &())
            .await
            .map_err(io::Error::other)?;
        if !capabilities
            .iter()
            .any(|capability| capability == "actions")
            || !capabilities.iter().any(|capability| capability == "body")
        {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "the notification server cannot show a message with an action",
            ));
        }
        let signals = proxy
            .receive_all_signals()
            .await
            .map_err(io::Error::other)?;
        let standing = Arc::new(Mutex::new(HashMap::new()));
        Ok(Self {
            proxy,
            icon: desktop.icon.to_string_lossy().into_owned(),
            supports_markup: capabilities.iter().any(|value| value == "body-markup"),
            signals: tokio::spawn(follow_signals(signals, Arc::clone(&standing), spawner)),
            standing,
        })
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.signals.abort();
    }
}

async fn bounded<T>(work: impl Future<Output = io::Result<T>>) -> io::Result<T> {
    tokio::time::timeout(SERVER_WAIT, work)
        .await
        .map_err(|error| io::Error::new(io::ErrorKind::TimedOut, error))?
}

async fn follow_signals(
    mut signals: SignalStream<'static>,
    standing: Arc<Mutex<HashMap<String, Posted>>>,
    spawner: Spawner,
) {
    while let Some(signal) = signals.next().await {
        let header = signal.header();
        let body = signal.body();
        match header.member().map(zbus::names::MemberName::as_str) {
            Some("NotificationClosed") => match body.deserialize::<(u32, u32)>() {
                Ok((id, _)) => standing.lock().await.retain(|_, post| post.id != id),
                Err(error) => unreadable_signal(&error),
            },
            Some("ActionInvoked") => match body.deserialize::<(u32, String)>() {
                Ok((id, action)) if action == "default" => {
                    let address = standing
                        .lock()
                        .await
                        .values()
                        .find(|post| post.id == id)
                        .map(|post| post.address.clone());
                    if let Some(address) = address {
                        match start_desktop(&spawner, address).await {
                            Ok(mut child) => {
                                tokio::spawn(async move {
                                    if let Err(error) = child.wait().await {
                                        tracing::warn!(
                                            error = &error as &(dyn Error + 'static),
                                            "the desktop's exit could not be read"
                                        );
                                    }
                                });
                            }
                            Err(error) => tracing::warn!(
                                error = &error as &(dyn Error + 'static),
                                "the notification's destination could not open"
                            ),
                        }
                    }
                }
                Ok(_) => {}
                Err(error) => unreadable_signal(&error),
            },
            _ => {}
        }
    }
}

fn unreadable_signal(error: &(dyn Error + 'static)) {
    tracing::warn!(
        error,
        "the Linux notification server sent an unreadable signal"
    );
}
