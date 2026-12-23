//! Presence and delivery share the same attention changes and the same settings.

use super::MethodInputsStart;
use sidekicks_ipc::presence::PresenceRegister;
use sidekicks_session::attention::banner_launcher::BannerLauncher;
use sidekicks_session::attention::delivery::DeliveryDependencies;
use sidekicks_session::attention::delivery::digest::EmailDigest;
use sidekicks_session::attention::delivery::web_address::sender::WebAddressSender;
use sidekicks_session::attention::service::{AttentionService, AttentionServiceDependencies};
use sidekicks_store::credential_store::service::KeychainService;
use sidekicks_workspace::machine_settings::MachineSettingsReader;
use std::sync::Arc;

/// The socket methods keep these senders alive until shutdown.
pub(super) struct Notifications {
    /// The connected clients that can show a banner themselves.
    pub(super) presence: Arc<PresenceRegister>,
    /// Chooses the destination of a new notice.
    pub(super) attention: Arc<AttentionService>,
    /// Sends to the person's configured webhook.
    pub(super) web_address_sender: Arc<WebAddressSender>,
    /// Sends the unread activity digest.
    pub(super) email_digest: Arc<EmailDigest>,
}

/// Prepares the notification services without delivering before recovery.
pub(super) fn prepare(start: &MethodInputsStart<'_>) -> Notifications {
    let presence = Arc::new(PresenceRegister::default());
    let settings: Arc<dyn MachineSettingsReader> = start.settings.clone();
    let database = start.database;
    let attention = Arc::new(AttentionService::new(AttentionServiceDependencies {
        writer: Arc::clone(&database.writer),
        pool: Arc::clone(&database.pool),
        changes: database.attention_changes.clone(),
        settings: Arc::clone(&settings),
        presence: Arc::clone(&presence),
        launcher: Arc::new(BannerLauncher::for_service(
            (!start.is_isolated).then(|| start.spawner.clone()),
        )),
        machine_device_id: start.machine_device_id.clone(),
        scheduler: Arc::clone(&start.scheduler),
        find_descriptor: Arc::clone(&start.providers.find_descriptor),
    }));
    let delivery = DeliveryDependencies {
        writer: Arc::clone(&database.writer),
        pool: Arc::clone(&database.pool),
        changes: database.attention_changes.clone(),
        settings: Arc::clone(&settings),
        keychain: Arc::new(
            start
                .secret_items
                .keychain(KeychainService::DeliverySecrets),
        ),
        scheduler: Arc::clone(&start.scheduler),
        clock: Arc::clone(&start.clock),
    };
    Notifications {
        presence,
        attention,
        web_address_sender: Arc::new(WebAddressSender::new(delivery.clone())),
        email_digest: Arc::new(EmailDigest::new(delivery, Arc::clone(&database.event_log))),
    }
}
