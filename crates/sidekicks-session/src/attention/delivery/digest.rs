//! Email delivery for unresolved waits and unseen activity. A test uses the same transport but
//! never stamps an entry or advances the scheduled attempt.

use std::error::Error;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use jiff::Timestamp;
use secrecy::{ExposeSecret as _, SecretString};
use sidekicks_contracts::attention::{
    AttentionDeliveryChannel, AttentionDeliveryMissing, AttentionDeliveryNotConfiguredDetails,
    AttentionDeliveryOutcome, AttentionDeliveryRefusalStage, AttentionDeliveryResult,
    AttentionDeliverySecret, AttentionDeliveryStoreUnavailableCause, AttentionDeliveryTestResponse,
    AttentionEmailDigestDelivery, AttentionMailCredentials, AttentionMailSignIn,
};
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::machine::settings::{EmailDigestSettings, MachineSettings};
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_ipc::registry::HandlerError;
use sidekicks_platforms::WallClock;
use sidekicks_std::mutex_lock::lock;
use sidekicks_std::scheduler::Scheduler;
use sidekicks_std::scheduler::armed_instant::ArmedInstant;
use sidekicks_store::credential_store::{KeychainRefusal, SecretKeychain};
use sidekicks_store::database::connection::read_pool::{
    DatabaseReadError, DatabaseReadPool, ReadLength,
};
use sidekicks_store::database::writer::{DatabaseWriter, WriteError};
use sidekicks_store::events::log_service::EventLogService;
use sidekicks_workspace::machine_settings::MachineSettingsReader;
use tokio::sync::{MutexGuard, Notify, watch};
use tokio::task::{JoinError, JoinHandle};
use tokio_util::sync::CancellationToken;

use self::lines::Stamp;
use self::mail_server::MailServer;
use self::message::MailMessage;
use self::microsoft::MicrosoftMail;
use super::outcome::{
    ChannelOutcome, attempt_outcome_statement, outcome_removal_statement, read_delivery_outcomes,
    undelivered_count_statement,
};
use super::{DeliveryDependencies, MAIL_PASSWORD_ACCOUNT, store_unavailable};
use crate::attention::changes::AttentionChanges;
use crate::attention::projection::{MACHINE_VERSION_BUMP_SQL, statement};
use crate::attention::read::AttentionReadError;

mod cadence;
mod lines;
mod mail_server;
mod message;
mod microsoft;
mod smtp;

pub use mail_server::apply_mailbox_change;

/// The first eligible instant and the lines due in one email.
pub const EMAIL_DIGEST_STATEMENT_CAPACITY: usize = 2;
const CHANNEL: AttentionDeliveryChannel = AttentionDeliveryChannel::EmailDigest;

/// Delivery of one mailbox's digest, including its sign-in and test sends.
pub struct EmailDigest {
    writer: Arc<DatabaseWriter>,
    pool: Arc<DatabaseReadPool>,
    changes: AttentionChanges,
    settings: Arc<dyn MachineSettingsReader>,
    keychain: Arc<dyn SecretKeychain>,
    clock: Arc<dyn WallClock>,
    scheduler: Arc<Scheduler>,
    timer: ArmedInstant,
    changed: Notify,
    secrets: tokio::sync::Mutex<()>,
    attempt: tokio::sync::Mutex<()>,
    cancel: Mutex<CancellationToken>,
    microsoft: MicrosoftMail,
}

/// A failure before or after delivery. Remote refusals are delivery outcomes.
#[derive(Debug, thiserror::Error)]
pub enum DigestError {
    /// A missing setting or a refused sign-in.
    #[error(transparent)]
    Refused(#[from] DomainError),
    /// The platform could not use the saved credentials.
    #[error(transparent)]
    Store(#[from] KeychainRefusal),
    /// The service could not read the settings file.
    #[error("the mail settings could not be read")]
    Settings(#[source] Box<dyn Error + Send + Sync>),
    /// The database reader was unavailable.
    #[error(transparent)]
    Pool(#[from] DatabaseReadError),
    /// An entry or the last outcome could not be read.
    #[error("the digest entries could not be read")]
    Read(#[from] rusqlite::Error),
    /// A subject name could not be read.
    #[error(transparent)]
    Subject(#[from] AttentionReadError),
    /// The attempt or entry stamp could not be recorded.
    #[error(transparent)]
    Write(#[from] WriteError),
    /// The system could not supply the message id.
    #[error("the outgoing message id could not be created")]
    Random(#[from] getrandom::Error),
    /// The system's time preferences could not be read.
    #[error("the system clock format could not be read")]
    Clock(#[from] std::io::Error),
    /// The task composing the digest stopped.
    #[error(transparent)]
    Task(#[from] JoinError),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MailResult {
    Delivered,
    Refused(AttentionDeliveryRefusalStage),
    Unreachable,
    TimedOut,
    SignInRefused,
    NotEncrypted,
    StoreUnavailable(AttentionDeliveryStoreUnavailableCause),
}

impl EmailDigest {
    /// Builds the sender without opening a socket or arming a timer.
    pub fn new(dependencies: DeliveryDependencies, log: Arc<EventLogService>) -> Self {
        Self {
            writer: dependencies.writer,
            pool: dependencies.pool,
            changes: dependencies.changes,
            settings: dependencies.settings,
            keychain: dependencies.keychain,
            clock: dependencies.clock,
            timer: ArmedInstant::new(
                Arc::clone(&dependencies.scheduler),
                "email digest",
                "email digest retry",
            ),
            scheduler: dependencies.scheduler,
            changed: Notify::new(),
            secrets: tokio::sync::Mutex::new(()),
            attempt: tokio::sync::Mutex::new(()),
            cancel: Mutex::new(CancellationToken::new()),
            microsoft: MicrosoftMail::new(log),
        }
    }

    /// Starts after recovery. The returned task finishes once the send and any sign-in stop.
    pub fn start(
        self: &Arc<Self>,
        settings: watch::Receiver<MachineSettings>,
        stop: CancellationToken,
    ) -> JoinHandle<()> {
        tokio::spawn(Arc::clone(self).run(settings, stop))
    }

    /// Returns the directory and last scheduled outcome even if this mailbox cannot be read.
    /// Fails when the outcome cannot be read from storage.
    pub async fn delivery(
        &self,
        expected: &EmailDigestSettings,
    ) -> Result<AttentionEmailDigestDelivery, DigestError> {
        let credentials = self.credentials(expected).await;
        let (known_mail_domains, microsoft_mail_domains) = mail_server::domains();
        Ok(AttentionEmailDigestDelivery {
            credentials,
            known_mail_domains,
            microsoft_mail_domains,
            last_outcome: self.outcome().await?.last_outcome,
        })
    }

    async fn credentials(&self, expected: &EmailDigestSettings) -> AttentionMailCredentials {
        let _held = self.secrets.lock().await;
        let Ok(settings) = self.settings().await else {
            return AttentionMailCredentials::SettingsUnavailable {};
        };
        if !settings.same_mailbox(expected) {
            return AttentionMailCredentials::MailboxChanged {};
        }
        let status = match mail_server::resolve(&settings) {
            Ok(server) if server.is_microsoft() => self
                .account_status(Some(server.send_to))
                .await
                .map(|(sign_in, _)| (sign_in, false)),
            Ok(server) => self
                .has_password(&server)
                .await
                .map(|saved| (AttentionMailSignIn::SignedOut, saved)),
            Err(_) => Ok((AttentionMailSignIn::SignedOut, false)),
        };
        match status {
            Ok((sign_in, password_saved)) => AttentionMailCredentials::Read {
                sign_in,
                password_saved,
            },
            Err(refusal) => AttentionMailCredentials::Unavailable {
                cause: refusal.cause(),
            },
        }
    }

    // Reject an obsolete selection before canceling any send. Recheck after waiting for
    // the secret lock, then bind the password to the reviewed recipient and transport only.
    async fn password_edit(
        &self,
        expected: &EmailDigestSettings,
    ) -> Result<(MutexGuard<'_, ()>, String), DigestError> {
        let selected = self.check_mailbox(expected).await?;
        let server = mail_server::resolve(&selected).map_err(not_configured)?;
        if server.is_microsoft() {
            return Err(not_configured(AttentionDeliveryMissing::SignIn));
        }
        let held = self.stop_attempt().await;
        self.check_mailbox(expected).await?;
        Ok((held, mailbox_key(&server)))
    }

    async fn check_mailbox(
        &self,
        expected: &EmailDigestSettings,
    ) -> Result<EmailDigestSettings, DigestError> {
        let selected = self.settings().await?;
        if selected.same_mailbox(expected) {
            Ok(selected)
        } else {
            Err(not_configured(AttentionDeliveryMissing::MailboxChanged))
        }
    }

    /// Saves a write-only password. Refuses a changed or incomplete mailbox and a failed write.
    pub async fn save_password(
        &self,
        expected: &EmailDigestSettings,
        password: AttentionDeliverySecret,
    ) -> Result<(), DigestError> {
        let (_held, key) = self.password_edit(expected).await?;
        let password = SecretString::from(password.into_string());
        let secret = SecretString::from(format!("{key}{}", password.expose_secret()));
        self.keychain
            .write_verified(MAIL_PASSWORD_ACCOUNT, &secret)
            .await?;
        self.changed.notify_one();
        Ok(())
    }

    /// Cancels a send before removing its outcome and password. Refuses a changed mailbox,
    /// an unrelated password, or a failed read or removal.
    pub async fn remove_password(&self, expected: &EmailDigestSettings) -> Result<(), DigestError> {
        let (_held, key) = self.password_edit(expected).await?;
        if self
            .keychain
            .read(MAIL_PASSWORD_ACCOUNT)
            .await?
            .is_some_and(|secret| !secret.expose_secret().starts_with(&key))
        {
            return Err(not_configured(AttentionDeliveryMissing::MailboxChanged));
        }
        self.check_mailbox(expected).await?;
        self.remove_outcome().await?;
        self.keychain.remove(MAIL_PASSWORD_ACCOUNT).await?;
        self.changed.notify_one();
        Ok(())
    }

    /// Sends a test email even when automatic delivery is off. A missing setting refuses the call.
    pub async fn test_email(&self) -> Result<AttentionDeliveryTestResponse, DigestError> {
        let held = self.secrets.lock().await;
        let _attempt = self.attempt.lock().await;
        let settings = self.settings().await?;
        let server = mail_server::resolve(&settings).map_err(not_configured)?;
        let at = wire_time(self.now());
        let mut stamp = Stamp::new(Arc::clone(&self.writer), &[], at.clone());
        let cancel = CancellationToken::new();
        *lock(&self.cancel) = cancel.clone();
        let message = MailMessage::test();
        let result = tokio::select! {
            result = self.send(&server, &message, &mut stamp, held) => result?,
            () = cancel.cancelled() => return Err(not_configured(if server.is_microsoft() {
                AttentionDeliveryMissing::SignIn
            } else {
                AttentionDeliveryMissing::Password
            })),
        };
        Ok(AttentionDeliveryTestResponse {
            outcome: result.outcome(at, self.outcome().await?.undelivered),
        })
    }

    async fn send(
        &self,
        server: &MailServer<'_>,
        message: &MailMessage,
        stamp: &mut Stamp,
        held: MutexGuard<'_, ()>,
    ) -> Result<MailResult, DigestError> {
        if server.is_microsoft() {
            self.send_graph(server.send_to, Some(message), stamp).await
        } else {
            let password = self
                .password(server)
                .await?
                .ok_or_else(|| not_configured(AttentionDeliveryMissing::Password))?;
            drop(held);
            smtp::send(server, password, message, stamp).await
        }
    }

    async fn password(
        &self,
        server: &MailServer<'_>,
    ) -> Result<Option<SecretString>, KeychainRefusal> {
        let saved = self.keychain.read(MAIL_PASSWORD_ACCOUNT).await?;
        Ok(saved.and_then(|secret| {
            secret
                .expose_secret()
                .strip_prefix(&mailbox_key(server))
                .map(|password| SecretString::from(password.to_owned()))
        }))
    }

    async fn has_password(&self, server: &MailServer<'_>) -> Result<bool, KeychainRefusal> {
        if !self
            .keychain
            .accounts()
            .await?
            .iter()
            .any(|key| key == MAIL_PASSWORD_ACCOUNT)
        {
            return Ok(false);
        }
        Ok(self.password(server).await?.is_some())
    }

    async fn settings(&self) -> Result<EmailDigestSettings, DigestError> {
        Ok(self
            .settings
            .read_machine_settings()
            .await
            .map_err(DigestError::Settings)?
            .notifications
            .email_digest)
    }

    async fn outcome(&self) -> Result<ChannelOutcome, DigestError> {
        self.pool
            .read(ReadLength::Short, |reader| {
                Ok::<_, DigestError>(read_delivery_outcomes(reader)?.email_digest)
            })
            .await
    }

    async fn record(&self, at: WireInstant, result: MailResult) -> Result<(), DigestError> {
        let outcome = result.outcome(at, SafeInt::ZERO);
        let mut writes = vec![attempt_outcome_statement(
            CHANNEL,
            &outcome.at,
            outcome.result,
            outcome.cause,
            None,
            outcome.stage,
        )];
        if result != MailResult::Delivered {
            writes.push(undelivered_count_statement(CHANNEL));
        }
        writes.push(statement(&MACHINE_VERSION_BUMP_SQL, Vec::new()));
        self.writer.write(writes).await?;
        Ok(())
    }

    async fn remove_outcome(&self) -> Result<(), DigestError> {
        self.writer
            .write(vec![outcome_removal_statement(CHANNEL)])
            .await?;
        Ok(())
    }

    async fn stop_attempt(&self) -> MutexGuard<'_, ()> {
        lock(&self.cancel).cancel();
        let held = self.secrets.lock().await;
        lock(&self.cancel).cancel();
        drop(self.attempt.lock().await);
        held
    }

    fn now(&self) -> Timestamp {
        Timestamp::try_from(self.clock.now()).expect("the wall clock is in timestamp range")
    }
}

impl From<DigestError> for HandlerError {
    fn from(error: DigestError) -> Self {
        match error {
            DigestError::Refused(refusal) => Self::Refused(refusal),
            DigestError::Store(refusal) => Self::Refused(store_unavailable(refusal)),
            fault @ (DigestError::Settings(_)
            | DigestError::Pool(_)
            | DigestError::Read(_)
            | DigestError::Subject(_)
            | DigestError::Write(_)
            | DigestError::Random(_)
            | DigestError::Clock(_)
            | DigestError::Task(_)) => Self::Internal(Box::new(fault)),
        }
    }
}

impl MailResult {
    fn outcome(self, at: WireInstant, undelivered: SafeInt<0>) -> AttentionDeliveryOutcome {
        let result = match self {
            Self::Delivered => AttentionDeliveryResult::Delivered,
            Self::Refused(_) => AttentionDeliveryResult::Refused,
            Self::Unreachable => AttentionDeliveryResult::Unreachable,
            Self::TimedOut => AttentionDeliveryResult::TimedOut,
            Self::SignInRefused => AttentionDeliveryResult::SignInRefused,
            Self::NotEncrypted => AttentionDeliveryResult::NotEncrypted,
            Self::StoreUnavailable(_) => AttentionDeliveryResult::StoreUnavailable,
        };
        AttentionDeliveryOutcome {
            at,
            result,
            stage: if let Self::Refused(stage) = self {
                Some(stage)
            } else {
                None
            },
            cause: if let Self::StoreUnavailable(cause) = self {
                Some(cause)
            } else {
                None
            },
            http_status: None,
            undelivered,
        }
    }
}

// A settings change must never send a saved password to a new server, even across a restart.
fn mailbox_key(server: &MailServer<'_>) -> String {
    let identity = (server.send_to, server.host, server.port, server.user_name);
    let bytes = serde_json::to_vec(&identity).expect("an outgoing mailbox is text and a port");
    blake3::hash(&bytes).to_hex().to_string()
}

fn wire_time(timestamp: Timestamp) -> WireInstant {
    WireInstant::from_timestamp(timestamp).expect("the wall clock reads after year zero")
}

// All mail intervals are fixed, nonnegative durations. Overflow can only be in the future.
fn deadline(start: Timestamp, interval: Duration) -> Timestamp {
    start.checked_add(interval).unwrap_or(Timestamp::MAX)
}

fn not_configured(missing: AttentionDeliveryMissing) -> DigestError {
    DomainError::new(
        "The mail account is not set up.",
        RefusalCode::AttentionDeliveryNotConfigured,
    )
    .with_detail(AttentionDeliveryNotConfiguredDetails { missing })
    .into()
}
