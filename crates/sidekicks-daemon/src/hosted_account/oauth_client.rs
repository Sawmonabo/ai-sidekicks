//! The service's OAuth client to a relay's `/oauth/*` routes: the code grant, the refresh grant
//! and the revoke, each one request under a `DPoP` proof with no nonce, each answer typed. Every
//! proof's `iat` follows the relay's clock, learned from each reply's `Date`; nothing retries a
//! call but once on a `clockSkewed` refusal, with the offset that refusal taught.

use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use jiff::Timestamp;
use jiff::fmt::rfc2822::DateTimeParser;
use reqwest::header::{CONTENT_TYPE, DATE, HeaderMap};
use reqwest::{Method, StatusCode, Url};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sidekicks_contracts::account::oauth::{
    OAuthAuthorizationCodeRequest, OAuthAuthorizationCodeResponse, OAuthErrorCode,
    OAuthErrorDescription, OAuthRefreshTokenRequest, OAuthRefreshTokenResponse, OAuthRevokeRequest,
};
use sidekicks_contracts::relay::{RelayConnectionFailedDetails, RelayConnectionFailureReason};
use sidekicks_mcp::oauth::dpop_proof::{
    AuthorizationServerResponse, DpopKey, DpopSendError, send_signed,
};
use sidekicks_platforms::WallClock;
use sidekicks_std::mutex_lock::lock;
use sidekicks_std::outbound_http::KeptOutboundClient;

/// The relay's route for both grants.
const TOKEN_PATH: &str = "/oauth/token";

/// The relay's route for the revoke.
const REVOKE_PATH: &str = "/oauth/revoke";

/// The longest one call waits for its whole reply.
const CALL_TIMEOUT: Duration = Duration::from_secs(10);

/// The idle connections kept to the relay between calls, each closed by reqwest's idle timeout.
const IDLE_CONNECTIONS_PER_RELAY: usize = 1;

/// The content type of every form the routes read.
const FORM_CONTENT_TYPE: &str = "application/x-www-form-urlencoded";

/// The calls the hosted sign-in makes to one relay, over a client kept between calls that follows
/// no redirect.
pub(crate) struct RelayOAuthClient {
    /// The relay's origin; each route's path replaces its path.
    relay: Url,
    /// The outbound client, built on the first call.
    http: KeptOutboundClient,
    /// The daemon's one wall clock.
    clock: Arc<dyn WallClock>,
    /// Seconds from the local clock to the relay's, as the last reply's `Date` read.
    clock_offset_seconds: Mutex<i64>,
}

/// Why a call to the relay brought no typed reply.
#[derive(Debug, thiserror::Error)]
pub(crate) enum RelayOAuthError {
    /// No connection was made, or a connection brought no reply in time.
    #[error("the relay could not be reached")]
    ConnectionFailed(RelayConnectionFailedDetails),
    /// The relay answered 429.
    #[error("the relay is limiting this machine's calls")]
    RateLimited,
    /// The relay answered an RFC 6749 §5.2 error; an unknown description reads as none, since an
    /// error's origin is not trusted.
    #[error("the relay refused the call")]
    Refused {
        /// The error code.
        error: OAuthErrorCode,
        /// Why, when the relay named a reason the contracts list.
        description: Option<OAuthErrorDescription>,
    },
    /// The relay answered a status the route does not answer, with no error body.
    #[error("the relay answered {status}, which the route does not answer")]
    UnexpectedStatus {
        /// The status answered.
        status: StatusCode,
    },
    /// A success reply's body is not the route's reply.
    #[error("the relay's reply is not the route's reply")]
    MalformedReply(#[source] serde_json::Error),
    /// The request could not be made: its proof, its client, or a body past the bound.
    #[error("the request to the relay could not be made")]
    Request(#[source] DpopSendError),
    /// The outbound client could not be built.
    #[error("the outbound client could not be built")]
    Client(#[source] reqwest::Error),
}

// An error reply read with its description as text, so an unknown one still reads.
#[derive(Deserialize)]
struct ErrorReply {
    error: OAuthErrorCode,
    #[serde(default)]
    error_description: Option<String>,
}

impl RelayOAuthClient {
    /// A client for the relay at `relay`, reading the time from `clock`, which makes no connection
    /// until its first call.
    pub(crate) fn new(relay: Url, clock: Arc<dyn WallClock>) -> Self {
        Self {
            relay,
            http: KeptOutboundClient::new(IDLE_CONNECTIONS_PER_RELAY),
            clock,
            clock_offset_seconds: Mutex::new(0),
        }
    }

    /// Trades the code the sign-in brought back for the account's tokens, under a proof signed by
    /// `key`, the key that signed the pushed request. Fails as [`RelayOAuthError`] says.
    pub(crate) async fn trade_code(
        &self,
        key: &DpopKey,
        form: &OAuthAuthorizationCodeRequest,
    ) -> Result<OAuthAuthorizationCodeResponse, RelayOAuthError> {
        let response = self.post(key, TOKEN_PATH, form).await?;
        read_reply(&response)
    }

    /// Trades a refresh token for a new pair of its family, under a proof signed by `key`, the key
    /// the token is bound to. Fails as [`RelayOAuthError`] says.
    pub(crate) async fn refresh(
        &self,
        key: &DpopKey,
        form: &OAuthRefreshTokenRequest,
    ) -> Result<OAuthRefreshTokenResponse, RelayOAuthError> {
        let response = self.post(key, TOKEN_PATH, form).await?;
        read_reply(&response)
    }

    /// Revokes a token: a refresh token's whole family, or an access token itself. Fails as
    /// [`RelayOAuthError`] says.
    pub(crate) async fn revoke(
        &self,
        key: &DpopKey,
        form: &OAuthRevokeRequest,
    ) -> Result<(), RelayOAuthError> {
        let response = self.post(key, REVOKE_PATH, form).await?;
        if response.status == StatusCode::OK {
            return Ok(());
        }
        Err(read_refusal(&response))
    }

    // One signed form post to the relay's `path`, within the call's time, sent once more when the
    // relay refuses the proof's time, with the offset that refusal's `Date` taught.
    async fn post(
        &self,
        key: &DpopKey,
        path: &str,
        form: &impl Serialize,
    ) -> Result<AuthorizationServerResponse, RelayOAuthError> {
        let http = self.http.client().map_err(RelayOAuthError::Client)?;
        let mut endpoint = self.relay.clone();
        endpoint.set_path(path);
        let body = form_body(form);
        let mut is_retried = false;
        loop {
            // The relay binds no proof to a nonce, so the slot stays empty.
            let nonce = Mutex::new(None);
            let response = send_signed(
                &http,
                key,
                &nonce,
                Method::POST,
                &endpoint,
                self.issued_at(),
                |request| {
                    request
                        .header(CONTENT_TYPE, FORM_CONTENT_TYPE)
                        .timeout(CALL_TIMEOUT)
                        .body(body.clone())
                },
            )
            .await
            .map_err(read_send_error)?;
            self.learn_relay_clock(&response.headers);
            if is_retried || !is_clock_skewed(&response) {
                return Ok(response);
            }
            is_retried = true;
        }
    }

    // The local clock moved by the offset to the relay's.
    fn issued_at(&self) -> SystemTime {
        let now = self.clock.now();
        let offset = *lock(&self.clock_offset_seconds);
        let shift = Duration::from_secs(offset.unsigned_abs());
        if offset < 0 { now - shift } else { now + shift }
    }

    // The offset to the relay's clock from `headers`' `Date` (RFC 9110 §6.6.1); a reply with no
    // readable `Date` leaves the offset as it was.
    fn learn_relay_clock(&self, headers: &HeaderMap) {
        let Some(relay_now) = headers
            .get(DATE)
            .and_then(|date| date.to_str().ok())
            .and_then(|date| DateTimeParser::new().parse_timestamp(date).ok())
        else {
            return;
        };
        let Ok(local_now) = Timestamp::try_from(self.clock.now()) else {
            return;
        };
        *lock(&self.clock_offset_seconds) = relay_now.as_second() - local_now.as_second();
    }
}

// Whether `response` refuses the proof because its time is outside the relay's window.
fn is_clock_skewed(response: &AuthorizationServerResponse) -> bool {
    response.status != StatusCode::OK
        && matches!(
            read_refusal(response),
            RelayOAuthError::Refused {
                description: Some(OAuthErrorDescription::ClockSkewed),
                ..
            }
        )
}

// The route's reply on a 200, or the refusal any other answer is.
fn read_reply<T: DeserializeOwned>(
    response: &AuthorizationServerResponse,
) -> Result<T, RelayOAuthError> {
    if response.status != StatusCode::OK {
        return Err(read_refusal(response));
    }
    serde_json::from_slice(&response.body).map_err(RelayOAuthError::MalformedReply)
}

// A 429 as the rate limit, an RFC 6749 §5.2 body as its error, anything else as its status.
fn read_refusal(response: &AuthorizationServerResponse) -> RelayOAuthError {
    if response.status == StatusCode::TOO_MANY_REQUESTS {
        return RelayOAuthError::RateLimited;
    }
    match serde_json::from_slice::<ErrorReply>(&response.body) {
        Ok(reply) => RelayOAuthError::Refused {
            error: reply.error,
            description: reply
                .error_description
                .and_then(|description| serde_json::from_value(Value::String(description)).ok()),
        },
        Err(_) => RelayOAuthError::UnexpectedStatus {
            status: response.status,
        },
    }
}

// A failure with no connection as unreachable, a connection with no reply in time as timed out.
fn read_send_error(error: DpopSendError) -> RelayOAuthError {
    match error {
        DpopSendError::Http(http_error) if http_error.is_connect() => {
            connection_failed(RelayConnectionFailureReason::Unreachable)
        }
        DpopSendError::Http(http_error) if http_error.is_timeout() => {
            connection_failed(RelayConnectionFailureReason::TimedOut)
        }
        error @ (DpopSendError::Http(_)
        | DpopSendError::Proof(_)
        | DpopSendError::BodyTooLarge { .. }) => RelayOAuthError::Request(error),
    }
}

fn connection_failed(reason: RelayConnectionFailureReason) -> RelayOAuthError {
    RelayOAuthError::ConnectionFailed(RelayConnectionFailedDetails { reason })
}

// `form`'s members as an `application/x-www-form-urlencoded` body; an absent member is left out.
fn form_body(form: &impl Serialize) -> String {
    let fields = serde_json::to_value(form).expect("a contract form serializes to JSON");
    let mut address = Url::parse("http://form.invalid/").expect("a fixed address parses");
    if let Value::Object(fields) = fields {
        let mut pairs = address.query_pairs_mut();
        for (name, value) in &fields {
            let text = value
                .as_str()
                .map_or_else(|| value.to_string(), str::to_owned);
            pairs.append_pair(name, &text);
        }
    }
    address.query().unwrap_or_default().to_owned()
}
