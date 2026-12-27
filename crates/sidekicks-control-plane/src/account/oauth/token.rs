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
use sidekicks_contracts::trust_statement::{
    MachineAddedStatement, MachineIdentityKey, TrustStatementSignature,
};

use crate::account::devices::Changes;
use crate::account::oauth::OAUTH_TOKEN_PATH;
use crate::account::oauth::refusal::{OAuthFormPairs, OAuthRefusal, add_no_store, refuse_proof};
use crate::account::settings::AccountSettings;
use crate::account::statement_chain::{append_verified, verify_chain};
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
use crate::account::webauthn::credential::read_credential;
use crate::account::webauthn::verifier::PasskeyVerifier;
use crate::account::{AccountRouteError, AccountRoutes};
use crate::account_store::{
    AccountStore, AccountStoreError, SharedAccountStore, SqlValue, list_chain, read_chain_head,
};
use crate::server::router::RequestId;

/// The code grant's `grant_type`.
const AUTHORIZATION_CODE_GRANT: &str = "authorization_code";

/// The refresh grant's `grant_type`.
const REFRESH_TOKEN_GRANT: &str = "refresh_token";

/// A reply or refusal commits the step. An internal failure rolls it back.
type TokenStepOutcome<T> = Result<Result<T, OAuthRefusal>, TokenIssueError>;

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
    V: PasskeyVerifier,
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
    let outcome = match grant_type.as_deref() {
        Some(AUTHORIZATION_CODE_GRANT) => {
            let form: OAuthAuthorizationCodeRequest = pairs.read().await?;
            let addition = if let Ok(proof) = &proof {
                verify_addition(&routes, &settings, form.code.as_str(), &proof.jkt, now)
                    .await
                    .map_err(|error| {
                        OAuthRefusal::refuse_internal_failure(request_id.as_ref(), &error)
                    })?
            } else {
                None
            };
            let now = (routes.clock)().map_err(|error| {
                OAuthRefusal::refuse_internal_failure(request_id.as_ref(), &error)
            })?;
            routes
                .run_update(
                    move |store: &S::Store, changes| -> TokenStepOutcome<Response> {
                        let reply =
                            redeem_code(store, changes, &settings, &form, proof, addition, now)?;
                        Ok(reply.map(|reply| Json(reply).into_response()))
                    },
                )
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
                .run_update(
                    move |store: &S::Store, changes| -> TokenStepOutcome<Response> {
                        if !record_proof_jti(store, &proof, now)? {
                            let refusal = OAuthRefusal::refuse(OAuthErrorCode::InvalidDpopProof);
                            return Ok(Err(refusal));
                        }
                        Ok(
                            match trade_refresh_token(
                                store,
                                changes,
                                &settings.token_keys,
                                &presented,
                                now,
                            )? {
                                RefreshTrade::Traded(pair) => {
                                    let reply = OAuthRefreshTokenResponse {
                                        access_token: pair.access_token,
                                        token_type: OAuthTokenTypeDpop::Value,
                                        expires_in: read_access_token_lifetime(),
                                        refresh_token: pair.refresh_token,
                                    };
                                    Ok(Json(reply).into_response())
                                }
                                RefreshTrade::Refused { description } => {
                                    Err(refuse_grant(description))
                                }
                            },
                        )
                    },
                )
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
    #[serde_as(as = "Option<serde_with::Bytes>")]
    approved_prior_key: Option<Vec<u8>>,
    code_expires_at: Option<i64>,
    issued_family_id: Option<String>,
    first_passkey_proof: Option<String>,
    machine_added: Option<String>,
}

#[serde_as]
#[derive(Deserialize)]
struct MachineKey {
    user_id: String,
    #[serde_as(as = "serde_with::Bytes")]
    public_key: Vec<u8>,
}

// The verifier awaits outside the transaction. The grant compares the signed row and chain
// head again before it can append the verified statement.
async fn verify_addition<S: SharedAccountStore, V: PasskeyVerifier, L>(
    routes: &AccountRoutes<S, V, L>,
    settings: &AccountSettings,
    code: &str,
    jkt: &str,
    now: Timestamp,
) -> Result<Option<MachineAddedStatement>, AccountRouteError> {
    #[derive(Deserialize)]
    struct Addition {
        approved_user_id: String,
        machine_added: String,
    }

    let parameters = [
        SqlValue::Text(code.to_owned()),
        SqlValue::Text(jkt.to_owned()),
        SqlValue::Integer(now.as_second()),
    ];
    let read = routes
        .store
        .run_step(move |store: &S::Store| {
            let mut rows: Vec<Addition> = store.query(
                "SELECT approved_user_id, machine_added FROM authorization_requests \
                 WHERE authorization_code = ?1 AND dpop_jkt = ?2 AND code_expires_at > ?3 \
                 AND issued_family_id IS NULL AND machine_added IS NOT NULL",
                &parameters,
            )?;
            rows.pop()
                .map(|row| {
                    let statement: MachineAddedStatement =
                        serde_json::from_str(&row.machine_added)?;
                    let chain = list_chain(store, &row.approved_user_id)?;
                    Ok::<_, AccountStoreError>((statement, chain))
                })
                .transpose()
        })
        .await?;
    let Some((statement, mut chain)) = read else {
        return Ok(None);
    };
    chain.push(statement.clone().into());
    Ok(verify_chain(&routes.verifier, settings, &chain)
        .await?
        .then_some(statement))
}

// The code grant's one write step, including enrollment and token issuance.
fn redeem_code<S: AccountStore>(
    store: &S,
    changes: &mut Changes,
    settings: &AccountSettings,
    form: &OAuthAuthorizationCodeRequest,
    proof: Result<CheckedProof, ProofFault>,
    addition: Option<MachineAddedStatement>,
    now: Timestamp,
) -> TokenStepOutcome<OAuthAuthorizationCodeResponse> {
    let refuse = |error| Ok(Err(OAuthRefusal::refuse(error)));
    let rows: Vec<PushedRequest> = store.query(
        "SELECT redirect_uri, code_challenge, dpop_jkt, machine_id, identity_public_key, \
         machine_name, platform, service_version, approved_user_id, approved_prior_key, \
         code_expires_at, issued_family_id, first_passkey_proof, machine_added \
         FROM authorization_requests WHERE authorization_code = ?1",
        &[SqlValue::Text(form.code.as_str().to_owned())],
    )?;
    let Some(row) = rows.into_iter().next() else {
        return refuse(OAuthErrorCode::InvalidGrant);
    };
    if let Some(family_id) = row.issued_family_id {
        // A code presented again: the sign-in it made may have been stolen, so it ends.
        revoke_family(
            store,
            changes,
            &family_id,
            FamilyRevokeReason::CodeReuse,
            now,
        )?;
        let refusal = OAuthRefusal::refuse(OAuthErrorCode::InvalidGrant);
        return Ok(Err(refusal));
    }
    let (Some(user_id), Some(code_expires_at)) = (row.approved_user_id, row.code_expires_at) else {
        return refuse(OAuthErrorCode::InvalidGrant);
    };
    if code_expires_at <= now.as_second() {
        return refuse(OAuthErrorCode::InvalidGrant);
    }
    let proof = match proof {
        Ok(proof) => proof,
        Err(fault) => return Ok(Err(refuse_proof(fault))),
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
    let Some(user) = read_user(store, &user_id)? else {
        return refuse(OAuthErrorCode::InvalidGrant);
    };
    let first_passkey: Option<OAuthFirstPasskey> = row
        .first_passkey_proof
        .as_deref()
        .map(serde_json::from_str)
        .transpose()
        .map_err(AccountStoreError::from)?;
    let chain = read_chain_head(store, &user_id, &row.machine_id)?;
    let head = chain.as_ref().map(|chain| chain.hash.clone());
    if let Some(first) = &first_passkey
        && (head.is_some()
            || read_credential(store, first.passkey_id.as_str())?.is_none_or(|credential| {
                credential.user_id != user_id
                    || credential.public_key != first.public_key.cose_key.decode()
                    || credential.cose_algorithm != first.public_key.cose_algorithm
            }))
    {
        return refuse(OAuthErrorCode::InvalidGrant);
    }
    if let Some(added) = &addition {
        let MachineIdentityKey::Ed25519 { public_key } = &added.identity_key;
        let [TrustStatementSignature::Passkey { passkey_id, .. }] = added.signatures.as_slice()
        else {
            return refuse(OAuthErrorCode::InvalidGrant);
        };
        if added.previous_hash != head
            || head.is_none()
            || added.machine_id.as_str() != row.machine_id
            || public_key.as_bytes().as_slice() != row.identity_public_key.as_slice()
            || read_credential(store, passkey_id.as_str())?
                .is_none_or(|credential| credential.user_id != user_id)
            || row.machine_added.as_deref()
                != Some(
                    serde_json::to_string(added)
                        .map_err(AccountStoreError::from)?
                        .as_str(),
                )
        {
            return refuse(OAuthErrorCode::InvalidGrant);
        }
    } else if row.machine_added.is_some() {
        return refuse(OAuthErrorCode::InvalidGrant);
    }
    let machines: Vec<MachineKey> = store.query(
        "SELECT user_id, public_key FROM machines WHERE machine_id = ?1",
        &[SqlValue::Text(row.machine_id.clone())],
    )?;
    let enrolled = machines.first();
    if enrolled.is_some_and(|machine| machine.user_id != user_id) {
        return refuse(OAuthErrorCode::InvalidGrant);
    }
    let replacing = enrolled.is_some_and(|machine| machine.public_key != row.identity_public_key);
    let changed = || {
        Ok(Err(refuse_grant(Some(
            OAuthErrorDescription::MachineKeyChanged,
        ))))
    };
    if addition.is_none() && head.is_some() {
        let Some(MachineIdentityKey::Ed25519 { public_key }) =
            chain.and_then(|chain| chain.machine_key)
        else {
            return changed();
        };
        if public_key.as_bytes().as_slice() != row.identity_public_key.as_slice() {
            return changed();
        }
    } else if replacing
        && (addition.is_none() && first_passkey.is_none()
            || enrolled.map(|machine| &machine.public_key) != row.approved_prior_key.as_ref())
    {
        // An approval for an absent machine cannot replace a key that arrived meanwhile.
        return changed();
    }
    if let Some(statement) = &addition {
        append_verified(store, changes, &user_id, head, &[statement.clone().into()])?;
    }
    if replacing {
        end_old_sign_ins(store, changes, &user_id, &row.machine_id, now)?;
    }
    if replacing || enrolled.is_none() {
        store.execute(
            "INSERT INTO machines (machine_id, user_id, public_key, key_algorithm, name, \
             platform, service_version, registered_at) \
             VALUES (?1, ?2, ?3, 'ed25519', ?4, ?5, ?6, ?7) \
             ON CONFLICT(machine_id) DO UPDATE SET public_key = excluded.public_key, \
             platform = excluded.platform, service_version = excluded.service_version, \
             remote_control = 0, applied_statement_head = NULL, forwarding_region = NULL",
            &[
                SqlValue::Text(row.machine_id.clone()),
                SqlValue::Text(user_id.clone()),
                SqlValue::Blob(row.identity_public_key),
                SqlValue::Text(row.machine_name),
                SqlValue::Text(row.platform),
                SqlValue::Text(row.service_version),
                SqlValue::Integer(now.as_second()),
            ],
        )?;
    }
    let pair = issue_token_pair(
        store,
        &settings.token_keys,
        &user_id,
        Some(&row.machine_id),
        &proof.jkt,
        now,
    )?;
    store.execute(
        "UPDATE authorization_requests SET issued_family_id = ?2 WHERE authorization_code = ?1",
        &[
            SqlValue::Text(form.code.as_str().to_owned()),
            SqlValue::Text(pair.family_id.clone()),
        ],
    )?;
    Ok(Ok(OAuthAuthorizationCodeResponse {
        access_token: pair.access_token,
        token_type: OAuthTokenTypeDpop::Value,
        expires_in: read_access_token_lifetime(),
        refresh_token: pair.refresh_token,
        sidekicks_user_id: user.id,
        sidekicks_display_name: user.display_name,
        sidekicks_first_passkey: first_passkey,
        sidekicks_machine_added: addition,
    }))
}

fn end_old_sign_ins<S: AccountStore>(
    store: &S,
    changes: &mut Changes,
    user_id: &str,
    machine_id: &str,
    now: Timestamp,
) -> Result<(), AccountStoreError> {
    #[derive(Deserialize)]
    struct Family {
        family_id: String,
    }
    let families: Vec<Family> = store.query(
        "SELECT family_id FROM refresh_token_families WHERE user_id = ?1 AND machine_id = ?2",
        &[
            SqlValue::Text(user_id.to_owned()),
            SqlValue::Text(machine_id.to_owned()),
        ],
    )?;
    for family in families {
        revoke_family(
            store,
            changes,
            &family.family_id,
            FamilyRevokeReason::MachineKeyChanged,
            now,
        )?;
    }
    Ok(())
}
