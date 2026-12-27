//! The pushed authorization request (RFC 9126 §2): one row of `authorization_requests` per sign-in
//! a machine's service starts, bound to the key of the `DPoP` proof it came with.

use std::net::{Ipv4Addr, Ipv6Addr};

use axum::Json;
use axum::extract::{Extension, State};
use axum::http::{HeaderMap, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use jiff::{SignedDuration, Timestamp};
use sidekicks_contracts::account::oauth::{
    OAuthErrorCode, OAuthErrorDescription, OAuthPushedAuthorizationRequest,
    OAuthPushedAuthorizationResponse, OAuthRequestUri, RECOVERY_PAIR_BYTES,
};
use sidekicks_contracts::account::sign_in::AccountSignInSource;
use url::{Host, Url};

use crate::account::AccountRoutes;
use crate::account::link::recovery_owner;
use crate::account::oauth::refusal::{OAuthForm, OAuthRefusal, add_no_store, refuse_proof};
use crate::account::oauth::{OAUTH_PAR_PATH, SIGNED_IN_CODE_PATH};
use crate::account::token::dpop_proof::{
    CheckedProof, ProofForm, check_dpop_proof, record_proof_jti,
};
use crate::account::webauthn::challenge::read_random_bytes;
use crate::account_store::{AccountStore, AccountStoreError, SharedAccountStore, SqlValue};
use crate::server::router::{RequestId, SourceAddress};

/// How long a pushed request lives: the whole sign-in attempt's bound.
const PUSHED_REQUEST_LIFETIME: SignedDuration = SignedDuration::from_secs(15 * 60);

/// The `request_uri` prefix RFC 9126 §2.2 names.
const REQUEST_URI_PREFIX: &str = "urn:ietf:params:oauth:request_uri:";

/// Records a machine's pushed sign-in request under its proof's key and answers its handle.
pub(crate) async fn push_authorization_request<S, V, L>(
    State(routes): State<AccountRoutes<S, V, L>>,
    request_id: Option<Extension<RequestId>>,
    Extension(source): Extension<SourceAddress>,
    headers: HeaderMap,
    OAuthForm(form): OAuthForm<OAuthPushedAuthorizationRequest>,
) -> Result<Response, OAuthRefusal>
where
    S: SharedAccountStore,
{
    let request_id = request_id.map(|Extension(request_id)| request_id);
    let internal = |error: &(dyn std::error::Error + 'static)| {
        OAuthRefusal::refuse_internal_failure(request_id.as_ref(), error)
    };
    let settings = routes
        .read_settings(request_id.as_ref())
        .map_err(OAuthRefusal::ControlPlane)?;
    let now = (routes.clock)().map_err(|error| internal(&error))?;
    let mut target = settings.origin.clone();
    target.set_path(OAUTH_PAR_PATH);
    let proof = check_dpop_proof(
        &headers,
        &Method::POST,
        &target,
        now,
        ProofForm::TokenRequest,
    )
    .map_err(refuse_proof)?;
    if form
        .dpop_jkt
        .as_ref()
        .is_some_and(|dpop_jkt| dpop_jkt.as_str() != proof.jkt)
    {
        return Err(OAuthRefusal::refuse(OAuthErrorCode::InvalidRequest));
    }
    if !is_admitted_redirect(form.redirect_uri.as_str(), &settings.origin) {
        return Err(OAuthRefusal::refuse(OAuthErrorCode::InvalidRequest));
    }
    let handle = read_random_bytes().map_err(|error| internal(&error))?;
    let request_uri = OAuthRequestUri::new(format!(
        "{REQUEST_URI_PREFIX}{}",
        URL_SAFE_NO_PAD.encode(handle)
    ))
    .expect("the prefix and 43 base64url characters are a request_uri's form");
    let expires_at = now
        .checked_add(PUSHED_REQUEST_LIFETIME)
        .map_err(|error| internal(&error))?;
    let row = request_uri.as_str().to_owned();
    routes
        .store
        .run_step(move |store| {
            record_pushed_request(store, &proof, &form, &row, now, expires_at, source)
        })
        .await
        .map_err(|error| internal(&error))??;
    let mut response = (
        StatusCode::CREATED,
        Json(OAuthPushedAuthorizationResponse {
            request_uri,
            expires_in: u32::try_from(PUSHED_REQUEST_LIFETIME.as_secs())
                .expect("fifteen minutes of seconds fits a u32"),
        }),
    )
        .into_response();
    add_no_store(&mut response);
    Ok(response)
}

// The loopback listener's `/callback` on any port (RFC 8252 §7.3), or the relay's own page a
// pasted code returns to; nothing else, userinfo, a query and a fragment included.
fn is_admitted_redirect(redirect_uri: &str, origin: &Url) -> bool {
    let Ok(address) = Url::parse(redirect_uri) else {
        return false;
    };
    if !address.username().is_empty()
        || address.password().is_some()
        || address.query().is_some()
        || address.fragment().is_some()
    {
        return false;
    }
    let is_loopback = address.scheme() == "http"
        && matches!(
            address.host(),
            Some(Host::Ipv4(Ipv4Addr::LOCALHOST) | Host::Ipv6(Ipv6Addr::LOCALHOST))
        );
    if is_loopback {
        return address.path() == "/callback";
    }
    address.origin() == origin.origin() && address.path() == SIGNED_IN_CODE_PATH
}

// Clears the rows past both bounds, spends the proof's `jti` and writes the request's row, all in
// one step. A failed recovery never opens a browser with a replacement request.
fn record_pushed_request<S: AccountStore>(
    store: &S,
    proof: &CheckedProof,
    form: &OAuthPushedAuthorizationRequest,
    request_uri: &str,
    now: Timestamp,
    expires_at: Timestamp,
    source: SourceAddress,
) -> Result<Result<(), OAuthRefusal>, AccountStoreError> {
    if !record_proof_jti(store, proof, now)? {
        return Ok(Err(OAuthRefusal::refuse(OAuthErrorCode::InvalidDpopProof)));
    }
    let mut identity = form.identity_key.as_bytes().to_vec();
    let mut channel = form.channel_key.as_bytes().to_vec();
    let earlier = form
        .earlier_proposals
        .as_ref()
        .map(|keys| keys.decode())
        .unwrap_or_default();
    if !earlier.len().is_multiple_of(RECOVERY_PAIR_BYTES)
        || (!earlier.is_empty() && form.previous_enrollment.is_none())
    {
        return Ok(Err(OAuthRefusal::refuse(OAuthErrorCode::InvalidRequest)));
    }
    if let Some(previous) = &form.previous_enrollment {
        let Some(link) = recovery_owner(
            store,
            form.machine_id.as_str(),
            previous,
            &identity,
            &channel,
            &earlier,
        )?
        else {
            return Ok(Err(OAuthRefusal::refuse_with(
                OAuthErrorCode::InvalidGrant,
                OAuthErrorDescription::MachineKeyChanged,
            )));
        };
        identity = link.identity;
        channel = link.channel;
    }
    store.execute(
        "DELETE FROM authorization_requests WHERE expires_at < ?1 \
         AND (code_expires_at IS NULL OR code_expires_at < ?1)",
        &[SqlValue::Integer(now.as_second())],
    )?;
    store.execute(
        "INSERT INTO authorization_requests (request_uri, code_challenge, state, redirect_uri, \
         dpop_jkt, machine_id, identity_public_key, channel_public_key, machine_name, platform, \
         service_version, expires_at, started_from, source_address, created_at, \
         previous_enrollment) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16)",
        &[
            SqlValue::Text(request_uri.to_owned()),
            SqlValue::Text(form.code_challenge.as_str().to_owned()),
            SqlValue::Text(form.state.as_str().to_owned()),
            SqlValue::Text(form.redirect_uri.as_str().to_owned()),
            SqlValue::Text(proof.jkt.clone()),
            SqlValue::Text(form.machine_id.as_str().to_owned()),
            SqlValue::Blob(identity),
            SqlValue::Blob(channel),
            SqlValue::Text(form.machine_name.as_str().to_owned()),
            SqlValue::Text(form.platform.as_str().to_owned()),
            SqlValue::Text(form.service_version.as_str().to_owned()),
            SqlValue::Integer(expires_at.as_second()),
            SqlValue::Text(
                match form.started_from {
                    AccountSignInSource::App => "app",
                    AccountSignInSource::CommandLine => "commandLine",
                }
                .to_owned(),
            ),
            SqlValue::Text(source.0),
            SqlValue::Integer(now.as_second()),
            form.previous_enrollment
                .as_ref()
                .map_or(SqlValue::Null, |hash| {
                    SqlValue::Text(hash.as_str().to_owned())
                }),
        ],
    )?;
    Ok(Ok(()))
}
