//! The token route: the code grant that redeems an approved pushed request's code once (RFC 6749
//! §4.1.3, PKCE S256), and the refresh grant that trades a family's token (§6), each under a
//! token-request `DPoP` proof (RFC 9449 §5).

use axum::Json;
use axum::extract::{Extension, State};
use axum::http::{HeaderMap, Method};
use axum::response::{IntoResponse, Response};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use jiff::Timestamp;
use p256::elliptic_curve::subtle::ConstantTimeEq as _;
use serde::Deserialize;
use serde_with::serde_as;
use sha2::{Digest as _, Sha256};
use sidekicks_contracts::account::oauth::{
    OAuthAuthorizationCodeRequest, OAuthAuthorizationCodeResponse, OAuthErrorCode,
    OAuthErrorDescription, OAuthFirstPasskey, OAuthRefreshTokenRequest, OAuthRefreshTokenResponse,
    OAuthTokenTypeDpop,
};

use crate::account::AccountRoutes;
use crate::account::oauth::OAUTH_TOKEN_PATH;
use crate::account::oauth::refusal::{OAuthFormPairs, OAuthRefusal, add_no_store, refuse_proof};
use crate::account::settings::AccountSettings;
use crate::account::token::dpop_proof::{
    CheckedProof, ProofFault, ProofForm, check_dpop_proof, record_proof_jti,
};
use crate::account::token::issuer::{
    TokenIssueError, issue_token_pair, open_refresh_token, read_access_token_lifetime,
};
use crate::account::token::refresh_family::{
    FamilyRevokeReason, RefreshTrade, revoke_family, trade_refresh_token,
};
use crate::account::user_record::read_user;
use crate::account_store::{AccountStore, AccountStoreError, SharedAccountStore, SqlValue};
use crate::server::router::RequestId;

/// The code grant's `grant_type`.
const AUTHORIZATION_CODE_GRANT: &str = "authorization_code";

/// The refresh grant's `grant_type`.
const REFRESH_TOKEN_GRANT: &str = "refresh_token";

/// What a token step answers: its reply or the route's refusal, with any family it ended, or a
/// failure that becomes the logged 500.
type TokenStepOutcome<T> = Result<(Result<T, OAuthRefusal>, Option<String>), TokenIssueError>;

/// Issues a pair for the grant the form names; a missing `grant_type` is `invalid_request` and
/// another one `unsupported_grant_type`.
pub(crate) async fn issue_token<S, V, L>(
    State(routes): State<AccountRoutes<S, V, L>>,
    request_id: Option<Extension<RequestId>>,
    headers: HeaderMap,
    pairs: OAuthFormPairs,
) -> Result<Response, OAuthRefusal>
where
    S: SharedAccountStore,
{
    let request_id = request_id.map(|Extension(request_id)| request_id);
    let settings = routes
        .read_settings(request_id.as_ref())
        .map_err(OAuthRefusal::ControlPlane)?;
    let now = (routes.clock)()
        .map_err(|error| OAuthRefusal::refuse_internal_failure(request_id.as_ref(), &error))?;
    let mut target = settings.origin.clone();
    target.set_path(OAUTH_TOKEN_PATH);
    let proof = check_dpop_proof(
        &headers,
        &Method::POST,
        &target,
        now,
        ProofForm::TokenRequest,
    );
    let grant_type = pairs.find("grant_type").map(str::to_owned);
    let (outcome, _ended_family_id) = match grant_type.as_deref() {
        Some(AUTHORIZATION_CODE_GRANT) => {
            let form: OAuthAuthorizationCodeRequest = pairs.read().await?;
            routes
                .store
                .run_step(move |store: &S::Store| -> TokenStepOutcome<Response> {
                    let (reply, ended) = redeem_code(store, &settings, &form, proof, now)?;
                    Ok((reply.map(|reply| Json(reply).into_response()), ended))
                })
                .await
        }
        Some(REFRESH_TOKEN_GRANT) => {
            let form: OAuthRefreshTokenRequest = pairs.read().await?;
            let presented =
                open_refresh_token(&settings.token_keys, form.refresh_token.as_str())
                    .map_err(|_refusal| OAuthRefusal::refuse(OAuthErrorCode::InvalidGrant))?;
            let proof = proof.map_err(refuse_proof)?;
            if proof.jkt != presented.jkt {
                return Err(OAuthRefusal::refuse(OAuthErrorCode::InvalidDpopProof));
            }
            routes
                .store
                .run_step(move |store: &S::Store| -> TokenStepOutcome<Response> {
                    if !record_proof_jti(store, &proof, now)? {
                        let refusal = OAuthRefusal::refuse(OAuthErrorCode::InvalidDpopProof);
                        return Ok((Err(refusal), None));
                    }
                    Ok(
                        match trade_refresh_token(store, &settings.token_keys, &presented, now)? {
                            RefreshTrade::Traded(pair) => {
                                let reply = OAuthRefreshTokenResponse {
                                    access_token: pair.access_token,
                                    token_type: OAuthTokenTypeDpop::Value,
                                    expires_in: read_access_token_lifetime(),
                                    refresh_token: pair.refresh_token,
                                };
                                (Ok(Json(reply).into_response()), None)
                            }
                            RefreshTrade::Refused {
                                description,
                                ended_family_id,
                            } => (Err(refuse_grant(description)), ended_family_id),
                        },
                    )
                })
                .await
        }
        Some(_) => return Err(OAuthRefusal::refuse(OAuthErrorCode::UnsupportedGrantType)),
        None => return Err(OAuthRefusal::refuse(OAuthErrorCode::InvalidRequest)),
    }
    .map_err(|error: TokenIssueError| {
        OAuthRefusal::refuse_internal_failure(request_id.as_ref(), &error)
    })?;
    let mut response = outcome?;
    add_no_store(&mut response);
    Ok(response)
}

// `invalid_grant`, naming `description` where it is known.
fn refuse_grant(description: Option<OAuthErrorDescription>) -> OAuthRefusal {
    match description {
        Some(description) => OAuthRefusal::refuse_with(OAuthErrorCode::InvalidGrant, description),
        None => OAuthRefusal::refuse(OAuthErrorCode::InvalidGrant),
    }
}

#[serde_as]
#[derive(Deserialize)]
struct PushedRequest {
    redirect_uri: String,
    code_challenge: String,
    dpop_jkt: String,
    machine_id: String,
    #[serde_as(as = "serde_with::Bytes")]
    identity_public_key: Vec<u8>,
    machine_name: String,
    platform: String,
    service_version: String,
    approved_user_id: Option<String>,
    code_expires_at: Option<i64>,
    issued_family_id: Option<String>,
    first_passkey_proof: Option<String>,
}

#[serde_as]
#[derive(Deserialize)]
struct MachineKey {
    #[serde_as(as = "serde_with::Bytes")]
    public_key: Vec<u8>,
}

// The code grant's one step, keyed by the code: each answer in the order the grant checks them.
fn redeem_code<S: AccountStore>(
    store: &S,
    settings: &AccountSettings,
    form: &OAuthAuthorizationCodeRequest,
    proof: Result<CheckedProof, ProofFault>,
    now: Timestamp,
) -> TokenStepOutcome<OAuthAuthorizationCodeResponse> {
    let refuse = |error| Ok((Err(OAuthRefusal::refuse(error)), None));
    let rows: Vec<PushedRequest> = store.query(
        "SELECT redirect_uri, code_challenge, dpop_jkt, machine_id, identity_public_key, \
         machine_name, platform, service_version, approved_user_id, code_expires_at, \
         issued_family_id, first_passkey_proof FROM authorization_requests \
         WHERE authorization_code = ?1",
        &[SqlValue::Text(form.code.as_str().to_owned())],
    )?;
    let Some(row) = rows.into_iter().next() else {
        return refuse(OAuthErrorCode::InvalidGrant);
    };
    if let Some(family_id) = row.issued_family_id {
        // A code presented again: the sign-in it made may have been stolen, so it ends.
        let ended = revoke_family(store, &family_id, FamilyRevokeReason::CodeReuse, now)?;
        let refusal = OAuthRefusal::refuse(OAuthErrorCode::InvalidGrant);
        return Ok((Err(refusal), ended.then_some(family_id)));
    }
    let (Some(user_id), Some(code_expires_at)) = (row.approved_user_id, row.code_expires_at) else {
        return refuse(OAuthErrorCode::InvalidGrant);
    };
    if code_expires_at <= now.as_second() {
        return refuse(OAuthErrorCode::InvalidGrant);
    }
    let proof = match proof {
        Ok(proof) => proof,
        Err(fault) => return Ok((Err(refuse_proof(fault)), None)),
    };
    if !record_proof_jti(store, &proof, now)? || proof.jkt != row.dpop_jkt {
        return refuse(OAuthErrorCode::InvalidDpopProof);
    }
    if form.redirect_uri.as_str() != row.redirect_uri {
        return refuse(OAuthErrorCode::InvalidGrant);
    }
    let derived = URL_SAFE_NO_PAD.encode(Sha256::digest(form.code_verifier.as_str()));
    if !bool::from(derived.as_bytes().ct_eq(row.code_challenge.as_bytes())) {
        return refuse(OAuthErrorCode::InvalidGrant);
    }
    let machines: Vec<MachineKey> = store.query(
        "SELECT public_key FROM machines WHERE machine_id = ?1",
        &[SqlValue::Text(row.machine_id.clone())],
    )?;
    match machines.first() {
        Some(machine) if machine.public_key != row.identity_public_key => {
            let refusal = OAuthRefusal::refuse_with(
                OAuthErrorCode::InvalidGrant,
                OAuthErrorDescription::MachineKeyChanged,
            );
            return Ok((Err(refusal), None));
        }
        Some(_) => {}
        None => store.execute(
            "INSERT INTO machines (machine_id, user_id, public_key, key_algorithm, name, \
             platform, service_version, registered_at) \
             VALUES (?1, ?2, ?3, 'ed25519', ?4, ?5, ?6, ?7)",
            &[
                SqlValue::Text(row.machine_id),
                SqlValue::Text(user_id.clone()),
                SqlValue::Blob(row.identity_public_key),
                SqlValue::Text(row.machine_name),
                SqlValue::Text(row.platform),
                SqlValue::Text(row.service_version),
                SqlValue::Integer(now.as_second()),
            ],
        )?,
    }
    let Some(user) = read_user(store, &user_id)? else {
        return refuse(OAuthErrorCode::InvalidGrant);
    };
    let first_passkey: Option<OAuthFirstPasskey> = row
        .first_passkey_proof
        .as_deref()
        .map(serde_json::from_str)
        .transpose()
        .map_err(AccountStoreError::from)?;
    let pair = issue_token_pair(store, &settings.token_keys, &user_id, &proof.jkt, now)?;
    store.execute(
        "UPDATE authorization_requests SET issued_family_id = ?2 WHERE authorization_code = ?1",
        &[
            SqlValue::Text(form.code.as_str().to_owned()),
            SqlValue::Text(pair.family_id.clone()),
        ],
    )?;
    Ok((
        Ok(OAuthAuthorizationCodeResponse {
            access_token: pair.access_token,
            token_type: OAuthTokenTypeDpop::Value,
            expires_in: read_access_token_lifetime(),
            refresh_token: pair.refresh_token,
            sidekicks_user_id: user.id,
            sidekicks_display_name: user.display_name,
            sidekicks_first_passkey: first_passkey,
            sidekicks_machine_added: None,
        }),
        None,
    ))
}
