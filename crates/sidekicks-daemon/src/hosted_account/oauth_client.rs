//! Bounded OAuth calls to one issuer. Only an explicit clock refusal permits a second proof.

use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use garde::Validate;
use jiff::Timestamp;
use jiff::fmt::rfc2822::DateTimeParser;
use reqwest::header::{DATE, HeaderMap};
use reqwest::{StatusCode, Url};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use sidekicks_contracts::account::oauth::{
    OAUTH_CLIENT_ID, OAuthAuthorizationCodeRequest, OAuthAuthorizationCodeResponse, OAuthClientId,
    OAuthErrorCode, OAuthErrorDescription, OAuthErrorResponse, OAuthPushedAuthorizationRequest,
    OAuthPushedAuthorizationResponse, OAuthRefreshTokenRequest, OAuthRefreshTokenResponse,
    OAuthRevokeRequest, OAuthRevokedToken, OAuthTokenTypeHint,
};
use sidekicks_contracts::account::sign_in::{
    ACCOUNT_MACHINE_KEY_CHANGED, ACCOUNT_RELAY_UNREACHABLE, AccountSignInFailureReason,
};
use sidekicks_contracts::device::DEVICE_LINK_EXPIRED;
use sidekicks_contracts::jsonrpc::refusal::{RefusalCode, category::RefusalCategory};
use sidekicks_contracts::method::Method;
use sidekicks_contracts::relay::{RelayConnectionFailedDetails, RelayConnectionFailureReason};
use sidekicks_contracts::webauthn::ceremony::RefreshToken;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_mcp::oauth::dpop_proof::{AuthorizationServerResponse, DpopKey, DpopSendError};
use sidekicks_mcp::oauth::pushed_authorization::{
    DpopSigning, post_form, pushed_authorization_url,
};
use sidekicks_platforms::WallClock;
use sidekicks_std::mutex_lock::lock;
use sidekicks_std::outbound_http::KeptOutboundClient;
use url::form_urlencoded;

use super::relay_tls::RelayTls;

/// The longest one call waits for its whole reply, including clock correction.
pub(super) const CALL_TIMEOUT: Duration = Duration::from_secs(10);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
const TOKEN_PATH: &str = "/oauth/token";

/// A connection pool and clock offset specific to one issuer.
pub(super) struct RelayOAuthClient {
    pub(super) relay: Url,
    pub(super) tls: Arc<RelayTls>,
    pub(super) pool: KeptOutboundClient,
    clock: Arc<dyn WallClock>,
    clock_offset_seconds: Mutex<i64>,
}

/// A refusal or a failed transport. No error carries the response body.
#[derive(Debug, thiserror::Error)]
pub(super) enum RelayOAuthError {
    #[error("the relay could not be reached")]
    ConnectionFailed(RelayConnectionFailedDetails),
    #[error("the relay is limiting this machine's calls")]
    RateLimited,
    #[error("the relay refused a signed operation")]
    Procedure(RefusalCode),
    #[error("the relay refused the call")]
    Refused {
        error: OAuthErrorCode,
        description: Option<OAuthErrorDescription>,
    },
    #[error("the relay answered an unexpected status {0}")]
    UnexpectedStatus(StatusCode),
    #[error("the relay's reply is not the route's reply")]
    MalformedReply,
    #[error("the request to the relay could not be made")]
    Request(#[source] DpopSendError),
    #[error("a signed call could not be authorized")]
    Credential(#[source] Box<dyn std::error::Error + Send + Sync>),
    #[error("the outbound client could not be built")]
    Client(#[from] reqwest::Error),
    #[error("the relay certificate could not be checked")]
    Tls(#[from] rustls::Error),
}

impl RelayOAuthClient {
    /// Prepares a client without opening a connection.
    pub(super) fn new(relay: Url, clock: Arc<dyn WallClock>, tls: Arc<RelayTls>) -> Self {
        Self {
            relay,
            tls,
            pool: KeptOutboundClient::new(1).single_attempt(CONNECT_TIMEOUT),
            clock,
            clock_offset_seconds: Mutex::new(0),
        }
    }

    /// Pushes all parameters directly. Only the returned handle and client id go to the browser.
    pub(super) async fn push(
        &self,
        key: &DpopKey,
        form: &OAuthPushedAuthorizationRequest,
    ) -> Result<(Url, u32), RelayOAuthError> {
        let response = self.post(Some(key), "/oauth/par", form).await?;
        let reply: OAuthPushedAuthorizationResponse = read_reply(&response, StatusCode::CREATED)?;
        let url = pushed_authorization_url(
            self.endpoint("/oauth/authorize"),
            OAUTH_CLIENT_ID,
            reply.request_uri.as_str(),
        );
        Ok((url, reply.expires_in))
    }

    /// Redeems a single-use code. A missed reply must never trigger another code grant.
    pub(super) async fn trade_code(
        &self,
        key: &DpopKey,
        form: &OAuthAuthorizationCodeRequest,
    ) -> Result<OAuthAuthorizationCodeResponse, RelayOAuthError> {
        let response = self.post(Some(key), TOKEN_PATH, form).await?;
        read_reply(&response, StatusCode::OK)
    }

    /// Trades a refresh token for the next pair in its family.
    pub(super) async fn refresh(
        &self,
        key: &DpopKey,
        form: &OAuthRefreshTokenRequest,
    ) -> Result<OAuthRefreshTokenResponse, RelayOAuthError> {
        let response = self.post(Some(key), TOKEN_PATH, form).await?;
        read_reply(&response, StatusCode::OK)
    }

    /// Revocation requires only the token. The signing key is already gone at sign-out.
    pub(super) async fn revoke(&self, token: &RefreshToken) -> Result<(), RelayOAuthError> {
        let form = OAuthRevokeRequest {
            token: OAuthRevokedToken::new(token.as_str().to_owned())
                .ok_or(RelayOAuthError::MalformedReply)?,
            token_type_hint: Some(OAuthTokenTypeHint::RefreshToken),
            client_id: OAuthClientId::Value,
        };
        let response = self.post(None, "/oauth/revoke", &form).await?;
        if response.status == StatusCode::OK {
            return Ok(());
        }
        Err(read_refusal(&response))
    }

    /// The issuer's client, with redirects and automatic retries disabled.
    pub(super) fn http(&self) -> Result<reqwest::Client, RelayOAuthError> {
        if self.tls.refused() {
            return Err(connection_failed(RelayConnectionFailureReason::Unreachable));
        }
        self.pool.client_with(|builder| {
            // Preserve reqwest's HTTPS negotiation. The WebSocket upgrade uses HTTP/1.1.
            let mut tls = self.tls.config(&self.relay)?;
            tls.alpn_protocols = vec!["h2".into(), "http/1.1".into()];
            Ok(builder.tls_backend_preconfigured(tls))
        })
    }

    /// An absolute request target under this issuer.
    pub(super) fn endpoint(&self, path: &str) -> Url {
        let mut url = self.relay.clone();
        url.set_path(path);
        url
    }

    async fn post(
        &self,
        key: Option<&DpopKey>,
        path: &str,
        form: &impl Serialize,
    ) -> Result<AuthorizationServerResponse, RelayOAuthError> {
        let http = self.http()?;
        let endpoint = self.endpoint(path);
        let body = form_body(form);
        let deadline = tokio::time::Instant::now() + CALL_TIMEOUT;
        let mut retried = false;
        loop {
            let signing = key.map(|key| DpopSigning {
                key,
                nonce: None,
                issued_at: self.issued_at(),
            });
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                return Err(connection_failed(RelayConnectionFailureReason::TimedOut));
            }
            let response = post_form(
                &http,
                &endpoint,
                body.clone(),
                HeaderMap::new(),
                signing.as_ref(),
                remaining,
            )
            .await?;
            let learned = self.learn_relay_clock(&response.headers);
            if key.is_none() || retried || !learned || !is_clock_skewed(&response) {
                return Ok(response);
            }
            retried = true;
        }
    }

    /// The proof's time on this issuer's clock.
    pub(super) fn issued_at(&self) -> SystemTime {
        let now = self.clock.now();
        let offset = *lock(&self.clock_offset_seconds);
        let shift = Duration::from_secs(offset.unsigned_abs());
        if offset < 0 {
            now.checked_sub(shift)
        } else {
            now.checked_add(shift)
        }
        .unwrap_or(now)
    }

    /// A missing or invalid Date header leaves the offset alone.
    pub(super) fn learn_relay_clock(&self, headers: &HeaderMap) -> bool {
        let Some(relay_now) = headers
            .get(DATE)
            .and_then(|date| date.to_str().ok())
            .and_then(|date| DateTimeParser::new().parse_timestamp(date).ok())
        else {
            return false;
        };
        let Ok(local_now) = Timestamp::try_from(self.clock.now()) else {
            return false;
        };
        *lock(&self.clock_offset_seconds) = relay_now.as_second() - local_now.as_second();
        true
    }
}

impl RelayOAuthError {
    /// The public failures a local account request can report directly.
    pub(super) fn refusal(&self) -> Option<DomainError> {
        match self {
            Self::ConnectionFailed(details) => Some(
                DomainError::new(
                    ACCOUNT_RELAY_UNREACHABLE,
                    RefusalCode::RelayConnectionFailed,
                )
                .with_detail(details),
            ),
            Self::RateLimited => Some(DomainError::new(
                "The relay is limiting calls.",
                RefusalCode::RelayRateLimited,
            )),
            Self::Procedure(code) => Some(DomainError::new(procedure_message(*code)?, *code)),
            Self::Client(_)
            | Self::Tls(_)
            | Self::Refused { .. }
            | Self::UnexpectedStatus(_)
            | Self::Credential(_)
            | Self::MalformedReply
            | Self::Request(_) => None,
        }
    }

    /// The public reason never contains any text from an untrusted response.
    pub(super) fn reason(&self) -> AccountSignInFailureReason {
        match self {
            Self::ConnectionFailed(_) | Self::Client(_) | Self::Tls(_) => {
                AccountSignInFailureReason::RelayUnreachable
            }
            Self::Refused {
                error: OAuthErrorCode::InvalidGrant,
                description: Some(OAuthErrorDescription::MachineKeyChanged),
            } => AccountSignInFailureReason::MachineKeyChanged,
            Self::RateLimited
            | Self::Procedure(_)
            | Self::Refused { .. }
            | Self::UnexpectedStatus(_)
            | Self::Credential(_)
            | Self::MalformedReply
            | Self::Request(_) => AccountSignInFailureReason::Refused,
        }
    }
}

impl From<DpopSendError> for RelayOAuthError {
    fn from(error: DpopSendError) -> Self {
        match error {
            DpopSendError::Http(error) if error.is_connect() => {
                connection_failed(RelayConnectionFailureReason::Unreachable)
            }
            DpopSendError::Http(error) if error.is_timeout() => {
                connection_failed(RelayConnectionFailureReason::TimedOut)
            }
            DpopSendError::Http(error) if !error.is_builder() => {
                connection_failed(RelayConnectionFailureReason::Unreachable)
            }
            other @ (DpopSendError::Http(_)
            | DpopSendError::Proof(_)
            | DpopSendError::BodyTooLarge { .. }) => Self::Request(other),
        }
    }
}

fn connection_failed(reason: RelayConnectionFailureReason) -> RelayOAuthError {
    RelayOAuthError::ConnectionFailed(RelayConnectionFailedDetails { reason })
}

fn is_clock_skewed(response: &AuthorizationServerResponse) -> bool {
    response.status == StatusCode::BAD_REQUEST
        && matches!(
            read_refusal(response),
            RelayOAuthError::Refused {
                error: OAuthErrorCode::InvalidDpopProof,
                description: Some(OAuthErrorDescription::ClockSkewed),
            }
        )
}

#[derive(Deserialize)]
struct ProcedureRefusal {
    code: RefusalCode,
    category: RefusalCategory,
    #[serde(rename = "message")]
    _message: String,
}

// Only codes with local wording may leave the signed procedure reader.
// Never surface the relay's message, even when its code is recognized.
fn procedure_message(code: RefusalCode) -> Option<&'static str> {
    const MESSAGES: &[(RefusalCode, &str)] = &[
        (
            RefusalCode::MachinePermissionDenied,
            "No access to this computer",
        ),
        (
            RefusalCode::MachineRemoteControlOnlyAtThisComputer,
            "Turn on Remote Control at that computer",
        ),
        (
            RefusalCode::MachineRemoteControlOff,
            "Remote Control is off",
        ),
        (RefusalCode::MachineKeyChanged, ACCOUNT_MACHINE_KEY_CHANGED),
        (
            RefusalCode::DeviceStatementNotFound,
            "That statement isn’t on this account",
        ),
        (
            RefusalCode::DevicePushRefused,
            "Couldn’t update this device’s push address",
        ),
        (
            RefusalCode::DeviceStatementRefused,
            "Couldn’t verify the change · Check the device list and try again",
        ),
        (RefusalCode::DeviceLinkExpired, DEVICE_LINK_EXPIRED),
    ];
    MESSAGES
        .iter()
        .find_map(|&(allowed, message)| (code == allowed).then_some(message))
}

/// A signed procedure can return only its own declared refusals, with matching
/// category and status. OAuth, rate limit and transport errors stay separate.
pub(super) fn read_procedure_reply<M: Method>(
    reply: &AuthorizationServerResponse,
) -> Result<M::Result, RelayOAuthError> {
    if reply.status != StatusCode::OK
        && let Ok(refusal) = serde_json::from_slice::<ProcedureRefusal>(&reply.body)
        && M::DESCRIPTOR.refusals.contains(&refusal.code)
        && refusal.code.category() == refusal.category
        && refusal.code.http_status() == Some(reply.status.as_u16())
        && procedure_message(refusal.code).is_some()
    {
        return Err(RelayOAuthError::Procedure(refusal.code));
    }
    read_reply(reply, StatusCode::OK)
}

/// Decodes a success inside the size bound. Serde's errors can quote credentials.
fn read_reply<T: DeserializeOwned + Validate<Context = ()>>(
    response: &AuthorizationServerResponse,
    expected: StatusCode,
) -> Result<T, RelayOAuthError> {
    if response.status != expected {
        return Err(read_refusal(response));
    }
    let Ok(reply) = serde_json::from_slice::<T>(&response.body) else {
        return Err(RelayOAuthError::MalformedReply);
    };
    if reply.validate().is_err() {
        return Err(RelayOAuthError::MalformedReply);
    }
    Ok(reply)
}

fn read_refusal(response: &AuthorizationServerResponse) -> RelayOAuthError {
    if response.status == StatusCode::TOO_MANY_REQUESTS {
        return RelayOAuthError::RateLimited;
    }
    if response.status == StatusCode::BAD_REQUEST
        && let Ok(reply) = serde_json::from_slice::<OAuthErrorResponse>(&response.body)
    {
        return RelayOAuthError::Refused {
            error: reply.error,
            description: reply.error_description,
        };
    }
    RelayOAuthError::UnexpectedStatus(response.status)
}

fn form_body(form: &impl Serialize) -> String {
    let fields = serde_json::to_value(form).expect("a contract form serializes to JSON");
    let mut body = form_urlencoded::Serializer::new(String::new());
    for (key, value) in fields.as_object().expect("an OAuth form is a record") {
        body.append_pair(key, value.as_str().expect("all OAuth form fields are text"));
    }
    body.finish()
}
