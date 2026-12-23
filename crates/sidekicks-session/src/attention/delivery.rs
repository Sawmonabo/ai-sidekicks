//! Delivery beyond this machine: the outcome row each channel keeps of its last attempt, and the
//! web address and email senders.

use std::error::Error;
use std::sync::Arc;

use sidekicks_contracts::attention::AttentionDeliveryStoreUnavailableDetails;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_platforms::WallClock;
use sidekicks_std::scheduler::Scheduler;
use sidekicks_store::credential_store::{KeychainRefusal, SecretKeychain};
use sidekicks_store::database::connection::read_pool::DatabaseReadPool;
use sidekicks_store::database::writer::DatabaseWriter;
use sidekicks_workspace::machine_settings::MachineSettingsReader;

use crate::attention::changes::AttentionChanges;

pub mod digest;
pub(crate) mod outcome;
pub mod web_address;

/// The delivery secrets' keychain account holding the email digest's mail password.
pub(crate) const MAIL_PASSWORD_ACCOUNT: &str = "mail-password";

/// Services used by both channels to deliver a notification.
#[derive(Clone)]
pub struct DeliveryDependencies {
    /// The writer every settle and try goes through.
    pub writer: Arc<DatabaseWriter>,
    /// The read pool the pending messages and the moments are read on.
    pub pool: Arc<DatabaseReadPool>,
    /// The attention change counts, whose machine count wakes a pickup.
    pub changes: AttentionChanges,
    /// The machine's settings file, read at each pass.
    pub settings: Arc<dyn MachineSettingsReader>,
    /// The delivery secrets' keychain, holding the address, its signing secret and mail credentials.
    pub keychain: Arc<dyn SecretKeychain>,
    /// The daemon's scheduler, whose wall-clock timer wakes the sender when a send is due.
    pub scheduler: Arc<Scheduler>,
    /// The wall clock every due time and attempt is read from, the scheduler's own.
    pub clock: Arc<dyn WallClock>,
}

/// The refusal of a keychain that could not be used, with its cause.
pub(crate) fn store_unavailable(refusal: KeychainRefusal) -> DomainError {
    tracing::info!(
        error = &refusal as &(dyn Error + 'static),
        "the delivery secrets' keychain could not be used"
    );
    DomainError::keychain_refused(
        refusal,
        RefusalCode::AttentionDeliveryStoreUnavailable,
        |cause| AttentionDeliveryStoreUnavailableDetails { cause },
    )
}
