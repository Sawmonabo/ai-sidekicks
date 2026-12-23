//! Public-client authorization code exchange and refresh against Microsoft's fixed endpoints.
//! Only the initial exchange needs an ID token. No token endpoint error text leaves this file.

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use futures::future::BoxFuture;
use oauth2::basic::{
    BasicErrorResponse, BasicRevocationErrorResponse, BasicTokenIntrospectionResponse,
    BasicTokenType,
};
use oauth2::{
    AccessToken, AsyncHttpClient, AuthUrl, AuthorizationCode, Client, ClientId, CsrfToken,
    EndpointNotSet, EndpointSet, ExtraTokenFields, HttpRequest, HttpResponse, PkceCodeChallenge,
    PkceCodeVerifier, RedirectUrl, RefreshToken, RequestTokenError, Scope, StandardRevocableToken,
    StandardTokenResponse, TokenResponse as _, TokenUrl,
};
use reqwest::Url;
use secrecy::zeroize::Zeroizing;
use serde::{Deserialize, Serialize};
use sidekicks_contracts::attention::AttentionMailSignInReason;
use sidekicks_mcp::oauth::MAX_RESPONSE_BODY_BYTES;
use sidekicks_std::outbound_http::{CappedBodyError, read_capped_body};
use subtle::ConstantTimeEq as _;

use super::{EmailDigest, MicrosoftMail, REQUEST_TIMEOUT};

const AUTHORIZE: &str = "https://login.microsoftonline.com/common/oauth2/v2.0/authorize";
const SCOPES: [&str; 5] = [
    "https://graph.microsoft.com/Mail.Send",
    "offline_access",
    "openid",
    "email",
    "profile",
];

type Response = StandardTokenResponse<Identity, BasicTokenType>;
type MailClient = Client<
    BasicErrorResponse,
    Response,
    BasicTokenIntrospectionResponse,
    StandardRevocableToken,
    BasicRevocationErrorResponse,
    EndpointSet,
    EndpointNotSet,
    EndpointNotSet,
    EndpointNotSet,
    EndpointSet,
>;

/// Everything the callback must match from the authorization request.
pub(super) struct Exchange {
    client: MailClient,
    nonce: CsrfToken,
    verifier: PkceCodeVerifier,
}

/// The fresh bearer and an optional replacement refresh token.
pub(super) struct Tokens {
    pub(super) access: AccessToken,
    pub(super) refresh: Option<RefreshToken>,
}

/// The bounded token request's outcome, stripped of server text and credentials.
#[derive(Debug, thiserror::Error)]
pub(super) enum Failure {
    #[error("Microsoft refused the mail account sign-in")]
    Refused,
    #[error("the Microsoft token endpoint could not be reached")]
    Unreachable,
    #[error("the Microsoft token request timed out")]
    TimedOut,
}

#[derive(Debug, Deserialize, Serialize)]
struct Identity {
    id_token: Option<AccessToken>,
}

impl ExtraTokenFields for Identity {}

#[derive(Deserialize)]
struct Claims {
    iss: String,
    tid: String,
    aud: String,
    exp: i64,
    nbf: Option<i64>,
    nonce: String,
    email: Option<String>,
    preferred_username: Option<String>,
}

struct TokenHttp<'a>(&'a MicrosoftMail);

impl MicrosoftMail {
    fn client(&self, client_id: uuid::Uuid) -> MailClient {
        Client::new(ClientId::new(client_id.to_string()))
            .set_auth_uri(AuthUrl::new(AUTHORIZE.to_owned()).expect("fixed authorization endpoint"))
            .set_token_uri(
                TokenUrl::new(self.token_endpoint.to_string()).expect("fixed token endpoint"),
            )
    }

    /// Binds the return address, nonce and PKCE verifier to this one sign-in. No client secret
    /// is used. A build without the public registration cannot open a sign-in.
    pub(super) fn authorize(
        &self,
        client_id: uuid::Uuid,
        redirect: Url,
        send_to: &str,
    ) -> (Url, CsrfToken, Exchange) {
        let client = self
            .client(client_id)
            .set_redirect_uri(RedirectUrl::from_url(redirect));
        let (challenge, verifier) = PkceCodeChallenge::new_random_sha256();
        let nonce = CsrfToken::new_random();
        let (url, state) = client
            .authorize_url(CsrfToken::new_random)
            .add_scopes(SCOPES.map(|scope| Scope::new(scope.to_owned())))
            .set_pkce_challenge(challenge)
            .add_extra_param("login_hint", send_to)
            .add_extra_param("nonce", nonce.secret().as_str())
            .url();
        (
            url,
            state,
            Exchange {
                client,
                nonce,
                verifier,
            },
        )
    }

    /// Exchanges the held refresh token once. Only a permanent refusal retires the account.
    pub(super) async fn refresh(&self, token: &RefreshToken) -> Result<Tokens, Failure> {
        let client = self.client(self.client_id.ok_or(Failure::Unreachable)?);
        let response = client
            .exchange_refresh_token(token)
            .add_scopes(SCOPES.map(|scope| Scope::new(scope.to_owned())))
            .request_async(&TokenHttp(self))
            .await
            .map_err(classify)?;
        if response.token_type() != &BasicTokenType::Bearer
            || response.access_token().secret().is_empty()
        {
            return Err(Failure::Unreachable);
        }
        Ok(Tokens {
            access: response.access_token().clone(),
            refresh: response
                .refresh_token()
                .filter(|token| !token.secret().is_empty())
                .cloned(),
        })
    }
}

impl Exchange {
    /// Accepts a refresh token only alongside the expected identity from the token endpoint.
    pub(super) async fn redeem(
        self,
        digest: &EmailDigest,
        code: String,
        send_to: &str,
        issuer: Option<&str>,
    ) -> Result<RefreshToken, AttentionMailSignInReason> {
        let failed = AttentionMailSignInReason::Failed;
        let response = self
            .client
            .exchange_code(AuthorizationCode::new(code))
            .set_pkce_verifier(self.verifier)
            .request_async(&TokenHttp(&digest.microsoft))
            .await
            .map_err(|error| {
                let error = classify(error);
                tracing::warn!(
                    error = &error as &(dyn std::error::Error + 'static),
                    "the mail account authorization code could not be redeemed"
                );
                failed
            })?;
        let identity = response.extra_fields().id_token.as_ref().ok_or(failed)?;
        let claims = read_identity(identity).ok_or(failed)?;
        let now = digest.now().as_second();
        if claims.aud != self.client.client_id().as_str()
            || !bool::from(
                claims
                    .nonce
                    .as_bytes()
                    .ct_eq(self.nonce.secret().as_bytes()),
            )
            || now >= claims.exp
            || claims.nbf.is_some_and(|start| now < start)
            || uuid::Uuid::try_parse(&claims.tid).is_err()
            || claims.iss != format!("https://login.microsoftonline.com/{}/v2.0", claims.tid)
            || issuer.is_some_and(|received| received != claims.iss)
        {
            return Err(failed);
        }
        if ![claims.email, claims.preferred_username]
            .into_iter()
            .flatten()
            .any(|address| address.eq_ignore_ascii_case(send_to))
        {
            return Err(AttentionMailSignInReason::DifferentAccount);
        }
        response
            .refresh_token()
            .filter(|token| !token.secret().is_empty())
            .cloned()
            .ok_or(failed)
    }
}

// OpenID Connect Core §3.1.3.7 permits authenticating this direct token response by its TLS
// connection to the issuer. Never take an ID token from the browser or follow a redirect.
fn read_identity(token: &AccessToken) -> Option<Claims> {
    let (header, rest) = token.secret().split_once('.')?;
    let (payload, signature) = rest.split_once('.')?;
    if header.is_empty() || signature.is_empty() || signature.contains('.') {
        return None;
    }
    let bytes = Zeroizing::new(URL_SAFE_NO_PAD.decode(payload).ok()?);
    serde_json::from_slice(&bytes).ok()
}

impl<'client> AsyncHttpClient<'client> for TokenHttp<'_> {
    type Error = Failure;
    type Future = BoxFuture<'client, Result<HttpResponse, Failure>>;

    fn call(&'client self, request: HttpRequest) -> Self::Future {
        Box::pin(async move {
            let mut request = reqwest::Request::try_from(request)?;
            *request.timeout_mut() = Some(REQUEST_TIMEOUT);
            let response = self.0.http.client()?.execute(request).await?;
            let status = response.status();
            let headers = response.headers().clone();
            let body = read_capped_body(response, MAX_RESPONSE_BODY_BYTES)
                .await
                .map_err(|error| match error {
                    CappedBodyError::Read(error) => Failure::from(error),
                    CappedBodyError::TooLarge { .. } => Failure::Unreachable,
                })?;
            let mut response = HttpResponse::new(body);
            *response.status_mut() = status;
            *response.headers_mut() = headers;
            Ok(response)
        })
    }
}

impl From<reqwest::Error> for Failure {
    fn from(error: reqwest::Error) -> Self {
        let error = error.without_url();
        if !error.is_connect() && error.is_timeout() {
            Self::TimedOut
        } else {
            Self::Unreachable
        }
    }
}

fn classify(error: RequestTokenError<Failure, BasicErrorResponse>) -> Failure {
    match error {
        RequestTokenError::Request(failure) => failure,
        RequestTokenError::ServerResponse(response) => {
            if response.error().as_ref() == "temporarily_unavailable" {
                Failure::Unreachable
            } else {
                Failure::Refused
            }
        }
        RequestTokenError::Parse(..) | RequestTokenError::Other(_) => Failure::Unreachable,
    }
}
