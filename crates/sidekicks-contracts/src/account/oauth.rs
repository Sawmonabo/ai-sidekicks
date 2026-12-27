//! The control plane's `/oauth/*` routes as the service and the relay both read them: the pushed
//! authorization request (RFC 9126 §2.2), the code and refresh grants and their token replies
//! (RFC 6749 §4.1.3, §5.1, §6), the revoke (RFC 7009 §2.1) and the error reply (RFC 6749 §5.2).
//! These are the one exception to the contracts' `camelCase` members and refused unknown members:
//! the members keep the RFCs' own `snake_case`, and a member a type does not name is ignored, as
//! RFC 6749 §3.1 and §3.2 have an endpoint ignore an unrecognized parameter. A contract type nested
//! in a member, such as the machine-added statement, keeps its own `camelCase`. Every member a page
//! shows is read through its contract type, so each carries its cap.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::account::sign_in::AccountSignInSource;
use crate::machine::id::MachineId;
use crate::release_manifest::ReleaseVersion;
use crate::session::id::UserId;
use crate::trust_statement::{
    ChallengeNonce, MachineAddedStatement, PasskeyId, PasskeyPublicKey, PlatformDescription,
    TrustName, TrustStatementHash,
};
use crate::typescript::{Definition, TypeScriptModule, ts_constants};
use crate::web_address::WebAddress;
use crate::webauthn::ceremony::{Aaguid, AccessToken, AssertionResponse, RefreshToken};
use crate::wire::base64::{Base64Array, Base64Bytes, Base64UrlText};
use crate::wire::literal;
use crate::wire::text::{FreeFormText, pattern_text};

ts_constants! {
    /// The one client id the service sends and the control plane accepts.
    pub const OAUTH_CLIENT_ID: &str = "sidekicks";
    /// The longest token the revoke reads, in code points; either token is far shorter.
    pub const OAUTH_REVOKED_TOKEN_MAX_LEN: usize = 4096;
}

/// A PKCE challenge, a `state`, a code or a `DPoP` key thumbprint: 32 bytes in unpadded base64url.
pub type OAuth32ByteValue = Base64UrlText<43, 43>;

/// A PKCE verifier: 43 to 128 unreserved characters, which the service writes in base64url.
pub type OAuthCodeVerifier = Base64UrlText<43, 128>;

/// One earlier proposal's raw Ed25519 and X25519 public keys, in that order.
pub const RECOVERY_PAIR_BYTES: usize = 32 + 32;

/// Axum's 2 MiB form limit, reserving 8 KiB for the ordinary fields (including
/// 448 name, platform and version characters at up to 12 escaped bytes each).
/// Each three raw bytes can cost four base64 characters of three escaped bytes.
pub const MAX_EARLIER_PROPOSALS: usize = (2 * 1024 * 1024 - 8192) / 12 * 3 / RECOVERY_PAIR_BYTES;

/// Previously staged public pairs in one flat form field. The credential store
/// retains the matching private halves until verified resolution.
pub type OAuthEarlierProposals = Base64Bytes<{ MAX_EARLIER_PROPOSALS * RECOVERY_PAIR_BYTES }>;

pattern_text! {
    /// A pushed authorization request's single-use handle: the RFC 9126 `urn` prefix and 32 random
    /// bytes in unpadded base64url.
    pub struct OAuthRequestUri("^urn:ietf:params:oauth:request_uri:[A-Za-z0-9_-]{43}$");

    /// The token a revoke names: a refresh or an access token, or any other printable text, which
    /// the revoke answers alike (RFC 7009 §2.2).
    pub struct OAuthRevokedToken("^[!-~]+$", max = OAUTH_REVOKED_TOKEN_MAX_LEN) redacted;
}

literal! {
    /// The one response type the service asks for.
    pub enum OAuthResponseTypeCode = "code";

    /// The one PKCE method the service uses.
    pub enum OAuthCodeChallengeMethodS256 = "S256";

    /// The code grant's type.
    pub enum OAuthAuthorizationCodeGrant = "authorization_code";

    /// The refresh grant's type.
    pub enum OAuthRefreshTokenGrant = "refresh_token";

    /// The one token type the control plane issues: bound to a `DPoP` key.
    pub enum OAuthTokenTypeDpop = "DPoP";

}

/// The kind of token a revoke names, as RFC 7009 §2.1 lists them.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum OAuthTokenTypeHint {
    /// An access token.
    AccessToken,
    /// A refresh token.
    RefreshToken,
}

literal! {
    /// [`OAUTH_CLIENT_ID`] as a member's one value.
    pub enum OAuthClientId = const OAUTH_CLIENT_ID;
}

/// The pushed authorization request's form, posted to `/oauth/par` under a token-request `DPoP`
/// proof, carrying the machine's own fields so the sign-in page can name it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[garde(allow_unvalidated)]
pub struct OAuthPushedAuthorizationRequest {
    /// The client where the person can paste the code.
    pub started_from: AccountSignInSource,
    /// `sidekicks`.
    pub client_id: OAuthClientId,
    /// `code`.
    pub response_type: OAuthResponseTypeCode,
    /// Where the page returns: the loopback listener's `/callback`, or the relay's
    /// `/signed-in/code`.
    pub redirect_uri: WebAddress,
    /// The PKCE challenge.
    pub code_challenge: OAuth32ByteValue,
    /// `S256`.
    pub code_challenge_method: OAuthCodeChallengeMethodS256,
    /// The value the return carries back.
    pub state: OAuth32ByteValue,
    /// The thumbprint of the key the proof is signed with (RFC 9449 §10.1); absent where the proof
    /// alone names it.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "OAuth32ByteValue")]
    pub dpop_jkt: Option<OAuth32ByteValue>,
    /// Recover only an already confirmed link that followed this exact removed enrollment.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "TrustStatementHash")]
    pub previous_enrollment: Option<TrustStatementHash>,
    /// Earlier candidates for a lost claim. Without a previous hash the first
    /// pair identifies the original peer enrollment and cannot take the grant.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "OAuthEarlierProposals")]
    pub earlier_proposals: Option<OAuthEarlierProposals>,
    /// The machine signing in.
    pub machine_id: MachineId,
    /// The machine's Ed25519 identity key, standard base64.
    pub identity_key: Base64Array<32>,
    /// The machine's X25519 channel key, standard base64.
    pub channel_key: Base64Array<32>,
    /// The machine's one name.
    pub machine_name: TrustName,
    /// The machine's platform.
    pub platform: PlatformDescription,
    /// The service's version.
    pub service_version: ReleaseVersion,
}

/// The pushed request's 201 reply: its handle and how many seconds it lives.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[garde(allow_unvalidated)]
pub struct OAuthPushedAuthorizationResponse {
    /// The handle the browser's address names.
    pub request_uri: OAuthRequestUri,
    /// Seconds until the request expires.
    pub expires_in: u32,
}

/// The code grant's form, posted to `/oauth/token` under a token-request `DPoP` proof by the key
/// that signed the pushed request.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[garde(allow_unvalidated)]
pub struct OAuthAuthorizationCodeRequest {
    /// `authorization_code`.
    pub grant_type: OAuthAuthorizationCodeGrant,
    /// The code the return carried.
    pub code: OAuth32ByteValue,
    /// The pushed request's own redirect address, whichever end brought the code.
    pub redirect_uri: WebAddress,
    /// `sidekicks`.
    pub client_id: OAuthClientId,
    /// The PKCE verifier only the service holds.
    pub code_verifier: OAuthCodeVerifier,
}

/// A new account's first passkey, which the service verifies before it records the passkey's
/// statement after the `machine.added` that opens the chain.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[garde(allow_unvalidated)]
pub struct OAuthFirstPasskey {
    /// The passkey's credential id.
    pub passkey_id: PasskeyId,
    /// The COSE key and its algorithm.
    pub public_key: PasskeyPublicKey,
    /// The authenticator's AAGUID.
    pub aaguid: Aaguid,
    /// The provider the community AAGUID list names; absent where it names none.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "PlatformDescription")]
    pub provider_name: Option<PlatformDescription>,
    /// The browser the passkey was made in.
    pub browser: PlatformDescription,
    /// The passkey's assertion over SHA-256(nonce ‖ SHA-256(PKCE verifier)).
    pub assertion: AssertionResponse,
    /// The nonce the assertion's challenge was made from.
    pub challenge_nonce: ChallengeNonce,
}

/// The code grant's token reply (RFC 6749 §5.1), with the account it signed in to and, for a new
/// account or a machine new to it, what opens or extends the chain.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[garde(allow_unvalidated)]
pub struct OAuthAuthorizationCodeResponse {
    /// The access token.
    pub access_token: AccessToken,
    /// `DPoP`.
    pub token_type: OAuthTokenTypeDpop,
    /// Seconds the access token lives.
    pub expires_in: u32,
    /// The refresh token, bound to the proof's key.
    pub refresh_token: RefreshToken,
    /// The account signed in to.
    pub sidekicks_user_id: UserId,
    /// The account's display name.
    pub sidekicks_display_name: FreeFormText<{ usize::MAX }>,
    /// The first passkey proof while the chain has yet to open.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "OAuthFirstPasskey")]
    pub sidekicks_first_passkey: Option<OAuthFirstPasskey>,
    /// A joining machine or a replacement key, approved by a passkey.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "MachineAddedStatement")]
    #[garde(dive)]
    pub sidekicks_machine_added: Option<MachineAddedStatement>,
}

/// The refresh grant's form, posted to `/oauth/token` under a token-request `DPoP` proof by the
/// key the refresh token is bound to.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[garde(allow_unvalidated)]
pub struct OAuthRefreshTokenRequest {
    /// `refresh_token`.
    pub grant_type: OAuthRefreshTokenGrant,
    /// The refresh token traded.
    pub refresh_token: RefreshToken,
    /// `sidekicks`.
    pub client_id: OAuthClientId,
}

/// The refresh grant's token reply: a new pair of the same family.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[garde(allow_unvalidated)]
pub struct OAuthRefreshTokenResponse {
    /// The access token.
    pub access_token: AccessToken,
    /// `DPoP`.
    pub token_type: OAuthTokenTypeDpop,
    /// Seconds the access token lives.
    pub expires_in: u32,
    /// The new refresh token.
    pub refresh_token: RefreshToken,
}

/// The revoke's form, posted to `/oauth/revoke`: a refresh token revokes its family, an access
/// token itself.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[garde(allow_unvalidated)]
pub struct OAuthRevokeRequest {
    /// The token revoked.
    pub token: OAuthRevokedToken,
    /// Which kind the token is; optional, as RFC 7009 §2.1 has it.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "OAuthTokenTypeHint")]
    pub token_type_hint: Option<OAuthTokenTypeHint>,
    /// `sidekicks`.
    pub client_id: OAuthClientId,
}

/// The error codes the `/oauth/*` routes answer, the RFCs' own.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum OAuthErrorCode {
    /// A member is missing, repeated or malformed (RFC 6749 §5.2).
    InvalidRequest,
    /// The client id is not `sidekicks` (RFC 6749 §5.2).
    InvalidClient,
    /// The code or refresh token is not good, or the machine's key changed (RFC 6749 §5.2).
    InvalidGrant,
    /// The grant type is neither grant (RFC 6749 §5.2).
    UnsupportedGrantType,
    /// The pushed request is unknown, expired or spent (RFC 9126 §2.2).
    InvalidRequestUri,
    /// The `DPoP` proof is refused (RFC 9449 §5).
    InvalidDpopProof,
}

/// Why a route answered its error, as `error_description` names it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum OAuthErrorDescription {
    /// The person declined on the sign-in page.
    Declined,
    /// The account holds another key for this machine.
    MachineKeyChanged,
    /// The proof's time is outside the accepted window.
    ClockSkewed,
    /// A spent refresh token was presented again, so its family is revoked.
    ReusedSignIn,
    /// The machine was removed from the account.
    MachineRemoved,
    /// A signed revocation ended this linked device's sign-in.
    DeviceRevoked,
    /// The account was deleted.
    AccountDeleted,
    /// The family went unused for 90 days, so it is revoked.
    UnusedSignIn,
}

/// The error reply (RFC 6749 §5.2).
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate,
)]
#[garde(allow_unvalidated)]
pub struct OAuthErrorResponse {
    /// The error.
    pub error: OAuthErrorCode,
    /// Why; absent where the error says it all.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "OAuthErrorDescription")]
    pub error_description: Option<OAuthErrorDescription>,
}

/// The TypeScript module of the `/oauth/*` routes' shapes.
pub(crate) const TYPESCRIPT_MODULE: TypeScriptModule = TypeScriptModule {
    path: "account/oauth",
    doc: "The control plane's `/oauth/*` routes: the pushed authorization request, the code and \
          refresh grants and their token replies, the revoke and the error reply, in the RFCs' \
          own snake_case, with an unknown member ignored.",
    definitions: &[
        Definition::read::<OAuthRequestUri>(),
        Definition::read::<OAuthRevokedToken>(),
        Definition::read::<OAuthTokenTypeHint>(),
        Definition::read::<OAuthPushedAuthorizationRequest>(),
        Definition::read::<OAuthPushedAuthorizationResponse>(),
        Definition::read::<OAuthAuthorizationCodeRequest>(),
        Definition::read::<OAuthFirstPasskey>(),
        Definition::read::<OAuthAuthorizationCodeResponse>(),
        Definition::read::<OAuthRefreshTokenRequest>(),
        Definition::read::<OAuthRefreshTokenResponse>().checked(),
        Definition::read::<OAuthRevokeRequest>(),
        Definition::read::<OAuthErrorCode>(),
        Definition::read::<OAuthErrorDescription>(),
        Definition::read::<OAuthErrorResponse>().checked(),
    ],
    constants: TS_CONSTANTS,
    method_tables: &[],
};

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{OAuthErrorCode, OAuthErrorDescription, OAuthErrorResponse};

    /// An error reply with a member no type names still reads, as RFC 6749 §3.1 has a reader
    /// ignore an unrecognized one, and keeps the members it names.
    #[test]
    fn an_unknown_member_is_ignored() {
        let reply = json!({
            "error": "invalid_grant",
            "error_description": "unusedSignIn",
            "error_uri": "https://example.com/errors",
        });

        let read: OAuthErrorResponse = serde_json::from_value(reply).unwrap();

        assert_eq!(read.error, OAuthErrorCode::InvalidGrant);
        assert_eq!(
            read.error_description,
            Some(OAuthErrorDescription::UnusedSignIn)
        );
    }
}
