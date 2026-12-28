//! The passkey ceremonies the control plane runs as relying party: issuing registration and
//! sign-in options, and verifying what the authenticator answered. Each issue leg records a
//! single-use challenge and hands back the transaction id its verify leg quotes; a sign-in's verify
//! reply carries a freshly issued token pair bound to the caller's `DPoP` key. The sign-in page
//! issues options against the pushed request it was opened with, and its approval and account
//! creation answer with where the browser goes next.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::account::methods::{ACCOUNT_NAME_JSON_BYTES, fits_token_reply};
use crate::account::oauth::{OAuth32ByteValue, OAuthRequestUri};
use crate::device::{AppVersion, LinkHost};
use crate::internal::branded::branded_uuid_id;
use crate::method::methods;
use crate::session::id::UserId;
use crate::trust_statement::{
    ChallengeNonce, ChannelPublicKey, CoseAlgorithm, DeviceId, IdentityPublicKey, PasskeyId,
    PasskeyPublicKey, PlatformDescription, TrustName, TrustStatementHash,
};
use crate::typescript::{Definition, TypeScriptModule, ts_constants};
use crate::web_address::WebAddress;
use crate::wire::base64::Base64UrlText;
use crate::wire::instant::WireInstant;
use crate::wire::list::BoundedVec;
use crate::wire::record::JsonRecord;
use crate::wire::text::{BoundedText, FreeFormText, pattern_text};
use crate::wire::{self, Never, True, literal};

ts_constants! {
    /// Lifetime in seconds of an access token issued with a passkey, code or link grant.
    pub const ACCESS_TOKEN_LIFETIME_SECONDS: u32 = 900;
    /// How long a ceremony's options stay good, in milliseconds: the challenge's own five minutes.
    pub const CEREMONY_TIMEOUT_MS: u32 = 300_000;
    /// The longest base64url part of an authenticator's answer a verify leg reads.
    pub const CEREMONY_PART_MAX_LEN: usize = 16_384;
    /// The longest relying party id or origin: a host name of 253 characters and its scheme.
    pub const RELYING_PARTY_TEXT_MAX_LEN: usize = 261;
    /// The most transports one credential lists.
    pub const CREDENTIAL_TRANSPORTS_MAX: usize = 16;
}

/// The longest transport name an authenticator reports, such as `internal` or `hybrid`.
const TRANSPORT_MAX_LEN: usize = 32;

/// A server-chosen challenge: 32 random bytes, or SHA-256 of a nonce and a statement's hash.
pub type WebAuthnChallenge = Base64UrlText<43, 43>;

/// A user handle: the account's `identity_ref`, at most 64 bytes.
pub type UserHandle = Base64UrlText<1, 86>;

/// One base64url part of an authenticator's answer.
pub type CeremonyPart = Base64UrlText<1, CEREMONY_PART_MAX_LEN>;

/// A relying party id or an origin.
pub type RelyingPartyText = BoundedText<1, RELYING_PARTY_TEXT_MAX_LEN>;

/// A transport an authenticator reports, kept as the platform names it.
pub type TransportName = BoundedText<1, TRANSPORT_MAX_LEN>;

/// The transports one credential lists.
pub type Transports = BoundedVec<TransportName, 0, CREDENTIAL_TRANSPORTS_MAX>;

branded_uuid_id! {
    /// The handle one ceremony's options and its verify share: minted with the challenge,
    /// single-use, and good only until the challenge expires.
    WebAuthnTransactionId
}

pattern_text! {
    /// An authenticator's AAGUID as lowercase hyphenated hex: 16 bytes the maker chose, so any
    /// version and variant bits; all zeros when the authenticator names none.
    pub struct Aaguid("^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$");

    /// A PASETO v4.public access token.
    pub struct AccessToken("^v4\\.public\\.[A-Za-z0-9_-]+$") redacted;

    /// A PASETO v4.local refresh token.
    pub struct RefreshToken("^v4\\.local\\.[A-Za-z0-9_-]+$") redacted;
}

literal! {
    /// The credential type every passkey has.
    pub enum PublicKeyCredentialType = "public-key";

    /// The one requirement level the relying party sets: a discoverable credential and user
    /// verification are both required.
    pub enum Required = "required";

    /// The attestation the relying party asks for: none.
    pub enum NoAttestation = "none";
}

/// Where an authenticator sits, as the platform reports it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum AuthenticatorAttachment {
    /// Built into the device.
    Platform,
    /// A security key or a phone reached across devices.
    CrossPlatform,
}

/// A hint about which authenticator to offer first; the relying party sends none.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum PublicKeyCredentialHint {
    /// A security key.
    SecurityKey,
    /// The device's own authenticator.
    ClientDevice,
    /// A phone reached across devices.
    Hybrid,
}

/// The relying party the options name.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RelyingPartyEntity {
    /// The name an authenticator may show.
    pub name: RelyingPartyText,
    /// The relying party id: the control plane's host.
    pub id: RelyingPartyText,
}

/// The account the passkey is made for.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct UserEntity {
    /// The user handle, the account's `identity_ref`.
    pub id: UserHandle,
    /// The account's name, which a password manager shows as the passkey's label.
    pub name: FreeFormText<{ usize::MAX }>,
    /// The account's name again, as `WebAuthn` asks for both.
    pub display_name: FreeFormText<{ usize::MAX }>,
}

/// One algorithm the relying party takes.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CredentialParameter {
    /// The credential type.
    #[serde(rename = "type")]
    pub credential_type: PublicKeyCredentialType,
    /// The algorithm.
    pub alg: CoseAlgorithm,
}

/// A passkey the account already holds, so the authenticator does not make a second one.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CredentialDescriptor {
    /// The credential type.
    #[serde(rename = "type")]
    pub credential_type: PublicKeyCredentialType,
    /// The passkey's credential id.
    pub id: PasskeyId,
    /// The transports its authenticator reported.
    pub transports: Transports,
}

/// What the relying party asks of the authenticator.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AuthenticatorSelection {
    /// A discoverable credential.
    pub resident_key: Required,
    /// The same, in the older member.
    pub require_resident_key: True,
    /// User verification.
    pub user_verification: Required,
}

/// The extensions registration asks for.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RegistrationExtensions {
    /// Ask the client to report whether the credential is discoverable.
    pub cred_props: True,
}

/// The options a client passes to `navigator.credentials.create()`, in `WebAuthn`'s JSON form.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RegistrationOptions {
    /// The relying party.
    pub rp: RelyingPartyEntity,
    /// The account.
    pub user: UserEntity,
    /// The challenge.
    pub challenge: WebAuthnChallenge,
    /// The algorithms taken: `EdDSA`, ES256 and RS256.
    pub pub_key_cred_params: Vec<CredentialParameter>,
    /// How long the ceremony may take, in milliseconds.
    pub timeout: u32,
    /// The account's passkeys.
    pub exclude_credentials: Vec<CredentialDescriptor>,
    /// What the authenticator must do.
    pub authenticator_selection: AuthenticatorSelection,
    /// No attestation.
    pub attestation: NoAttestation,
    /// The extensions asked for.
    pub extensions: RegistrationExtensions,
    /// No hint.
    pub hints: Vec<PublicKeyCredentialHint>,
}

/// The options a client passes to `navigator.credentials.get()`, in `WebAuthn`'s JSON form.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AuthenticationOptions {
    /// The challenge.
    pub challenge: WebAuthnChallenge,
    /// The relying party id.
    pub rp_id: RelyingPartyText,
    /// How long the ceremony may take, in milliseconds.
    pub timeout: u32,
    /// User verification.
    pub user_verification: Required,
    /// The one passkey that may answer, for account creation's first passkey; absent elsewhere, so
    /// the authenticator offers any passkey it holds for the relying party.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "wire::present"
    )]
    #[schemars(with = "Vec<CredentialDescriptor>")]
    pub allow_credentials: Option<Vec<CredentialDescriptor>>,
}

/// The reply to a registration options issue: the options and the transaction the verify quotes.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct WebAuthnRegistrationOptionsIssueResponse {
    /// The transaction.
    pub transaction_id: WebAuthnTransactionId,
    /// The options.
    pub options: RegistrationOptions,
}

/// Account creation's registration options issue on the sign-in page, which needs no sign-in: the
/// pushed request the page was opened with and the name the person typed.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct WebAuthnAccountCreationOptionsIssueRequest {
    /// The pushed request.
    pub request_uri: OAuthRequestUri,
    /// The new account's name.
    #[schemars(extend("maxJsonBytes" = ACCOUNT_NAME_JSON_BYTES))]
    #[garde(custom(fits_token_reply))]
    pub display_name: FreeFormText<{ usize::MAX }>,
}

/// A passkey added to the signed-in account: `{}`, since the caller's sign-in names the account.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct WebAuthnPasskeyAdditionOptionsIssueRequest {
    /// Never on this arm: a pushed request is the sign-in page's.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "wire::present"
    )]
    #[schemars(with = "Never")]
    pub request_uri: Option<Never>,
    /// Never on this arm: the account already has its name.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "wire::present"
    )]
    #[schemars(with = "Never")]
    pub display_name: Option<Never>,
}

/// A registration options issue: a passkey added to the signed-in account, or account creation's
/// arm on the sign-in page.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(untagged)]
pub enum WebAuthnRegistrationOptionsIssueRequest {
    /// Account creation on the sign-in page.
    AccountCreation(#[garde(dive)] WebAuthnAccountCreationOptionsIssueRequest),
    /// A passkey added to the signed-in account.
    PasskeyAddition(#[garde(dive)] WebAuthnPasskeyAdditionOptionsIssueRequest),
}

/// A sign-in options issue for a statement: with a `statementHash`, the challenge binds the
/// statement the passkey is to sign.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct WebAuthnStatementOptionsIssueRequest {
    /// The hash of the statement the passkey is to sign.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "wire::present"
    )]
    #[schemars(with = "TrustStatementHash")]
    pub statement_hash: Option<TrustStatementHash>,
    /// Never on this arm: a pushed request is the sign-in page's.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "wire::present"
    )]
    #[schemars(with = "Never")]
    pub request_uri: Option<Never>,
    /// Never on this arm: only the first passkey's arm names the passkey that may answer.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "wire::present"
    )]
    #[schemars(with = "Never")]
    pub credential_id: Option<Never>,
}

/// Account creation's first passkey on the sign-in page: the challenge is made from the pushed
/// request's PKCE challenge, and only the passkey just made may answer it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct WebAuthnFirstPasskeyOptionsIssueRequest {
    /// The pushed request.
    pub request_uri: OAuthRequestUri,
    /// The passkey just made.
    pub credential_id: PasskeyId,
    /// Never on this arm: the challenge is made from the pushed request, not a statement.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "wire::present"
    )]
    #[schemars(with = "Never")]
    pub statement_hash: Option<Never>,
}

/// A sign-in on the sign-in page: for a machine new to the account, the control plane builds its
/// `machine.added` from the pushed request, so the page never supplies what the passkey signs.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct WebAuthnRequestOptionsIssueRequest {
    /// The pushed request.
    pub request_uri: OAuthRequestUri,
    /// Never on this arm: any passkey of the account may answer.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "wire::present"
    )]
    #[schemars(with = "Never")]
    pub credential_id: Option<Never>,
    /// Never on this arm: the control plane builds the statement from the pushed request.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "wire::present"
    )]
    #[schemars(with = "Never")]
    pub statement_hash: Option<Never>,
}

/// A new installation's proposed keys for a passkey sign-in. The account and
/// current predecessor come from the issuer.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct PasskeyDeviceLink {
    /// The new installation.
    pub device_id: DeviceId,
    /// Its public signing key.
    pub identity_key: IdentityPublicKey,
    /// Its public channel key.
    pub channel_key: ChannelPublicKey,
    /// The name to show on other installations.
    pub name: TrustName,
    /// The platform holding these keys.
    pub platform: PlatformDescription,
    /// The app that holds this device.
    pub kind: LinkHost,
    /// The version requesting the link.
    pub app_version: AppVersion,
    /// The instant the new installation will verify in the signed statement.
    #[garde(dive)]
    pub issued_at: WireInstant,
    /// The `DPoP` key that must claim the sign-in.
    pub proof_key_thumbprint: OAuth32ByteValue,
}

/// An unauthenticated request to sign the new device's enrollment.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WebAuthnDeviceLinkOptionsIssueRequest {
    /// Facts for this new installation.
    #[garde(dive)]
    pub link: PasskeyDeviceLink,
}

/// A sign-in options issue for a device, statement, account creation's first passkey, or a
/// sign-in on the sign-in page. An arm reads only its own members, so `{requestUri}` never reads as
/// the first passkey's arm and `{}` never as a sign-in page's.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(untagged)]
pub enum WebAuthnAuthenticationOptionsIssueRequest {
    /// Link a phone or browser in the sign-in ceremony.
    Link(#[garde(dive)] Box<WebAuthnDeviceLinkOptionsIssueRequest>),
    /// Account creation's first passkey.
    FirstPasskey(#[garde(dive)] WebAuthnFirstPasskeyOptionsIssueRequest),
    /// A sign-in on the sign-in page.
    Request(#[garde(dive)] WebAuthnRequestOptionsIssueRequest),
    /// A statement a passkey is to sign, or none.
    Statement(#[garde(dive)] WebAuthnStatementOptionsIssueRequest),
}

/// The reply to a sign-in options issue.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct WebAuthnAuthenticationOptionsIssueResponse {
    /// The transaction.
    pub transaction_id: WebAuthnTransactionId,
    /// The origin the assertion is verified against.
    pub origin: RelyingPartyText,
    /// The options.
    pub options: AuthenticationOptions,
    /// Only on a device link, the predecessor needed to check the challenge.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "wire::present"
    )]
    #[schemars(with = "TrustStatementHash")]
    pub previous_hash: Option<TrustStatementHash>,
    /// With a statement, the nonce the challenge was made from: SHA-256(nonce ‖ hash).
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "wire::present"
    )]
    #[schemars(with = "ChallengeNonce")]
    pub challenge_nonce: Option<ChallengeNonce>,
}

/// An authenticator's answer to `create()`, in `WebAuthn`'s JSON form.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct AttestationResponse {
    /// The client data.
    #[serde(rename = "clientDataJSON")]
    pub client_data_json: CeremonyPart,
    /// The attestation object.
    pub attestation_object: CeremonyPart,
    /// The authenticator data, which the attestation object also holds.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "wire::present"
    )]
    #[schemars(with = "CeremonyPart")]
    pub authenticator_data: Option<CeremonyPart>,
    /// The transports the authenticator reported.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "wire::present"
    )]
    #[schemars(with = "Transports")]
    pub transports: Option<Transports>,
    /// The key's COSE algorithm as the client read it.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "wire::present"
    )]
    #[schemars(with = "i64")]
    pub public_key_algorithm: Option<i64>,
    /// The key as the client exported it.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "wire::present"
    )]
    #[schemars(with = "CeremonyPart")]
    pub public_key: Option<CeremonyPart>,
}

/// A credential `create()` made, in `WebAuthn`'s JSON form.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct RegistrationResponse {
    /// The credential id.
    pub id: PasskeyId,
    /// The credential id again.
    pub raw_id: PasskeyId,
    /// The authenticator's answer.
    pub response: AttestationResponse,
    /// Where the authenticator sits.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "wire::present"
    )]
    #[schemars(with = "AuthenticatorAttachment")]
    pub authenticator_attachment: Option<AuthenticatorAttachment>,
    /// The client's extension outputs, whatever extensions it ran.
    pub client_extension_results: JsonRecord,
    /// The credential type.
    #[serde(rename = "type")]
    pub credential_type: PublicKeyCredentialType,
}

/// A registration verify: the transaction and the credential.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct WebAuthnRegistrationVerifyRequest {
    /// The transaction the options named.
    pub transaction_id: WebAuthnTransactionId,
    /// The credential.
    pub response: RegistrationResponse,
}

/// The passkey registered: what the device writes into its `account.passkey.added` statement.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct WebAuthnRegistrationVerifyResponse {
    /// The credential id.
    pub passkey_id: PasskeyId,
    /// The COSE key and its algorithm.
    pub public_key: PasskeyPublicKey,
    /// The authenticator's AAGUID.
    pub aaguid: Aaguid,
    /// The provider the community AAGUID list names; absent for an all-zero AAGUID, one the list
    /// does not hold, or a list that could not be read.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "wire::present"
    )]
    #[schemars(with = "PlatformDescription")]
    pub provider_name: Option<PlatformDescription>,
}

/// An authenticator's answer to `get()`, in `WebAuthn`'s JSON form.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct AssertionResponse {
    /// The client data.
    #[serde(rename = "clientDataJSON")]
    pub client_data_json: CeremonyPart,
    /// The authenticator data.
    pub authenticator_data: CeremonyPart,
    /// The signature.
    pub signature: CeremonyPart,
    /// The user handle the passkey holds.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "wire::present"
    )]
    #[schemars(with = "UserHandle")]
    pub user_handle: Option<UserHandle>,
    /// An attestation object, which an authenticator may add.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "wire::present"
    )]
    #[schemars(with = "CeremonyPart")]
    pub attestation_object: Option<CeremonyPart>,
}

/// An assertion `get()` made, in `WebAuthn`'s JSON form.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct AuthenticationResponse {
    /// The credential id.
    pub id: PasskeyId,
    /// The credential id again.
    pub raw_id: PasskeyId,
    /// The authenticator's answer.
    pub response: AssertionResponse,
    /// Where the authenticator sits.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "wire::present"
    )]
    #[schemars(with = "AuthenticatorAttachment")]
    pub authenticator_attachment: Option<AuthenticatorAttachment>,
    /// The client's extension outputs, whatever extensions it ran.
    pub client_extension_results: JsonRecord,
    /// The credential type.
    #[serde(rename = "type")]
    pub credential_type: PublicKeyCredentialType,
}

/// A sign-in verify: the transaction and the assertion, sent with a `DPoP` proof (RFC 9449 §5)
/// under the key the token pair is bound to.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct WebAuthnAuthenticationVerifyRequest {
    /// The transaction the options named.
    pub transaction_id: WebAuthnTransactionId,
    /// The assertion.
    pub response: AuthenticationResponse,
}

/// A verified sign-in: the account and a token pair bound to the proof's key.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct WebAuthnAuthenticationVerifyResponse {
    /// The account signed in to.
    pub user_id: UserId,
    /// The access token, good for fifteen minutes.
    pub access_token: AccessToken,
    /// The refresh token, good until sign-out or revocation.
    pub refresh_token: RefreshToken,
}

/// The sign-in page's approval: the pushed request and a passkey's assertion under the
/// transaction its options named. It issues no token; the reply sends the browser on with a code.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct SignInPageApprovalRequest {
    /// The pushed request.
    pub request_uri: OAuthRequestUri,
    /// The transaction the options named.
    pub transaction_id: WebAuthnTransactionId,
    /// The assertion.
    pub response: AuthenticationResponse,
}

/// The sign-in page's account creation: the new passkey's registration and its assertion over the
/// sign-in's PKCE challenge, each under its own transaction, and the browser it was made in.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct SignInPageAccountCreationRequest {
    /// The pushed request.
    pub request_uri: OAuthRequestUri,
    /// The transaction the registration options named.
    pub registration_transaction_id: WebAuthnTransactionId,
    /// The new passkey.
    pub attestation: RegistrationResponse,
    /// The transaction the first passkey's options named.
    pub authentication_transaction_id: WebAuthnTransactionId,
    /// The new passkey's assertion.
    pub assertion: AuthenticationResponse,
    /// The browser the passkey was made in.
    pub browser: PlatformDescription,
}

/// Where the sign-in page sends the browser once the request is approved: the pushed request's
/// redirect address with `code`, `state` and `iss`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct SignInPageRedirect {
    /// The address.
    pub redirect_to: WebAddress,
}

methods! {
    /// The passkey ceremonies the control plane serves, each one POST at `/<method>`.
    pub const WEBAUTHN_CEREMONY_METHOD_DESCRIPTORS = [
        /// Issues registration options for a passkey added to the signed-in account, or, with no
        /// sign-in, for account creation on the sign-in page.
        WebAuthnRegistrationOptionsIssue = mutation "webauthn.registrationOptions.issue" {
            mutating: true,
            params: WebAuthnRegistrationOptionsIssueRequest,
            result: WebAuthnRegistrationOptionsIssueResponse,
            refusals: [
                AuthTokenExpired,
                AuthTokenInvalid,
                AuthDpopMismatch,
                AccountSignInRequestExpired,
            ],
        },
        /// Verifies a new passkey and adds it to the signed-in account.
        WebAuthnRegistrationVerify = mutation "webauthn.registration.verify" {
            mutating: true,
            params: WebAuthnRegistrationVerifyRequest,
            result: WebAuthnRegistrationVerifyResponse,
            refusals: [
                AuthTokenExpired,
                AuthTokenInvalid,
                AuthDpopMismatch,
                AccountPasskeyChallengeInvalid,
                AccountPasskeyVerificationFailed,
            ],
        },
        /// Issues sign-in options; needs no sign-in.
        WebAuthnAuthenticationOptionsIssue = mutation "webauthn.authenticationOptions.issue" {
            mutating: true,
            params: WebAuthnAuthenticationOptionsIssueRequest,
            result: WebAuthnAuthenticationOptionsIssueResponse,
            refusals: [AccountSignInRequestExpired, DeviceStatementRefused],
        },
        /// Verifies a sign-in and issues a token pair bound to the proof's key.
        WebAuthnAuthenticationVerify = mutation "webauthn.authentication.verify" {
            mutating: true,
            params: WebAuthnAuthenticationVerifyRequest,
            result: WebAuthnAuthenticationVerifyResponse,
            refusals: [
                AuthDpopMismatch,
                AccountPasskeyChallengeInvalid,
                AccountPasskeyVerificationFailed,
            ],
        },
    ];
}

/// The TypeScript module of the passkey ceremonies.
pub(crate) const TYPESCRIPT_MODULE: TypeScriptModule = TypeScriptModule {
    path: "webauthn/ceremony",
    doc: "The passkey ceremonies the control plane runs as relying party: issuing registration and \
          sign-in options, and verifying what the authenticator answered.\n\nEach issue leg \
          records a single-use challenge and hands back the transaction id its verify leg quotes; \
          a sign-in's verify reply carries a freshly issued token pair bound to the caller's DPoP \
          key.",
    definitions: &[
        Definition::read::<WebAuthnTransactionId>(),
        Definition::read::<Aaguid>(),
        Definition::read::<AccessToken>(),
        Definition::read::<RefreshToken>(),
        Definition::read::<AuthenticatorAttachment>(),
        Definition::read::<PublicKeyCredentialHint>(),
        Definition::read::<RelyingPartyEntity>(),
        Definition::read::<UserEntity>(),
        Definition::read::<CredentialParameter>(),
        Definition::read::<CredentialDescriptor>(),
        Definition::read::<AuthenticatorSelection>(),
        Definition::read::<RegistrationExtensions>(),
        Definition::read::<RegistrationOptions>(),
        Definition::read::<AuthenticationOptions>(),
        Definition::read::<WebAuthnAccountCreationOptionsIssueRequest>(),
        Definition::read::<WebAuthnPasskeyAdditionOptionsIssueRequest>(),
        Definition::read::<WebAuthnRegistrationOptionsIssueRequest>(),
        Definition::read::<WebAuthnRegistrationOptionsIssueResponse>().checked(),
        Definition::read::<PasskeyDeviceLink>(),
        Definition::read::<WebAuthnDeviceLinkOptionsIssueRequest>(),
        Definition::read::<WebAuthnStatementOptionsIssueRequest>(),
        Definition::read::<WebAuthnFirstPasskeyOptionsIssueRequest>(),
        Definition::read::<WebAuthnRequestOptionsIssueRequest>(),
        Definition::read::<WebAuthnAuthenticationOptionsIssueRequest>(),
        Definition::read::<WebAuthnAuthenticationOptionsIssueResponse>().checked(),
        Definition::read::<AttestationResponse>(),
        Definition::read::<RegistrationResponse>().checked(),
        Definition::read::<WebAuthnRegistrationVerifyRequest>(),
        Definition::read::<WebAuthnRegistrationVerifyResponse>().checked(),
        Definition::read::<AssertionResponse>(),
        Definition::read::<AuthenticationResponse>().checked(),
        Definition::read::<WebAuthnAuthenticationVerifyRequest>(),
        Definition::read::<WebAuthnAuthenticationVerifyResponse>().checked(),
        Definition::read::<SignInPageApprovalRequest>(),
        Definition::read::<SignInPageAccountCreationRequest>(),
        Definition::read::<SignInPageRedirect>(),
    ],
    constants: TS_CONSTANTS,
    method_tables: &[&WEBAUTHN_CEREMONY_METHOD_DESCRIPTORS],
};

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{WebAuthnAuthenticationOptionsIssueRequest, WebAuthnAuthenticationVerifyRequest};
    use crate::wire::attachment::parse_received;

    /// A browser's `toJSON()` assertion, with an extension output and the optional members a
    /// platform adds, reads; an unknown member beside them is refused.
    #[test]
    fn a_browser_assertion_reads_and_an_unknown_member_is_refused() {
        let mut request = json!({
            "transactionId": "0190f1c4-7e3a-7b1c-9d2e-3f4a5b6c7d8e",
            "response": {
                "id": "AQID",
                "rawId": "AQID",
                "type": "public-key",
                "authenticatorAttachment": "platform",
                "clientExtensionResults": { "credProps": { "rk": true } },
                "response": {
                    "clientDataJSON": "eyJ9",
                    "authenticatorData": "AAAA",
                    "signature": "AAAA",
                    "userHandle": "dXNlcg",
                },
            },
        });
        let bytes = serde_json::to_vec(&request).unwrap();
        assert!(parse_received::<WebAuthnAuthenticationVerifyRequest>(&bytes, Vec::new()).is_ok());

        request["response"]["response"]["extra"] = json!(1);
        let bytes = serde_json::to_vec(&request).unwrap();
        assert!(parse_received::<WebAuthnAuthenticationVerifyRequest>(&bytes, Vec::new()).is_err());
    }

    /// Each sign-in options arm reads as itself and never as another: the sign-in page's
    /// `{requestUri}` is no first passkey and no statement, `{}` is the statement arm's, and a
    /// passkey named without the pushed request reads as no arm.
    #[test]
    fn each_sign_in_options_arm_reads_as_itself() {
        let request_uri = format!("urn:ietf:params:oauth:request_uri:{}", "a".repeat(43));
        let read = |request: serde_json::Value| {
            let bytes = serde_json::to_vec(&request).unwrap();
            parse_received::<WebAuthnAuthenticationOptionsIssueRequest>(&bytes, Vec::new())
        };

        assert!(matches!(
            read(json!({ "requestUri": request_uri, "credentialId": "AQID" })),
            Ok(WebAuthnAuthenticationOptionsIssueRequest::FirstPasskey(_))
        ));
        assert!(matches!(
            read(json!({ "requestUri": request_uri })),
            Ok(WebAuthnAuthenticationOptionsIssueRequest::Request(_))
        ));
        assert!(matches!(
            read(json!({})),
            Ok(WebAuthnAuthenticationOptionsIssueRequest::Statement(_))
        ));
        let mixed = json!({ "requestUri": request_uri, "statementHash": "a".repeat(64) });
        assert!(read(mixed).is_err());
        assert!(read(json!({ "credentialId": "AQID" })).is_err());
    }
}
