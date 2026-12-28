//! Delivery settings and outcomes. Only a newly minted signing secret leaves the service.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use strum::{IntoStaticStr, VariantArray};

use super::ATTENTION_DELIVERY_SECRET_MAX_LEN;
use crate::keychain::KeychainRefusalCause;
use crate::machine::settings::EmailDigestSettings;
use crate::session::event_cursor::EventCursor;
use crate::wire::instant::WireInstant;
use crate::wire::integer::{BoundedInt, SafeInt};
use crate::wire::text::{FreeFormText, NonEmptyText, pattern_text};
use crate::wire::{NullableSchema, nullable};

/// The two ways a moment leaves the machine.
#[derive(
    Clone,
    Copy,
    Debug,
    PartialEq,
    Eq,
    Hash,
    Serialize,
    Deserialize,
    JsonSchema,
    IntoStaticStr,
    VariantArray,
)]
#[serde(rename_all = "camelCase")]
#[strum(serialize_all = "camelCase")]
pub enum AttentionDeliveryChannel {
    /// The person's web address.
    WebAddress,
    /// The email digest.
    EmailDigest,
}

/// Which part of the email the server refused.
#[derive(
    Clone,
    Copy,
    Debug,
    PartialEq,
    Eq,
    Serialize,
    Deserialize,
    JsonSchema,
    IntoStaticStr,
    VariantArray,
)]
#[serde(rename_all = "camelCase")]
#[strum(serialize_all = "camelCase")]
pub enum AttentionDeliveryRefusalStage {
    /// The envelope or the attempt to start the message.
    Address,
    /// The message after submission.
    Message,
}

/// How one delivery attempt ended.
#[derive(
    Clone,
    Copy,
    Debug,
    PartialEq,
    Eq,
    Hash,
    Serialize,
    Deserialize,
    JsonSchema,
    IntoStaticStr,
    VariantArray,
)]
#[serde(rename_all = "camelCase")]
#[strum(serialize_all = "camelCase")]
pub enum AttentionDeliveryResult {
    /// Accepted.
    Delivered,
    /// Refused by the address.
    Refused,
    /// No answer.
    Unreachable,
    /// No answer in time.
    TimedOut,
    /// The mail server refused the sign-in.
    SignInRefused,
    /// The mail server would not encrypt, so nothing was sent.
    NotEncrypted,
    /// The keychain could not be used or held no usable secret, so nothing was sent.
    StoreUnavailable,
}

/// Why a channel's secret could not be used: the keychain is locked or cannot be opened, or the web
/// address is saved with a signing secret that is missing or damaged. The email digest never reads
/// `secretMissing` or `secretDamaged`, since a missing mail password is
/// `attention.delivery.notConfigured`.
#[derive(
    Clone,
    Copy,
    Debug,
    PartialEq,
    Eq,
    Hash,
    Serialize,
    Deserialize,
    JsonSchema,
    IntoStaticStr,
    VariantArray,
)]
#[serde(rename_all = "camelCase")]
#[strum(serialize_all = "camelCase")]
pub enum AttentionDeliveryStoreUnavailableCause {
    /// The keychain is locked.
    Locked,
    /// The keychain cannot be used now, or this machine has none the app can use.
    Unavailable,
    /// The web address's signing secret is missing from the keychain.
    SecretMissing,
    /// The web address's stored signing secret is not `whsec_` and base64.
    SecretDamaged,
}

impl From<KeychainRefusalCause> for AttentionDeliveryStoreUnavailableCause {
    /// The keychain's own cause.
    fn from(cause: KeychainRefusalCause) -> Self {
        match cause {
            KeychainRefusalCause::Locked => Self::Locked,
            KeychainRefusalCause::Unavailable => Self::Unavailable,
        }
    }
}

/// A channel's last attempt. `httpStatus` is the address's answer, `null` where it gave none;
/// `cause` is present exactly on a `storeUnavailable` attempt; `undelivered` counts the messages
/// given up on since the last delivery.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
#[garde(custom(|outcome: &Self, (): &()| {
    if outcome.stage.is_some() && outcome.result != AttentionDeliveryResult::Refused {
        return Err(garde::Error::new("only a refused email carries a stage"));
    }
    let mail_refusal = outcome.stage.is_some() || matches!(
        outcome.result,
        AttentionDeliveryResult::SignInRefused | AttentionDeliveryResult::NotEncrypted
    );
    if outcome.smtp_code.is_some() && (outcome.http_status.is_some() || !mail_refusal) {
        return Err(garde::Error::new("only a mail server refusal carries an SMTP code"));
    }
    if outcome.cause.is_some() == (outcome.result == AttentionDeliveryResult::StoreUnavailable) {
        Ok(())
    } else {
        Err(garde::Error::new("cause is present exactly on a storeUnavailable attempt"))
    }
}))]
#[schemars(extend(
    "allOf" = [{
        "if": { "type": "object", "properties": { "stage": true }, "required": ["stage"] },
        "then": { "type": "object", "properties": { "result": { "const": "refused" } } }
    }, {
        "if": { "type": "object", "properties": { "smtpCode": true }, "required": ["smtpCode"] },
        "then": {
            "type": "object",
            "properties": { "httpStatus": { "type": "null" } },
            "anyOf": [
                { "type": "object", "properties": { "stage": true }, "required": ["stage"] },
                { "type": "object", "properties": {
                    "result": { "enum": ["signInRefused", "notEncrypted"] }
                } }
            ]
        }
    }],
    "if" = {
        "type": "object",
        "properties": { "result": { "const": "storeUnavailable" } },
        "required": ["result"],
    },
    "then" = { "type": "object", "properties": { "cause": true }, "required": ["cause"] },
    "else" = { "type": "object", "not": { "required": ["cause"] } },
))]
pub struct AttentionDeliveryOutcome {
    /// When.
    #[garde(dive)]
    pub at: WireInstant,
    /// How it ended.
    pub result: AttentionDeliveryResult,
    /// Why the secret could not be used, on a `storeUnavailable` attempt alone.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "AttentionDeliveryStoreUnavailableCause")]
    pub cause: Option<AttentionDeliveryStoreUnavailableCause>,
    /// What the mail server refused. A web address never carries this.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "AttentionDeliveryRefusalStage")]
    pub stage: Option<AttentionDeliveryRefusalStage>,
    /// The rejected SMTP exchange's three-digit reply, without the server's text.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "BoundedInt<200, 599>")]
    pub smtp_code: Option<BoundedInt<200, 599>>,
    /// The address's HTTP status, or `null`.
    #[serde(deserialize_with = "nullable")]
    #[schemars(with = "NullableSchema<BoundedInt<100, 599>>")]
    pub http_status: Option<BoundedInt<100, 599>>,
    /// Messages given up on since the last delivery.
    pub undelivered: SafeInt<0>,
}

/// The public part of a saved address. A refused read proves nothing about whether it exists.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "state", rename_all = "camelCase", deny_unknown_fields)]
pub enum AttentionWebAddressReading {
    /// Only the scheme and host may leave the service.
    Saved {
        /// The saved address as `scheme://host`, without the port, path or query.
        host: NonEmptyText,
    },
    /// No address has been saved.
    Empty {},
    /// The keychain refused the read.
    Unavailable {
        /// Why the service could not check for a saved address.
        cause: KeychainRefusalCause,
    },
}

/// What the web address last did, independently of access to the address itself.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
#[garde(custom(|delivery: &Self, (): &()| {
    if delivery.last_outcome.as_ref().is_some_and(|outcome|
        outcome.stage.is_some() || outcome.smtp_code.is_some()) {
        return Err(garde::Error::new("web addresses never carry a mail stage or SMTP code"));
    }
    Ok(())
}))]
#[schemars(extend(
    "allOf" = [{ "type": "object", "properties": { "lastOutcome": {
        "not": {
            "type": "object",
            "properties": { "stage": true, "smtpCode": true },
            "anyOf": [{ "required": ["stage"] }, { "required": ["smtpCode"] }]
        }
    } } }],
))]
pub struct AttentionWebAddressDelivery {
    /// The address reading from the credential store.
    pub address: AttentionWebAddressReading,
    /// Its last attempt, or `null`.
    #[serde(deserialize_with = "nullable")]
    #[schemars(with = "NullableSchema<AttentionDeliveryOutcome>")]
    #[garde(dive)]
    pub last_outcome: Option<AttentionDeliveryOutcome>,
}

pattern_text! {
    /// A key in the mail server directory.
    pub struct MailDomain("^[a-z0-9.-]+$", max = 253);
}

/// Whether this mailbox has a usable Microsoft sign-in.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum AttentionMailSignIn {
    /// No matching account is saved.
    SignedOut,
    /// The saved sign-in can send.
    SignedIn,
    /// Microsoft refused renewal.
    Refused,
}

/// The account that the person reviewed for listing or removing a password.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct AttentionMailboxRequest {
    /// Only the recipient and transport fields are compared.
    pub expected: EmailDigestSettings,
}

/// Only the selected mailbox's credential status, never the password or token.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(
    tag = "state",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum AttentionMailCredentials {
    /// Credentials for the recipient and transport currently displayed.
    Read {
        /// The Microsoft sign-in status for this mailbox.
        sign_in: AttentionMailSignIn,
        /// Whether a password is saved for this recipient, server, port and user name.
        password_saved: bool,
    },
    /// The keychain refused the read.
    Unavailable {
        /// Why the service could not check this mailbox's credentials.
        cause: KeychainRefusalCause,
    },
    /// The saved recipient or transport changed since the window's settings read.
    MailboxChanged {},
    /// The machine's current mailbox could not be read.
    SettingsUnavailable {},
}

/// What the email digest last did; the mail password is never sent.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
#[garde(custom(|delivery: &Self, (): &()| {
    if delivery.last_outcome.as_ref().is_some_and(|outcome|
        (outcome.result == AttentionDeliveryResult::Refused) != outcome.stage.is_some()) {
        Err(garde::Error::new("a refused email must identify the refusal stage"))
    } else {
        Ok(())
    }
}))]
#[schemars(extend(
    "allOf" = [{ "type": "object", "properties": { "lastOutcome": {
        "if": { "type": "object", "properties": { "result": { "const": "refused" } } },
        "then": { "type": "object", "properties": { "stage": true }, "required": ["stage"] }
    } } }],
))]
pub struct AttentionEmailDigestDelivery {
    /// The current credential reading for this mailbox.
    pub credentials: AttentionMailCredentials,
    /// Domains and aliases the service already knows how to reach.
    pub known_mail_domains: Vec<MailDomain>,
    /// Domains and aliases that use Microsoft sign-in.
    pub microsoft_mail_domains: Vec<MailDomain>,
    /// Its last attempt, or `null`.
    #[serde(deserialize_with = "nullable")]
    #[schemars(with = "NullableSchema<AttentionDeliveryOutcome>")]
    #[garde(dive)]
    pub last_outcome: Option<AttentionDeliveryOutcome>,
}

/// What each channel last did.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AttentionDeliveryListResponse {
    /// The web address.
    #[garde(dive)]
    pub web_address: AttentionWebAddressDelivery,
    /// The email digest.
    #[garde(dive)]
    pub email_digest: AttentionEmailDigestDelivery,
}

/// `attention.delivery.test`: sends one test message on a channel.
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate,
)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct AttentionDeliveryTestRequest {
    /// The channel.
    pub channel: AttentionDeliveryChannel,
}

/// How the test ended.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AttentionDeliveryTestResponse {
    /// The attempt.
    #[garde(dive)]
    pub outcome: AttentionDeliveryOutcome,
}

/// A delivery secret: the mail password or the web address.
pub type AttentionDeliverySecret = FreeFormText<ATTENTION_DELIVERY_SECRET_MAX_LEN>;

/// `attention.mailPassword.update`: saves the mail account's password. Write-only: it is sealed and
/// never sent back.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct AttentionMailPasswordUpdateRequest {
    /// The recipient and transport reviewed before entering the password.
    pub expected: EmailDigestSettings,
    /// The password.
    pub password: AttentionDeliverySecret,
}

/// `attention.webAddress.update`: saves the web address, a secret because chat services put their
/// token in it. Text that is not an `http` or `https` address with a host is refused and nothing
/// is saved.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct AttentionWebAddressUpdateRequest {
    /// The address, with an `http` or `https` scheme and a host.
    pub address: AttentionDeliverySecret,
}

/// The saved address's scheme and host, and the signing secret the receiver checks each message
/// with: minted by the first save and shown this once, `null` on every later save.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct AttentionWebAddressUpdateResponse {
    /// The saved address's scheme and host.
    pub host: NonEmptyText,
    /// The signing secret, or `null`.
    #[serde(deserialize_with = "nullable")]
    #[schemars(with = "NullableSchema<NonEmptyText>")]
    pub signing_secret: Option<NonEmptyText>,
}

/// A new signing secret, shown this once; the old one stops verifying at once.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct AttentionWebAddressSecretRotateResponse {
    /// The secret.
    pub signing_secret: NonEmptyText,
}

/// The `attention.delivery.storeUnavailable` refusal's details: why the keychain holding the
/// delivery secrets could not be used.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AttentionDeliveryStoreUnavailableDetails {
    /// Why.
    pub cause: KeychainRefusalCause,
}

/// What a channel still needs before it can send.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum AttentionDeliveryMissing {
    /// The web address or the address the digest goes to.
    Address,
    /// An outgoing mail server for an unknown domain.
    MailServer,
    /// A Microsoft sign-in.
    SignIn,
    /// The mail password.
    Password,
    /// The reviewed recipient or transport is no longer selected.
    MailboxChanged,
}

/// The `attention.delivery.notConfigured` refusal's details.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AttentionDeliveryNotConfiguredDetails {
    /// What is missing.
    pub missing: AttentionDeliveryMissing,
}

/// The browser address for a new sign-in and where to follow its completion.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct AttentionMailAccountSignInResponse {
    /// The sign-in page.
    pub authorization_url: NonEmptyText,
    /// Follow the service's log from here so a fast reply is never lost.
    pub after_cursor: EventCursor,
}

/// Whether the Microsoft sign-in succeeded.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum AttentionMailSignInOutcome {
    /// The account is saved.
    Success,
    /// No sign-in was saved.
    Failure,
}

/// Why the sign-in did not finish.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum AttentionMailSignInReason {
    /// Canceled before the browser returned.
    Canceled,
    /// No reply in time.
    Expired,
    /// The browser chose a different mailbox.
    DifferentAccount,
    /// Microsoft refused the request or did not answer.
    Failed,
    /// The keychain is locked.
    Locked,
    /// The keychain is unavailable.
    Unavailable,
}

/// The end of one sign-in attempt. No token or account identifier leaves the service.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct AttentionMailAccountSignInCompletedPayload {
    /// Whether the account was saved.
    pub outcome: AttentionMailSignInOutcome,
    /// Why it was not saved.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "AttentionMailSignInReason")]
    pub reason: Option<AttentionMailSignInReason>,
}
