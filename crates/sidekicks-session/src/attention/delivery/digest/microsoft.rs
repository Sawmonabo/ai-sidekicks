//! Mail through the signed-in Microsoft account. The digest's lock serializes changes to the
//! account with token rotation and delivery. A browser wait never holds that lock.

use std::borrow::Cow;
use std::error::Error;
use std::sync::Arc;
use std::time::Duration;

use jiff::Timestamp;
use oauth2::RefreshToken;
use secrecy::{ExposeSecret as _, SecretString};
use serde::{Deserialize, Serialize};
use sidekicks_contracts::attention::{AttentionDeliveryMissing, AttentionMailSignIn};
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_std::outbound_http::KeptOutboundClient;
use sidekicks_store::credential_store::KeychainRefusal;
use sidekicks_store::events::log_service::EventLogService;
use tokio::sync::Mutex;

use self::sign_in::SignIn;
use super::{DigestError, EmailDigest, MailMessage, MailResult, Stamp, not_configured};

mod graph;
mod oauth;
mod sign_in;

/// Keychain account shared by the sign-in and its refusal marker.
pub(super) const SIGN_IN_ACCOUNT: &str = "mail-sign-in";
const REFRESH_INTERVAL: Duration = Duration::from_hours(80 * 24);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

/// The public application's endpoints and the one pending browser sign-in.
pub(super) struct MicrosoftMail {
    log: Arc<EventLogService>,
    sign_in: Mutex<SignIn>,
    http: KeptOutboundClient,
    client_id: Option<uuid::Uuid>,
    token_endpoint: Cow<'static, str>,
    send_endpoint: Cow<'static, str>,
}

// The address fingerprint binds a token to the checked recipient across settings edits. Neither
// changing Send to nor switching servers can turn a previous sign-in into another address's.
#[derive(Deserialize, Serialize)]
#[serde(untagged, deny_unknown_fields, rename_all_fields = "camelCase")]
enum Account {
    SignedIn {
        recipient: String,
        refresh_token: RefreshToken,
        refreshed_at: WireInstant,
    },
    Refused {
        recipient: String,
        refused_at: WireInstant,
    },
}

impl MicrosoftMail {
    /// Keeps no HTTP connections or listeners until the person uses Microsoft mail.
    pub(super) fn new(log: Arc<EventLogService>) -> Self {
        Self {
            log,
            sign_in: Mutex::default(),
            http: KeptOutboundClient::new(1),
            client_id: option_env!("SIDEKICKS_MICROSOFT_MAIL_CLIENT_ID")
                .and_then(|id| uuid::Uuid::try_parse(id).ok()),
            token_endpoint: Cow::Borrowed(
                "https://login.microsoftonline.com/common/oauth2/v2.0/token",
            ),
            send_endpoint: Cow::Borrowed("https://graph.microsoft.com/v1.0/me/sendMail"),
        }
    }

    /// Ends a pending sign-in and waits until its event has been written.
    pub(super) async fn stop(&self) {
        self.sign_in.lock().await.stop().await;
    }
}

impl EmailDigest {
    /// Reads the sign-in and its next idle refresh together. A keychain refusal stays a refusal.
    pub(super) async fn account_status(
        &self,
        send_to: Option<&str>,
    ) -> Result<(AttentionMailSignIn, Option<Timestamp>), KeychainRefusal> {
        let Some(address) = send_to else {
            return Ok((AttentionMailSignIn::SignedOut, None));
        };
        Ok(match self.read_account().await? {
            Some(Account::SignedIn {
                recipient,
                refreshed_at,
                ..
            }) if recipient == fingerprint(address) => (
                AttentionMailSignIn::SignedIn,
                refreshed_at
                    .timestamp()
                    .map(|at| at.saturating_add(REFRESH_INTERVAL)),
            ),
            Some(Account::Refused { recipient, .. }) if recipient == fingerprint(address) => {
                (AttentionMailSignIn::Refused, None)
            }
            Some(Account::Refused { .. } | Account::SignedIn { .. }) | None => {
                (AttentionMailSignIn::SignedOut, None)
            }
        })
    }

    /// Refreshes once before sending, or just refreshes for an idle account. A missing or refused
    /// sign-in stops before the network, and a failed stamp stops before the post.
    pub(super) async fn send_graph(
        &self,
        send_to: &str,
        message: Option<&MailMessage>,
        stamp: &mut Stamp,
    ) -> Result<MailResult, DigestError> {
        let Some(Account::SignedIn {
            recipient,
            refresh_token,
            ..
        }) = self.read_account().await?
        else {
            return Err(not_configured(AttentionDeliveryMissing::SignIn));
        };
        if recipient != fingerprint(send_to) {
            return Err(not_configured(AttentionDeliveryMissing::SignIn));
        }
        let tokens = match self.microsoft.refresh(&refresh_token).await {
            Ok(tokens) => tokens,
            Err(oauth::Failure::Refused) => {
                self.mark_refused(recipient).await;
                return Ok(MailResult::SignInRefused);
            }
            Err(oauth::Failure::Unreachable) => return Ok(MailResult::Unreachable),
            Err(oauth::Failure::TimedOut) => return Ok(MailResult::TimedOut),
        };
        // Advance the idle deadline even when the server keeps the same refresh token.
        let rotated = tokens.refresh.unwrap_or(refresh_token);
        if let Err(error) = self.save_token(&recipient, rotated).await {
            tracing::warn!(
                error = &error as &(dyn Error + 'static),
                "the refreshed mail sign-in could not be saved"
            );
            if message.is_none() {
                return Err(error.into());
            }
        }
        let Some(message) = message else {
            return Ok(MailResult::Delivered);
        };
        self.post_message(send_to, recipient, message, tokens.access, stamp)
            .await
    }

    async fn read_account(&self) -> Result<Option<Account>, KeychainRefusal> {
        let Some(item) = self.keychain.read(SIGN_IN_ACCOUNT).await? else {
            return Ok(None);
        };
        match serde_json::from_str(item.expose_secret()) {
            Ok(account) => Ok(Some(account)),
            Err(error) => {
                // A parse error may quote token bytes.
                tracing::warn!(kind = ?error.classify(), "the saved mail account is unreadable");
                Ok(None)
            }
        }
    }

    async fn save_token(
        &self,
        recipient: &str,
        refresh_token: RefreshToken,
    ) -> Result<(), KeychainRefusal> {
        self.save_account(Account::SignedIn {
            recipient: recipient.to_owned(),
            refresh_token,
            refreshed_at: self.mail_instant(),
        })
        .await
    }

    async fn mark_refused(&self, recipient: String) {
        if let Err(error) = self
            .save_account(Account::Refused {
                recipient,
                refused_at: self.mail_instant(),
            })
            .await
        {
            tracing::warn!(
                error = &error as &(dyn Error + 'static),
                "the refused mail sign-in could not be recorded"
            );
        }
        self.changed.notify_one();
    }

    fn mail_instant(&self) -> WireInstant {
        WireInstant::from_timestamp(self.now()).expect("the clock reads after year 0000")
    }

    async fn save_account(&self, account: Account) -> Result<(), KeychainRefusal> {
        let item = SecretString::from(
            serde_json::to_string(&account).expect("an account holds only text fields"),
        );
        self.keychain.write_verified(SIGN_IN_ACCOUNT, &item).await
    }
}

fn fingerprint(address: &str) -> String {
    blake3::hash(address.to_ascii_lowercase().as_bytes())
        .to_hex()
        .to_string()
}
