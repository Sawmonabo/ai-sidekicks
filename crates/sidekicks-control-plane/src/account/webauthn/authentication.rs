//! The authentication ceremony: a passkey signs a caller in. The issue leg records a challenge,
//! made from a statement's hash when a passkey is to sign one; the verify leg checks the request's
//! `DPoP` proof before anything is read, reads the challenge and the passkey, checks the assertion,
//! then in one step consumes the challenge, advances the passkey's counter and issues a token
//! pair bound to the proof's key. Every failed check of the passkey answers the one opaque
//! refusal.

use std::sync::Arc;

use axum::Json;
use axum::extract::{Extension, State};
use axum::response::{IntoResponse, Response};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use sidekicks_contracts::session::id::UserId;
use sidekicks_contracts::trust_statement::{ChallengeNonce, TrustStatementSignature};
use sidekicks_contracts::webauthn::ceremony::{
    AuthenticationOptions, AuthenticationResponse, CEREMONY_TIMEOUT_MS, CredentialDescriptor,
    PublicKeyCredentialType, Required, Transports, WebAuthnAuthenticationOptionsIssueRequest,
    WebAuthnAuthenticationOptionsIssueResponse, WebAuthnAuthenticationVerifyRequest,
};
use sidekicks_contracts::wire::base64::Base64UrlText;

use crate::account::devices::Changes;
use crate::account::oauth::pending::issue_page_challenge;
use crate::account::oauth::refusal::add_no_store;
use crate::account::settings::AccountSettings;
use crate::account::token::dpop_proof::TokenProof;
use crate::account::token::issuer::{TokenPair, issue_token_pair};
use crate::account::user_record::read_user;
use crate::account::webauthn::challenge::{
    Ceremony, ChallengeBinding, ChallengeOwner, consume_challenge, issue_challenge, read_challenge,
};
use crate::account::webauthn::credential::{StoredCredential, advance_counter, read_credential};
use crate::account::webauthn::verifier::{
    PasskeyVerifier, RelyingParty, StoredPasskey, VerifiedAssertion, VerifierError,
    check_authentication,
};
use crate::account::{AccountRoutes, RouteOutcome, settle};
use crate::account_store::{AccountStore, AccountStoreError, SharedAccountStore};
use crate::server::received_json::ReceivedJson;
use crate::server::router::{ControlPlaneRefusal, RequestId};

mod link;

/// The passkey a sign-in names and the user holding it, read before the assertion is checked.
pub(crate) struct PasskeyHolder {
    /// The credential whose counter advances on approval.
    pub(crate) credential: StoredCredential,
    /// The account the credential names.
    pub(crate) user_id: UserId,
    identity_ref: String,
}

/// Records a sign-in challenge and answers its options with the control plane's origin and, for
/// a statement a passkey is to sign, the nonce the challenge was made from.
pub(crate) async fn issue_authentication_options<S, V, L>(
    State(routes): State<AccountRoutes<S, V, L>>,
    request_id: Option<Extension<RequestId>>,
    ReceivedJson(request): ReceivedJson<WebAuthnAuthenticationOptionsIssueRequest>,
) -> Result<Json<WebAuthnAuthenticationOptionsIssueResponse>, ControlPlaneRefusal>
where
    S: SharedAccountStore,
{
    let request_id = request_id.map(|Extension(request_id)| request_id);
    let settings = routes.read_settings(request_id.as_ref())?;
    let outcome = compose_authentication_options(&routes, &settings, request).await;
    settle(request_id.as_ref(), outcome).map(Json)
}

/// Verifies a sign-in under its challenge and answers the account with a token pair bound to the
/// key of the request's `DPoP` proof, the token-request form, which carries no `ath`.
pub(in crate::account) async fn verify_authentication<S, V, L>(
    State(routes): State<AccountRoutes<S, V, L>>,
    request_id: Option<Extension<RequestId>>,
    proof: TokenProof,
    ReceivedJson(request): ReceivedJson<WebAuthnAuthenticationVerifyRequest>,
) -> Result<Response, ControlPlaneRefusal>
where
    S: SharedAccountStore,
    V: PasskeyVerifier,
{
    let request_id = request_id.map(|Extension(request_id)| request_id);
    let settings = routes.read_settings(request_id.as_ref())?;
    let outcome = sign_in(&routes, settings, proof, request).await;
    let (user_id, pair) = settle(request_id.as_ref(), outcome)?;
    let mut response = Json(pair.grant(user_id)).into_response();
    add_no_store(&mut response);
    Ok(response)
}

async fn compose_authentication_options<S, V, L>(
    routes: &AccountRoutes<S, V, L>,
    settings: &AccountSettings,
    request: WebAuthnAuthenticationOptionsIssueRequest,
) -> RouteOutcome<WebAuthnAuthenticationOptionsIssueResponse>
where
    S: SharedAccountStore,
{
    let now = (routes.clock)()?;
    let outcome = routes
        .store
        .run_step(move |store: &S::Store| {
            let mut previous_hash = None;
            let (result, credential) = match request {
                WebAuthnAuthenticationOptionsIssueRequest::Link(request) => {
                    let (issued, previous) = match link::issue(store, request.link, now)? {
                        Ok(issued) => issued,
                        Err(error) => return Ok(Err(error)),
                    };
                    previous_hash = Some(previous);
                    (Ok(issued), None)
                }
                WebAuthnAuthenticationOptionsIssueRequest::Statement(statement) => {
                    let issued = issue_challenge(
                        store,
                        Ceremony::Authentication,
                        ChallengeOwner::Authentication,
                        statement
                            .statement_hash
                            .as_ref()
                            .map(ChallengeBinding::Statement),
                        now,
                    )?;
                    (Ok(issued), None)
                }
                WebAuthnAuthenticationOptionsIssueRequest::FirstPasskey(first) => (
                    issue_page_challenge(
                        store,
                        &first.request_uri,
                        Some(&first.credential_id),
                        now,
                    )?,
                    Some(first.credential_id),
                ),
                WebAuthnAuthenticationOptionsIssueRequest::Request(page) => (
                    issue_page_challenge(store, &page.request_uri, None, now)?,
                    None,
                ),
            };
            Ok::<_, crate::account::AccountRouteError>(
                result.map(|issued| (issued, credential, previous_hash)),
            )
        })
        .await?;
    let (issued, credential, previous_hash) = match outcome {
        Ok(result) => result,
        Err(refusal) => return Ok(Err(refusal)),
    };
    Ok(Ok(WebAuthnAuthenticationOptionsIssueResponse {
        transaction_id: issued.transaction_id,
        origin: settings.origin_text.clone(),
        options: AuthenticationOptions {
            challenge: issued.challenge,
            rp_id: settings.relying_party_id.clone(),
            timeout: CEREMONY_TIMEOUT_MS,
            user_verification: Required::Value,
            allow_credentials: credential.map(|id| {
                vec![CredentialDescriptor {
                    id,
                    credential_type: PublicKeyCredentialType::Value,
                    transports: Transports::new(Vec::new()).expect("no transports is in bounds"),
                }]
            }),
        },
        challenge_nonce: issued.nonce,
        previous_hash,
    }))
}

async fn sign_in<S, V, L>(
    routes: &AccountRoutes<S, V, L>,
    settings: Arc<AccountSettings>,
    proof: TokenProof,
    request: WebAuthnAuthenticationVerifyRequest,
) -> RouteOutcome<(UserId, TokenPair)>
where
    S: SharedAccountStore,
    V: PasskeyVerifier,
{
    let now = (routes.clock)()?;
    let transaction_id = request.transaction_id;
    let credential_id = request.response.id.as_str().to_owned();

    // The proof's single use is spent before the challenge is read, so a replay leaves it.
    let read_step = {
        let credential_id = credential_id.clone();
        move |store: &S::Store| -> RouteOutcome<_> {
            let jkt = match proof.spend(store, now)? {
                Ok(key) => key,
                Err(error) => return Ok(Err(error)),
            };
            let challenge = read_challenge(
                store,
                &transaction_id,
                Ceremony::Authentication,
                ChallengeOwner::Authentication,
                now,
            )?;
            let Some(challenge) = challenge else {
                return Ok(Err(ControlPlaneRefusal::refuse_passkey_challenge()));
            };
            let holder = read_holder(store, &credential_id)?;
            let pending = link::read(store, &challenge, holder.as_ref())?;
            Ok(Ok((challenge, holder, jkt, pending)))
        }
    };
    let (challenge, holder, jkt, pending) = match routes.store.run_step(read_step).await? {
        Ok(read) => read,
        Err(refusal) => return Ok(Err(refusal)),
    };

    let mut verdict = check_assertion(
        &routes.verifier,
        &settings,
        &request.response,
        &challenge,
        holder,
    )
    .await?;

    let enrollment = if let Some(pending) = pending
        && verdict.is_some()
    {
        let addition = pending
            .verify(&routes.verifier, &settings, &request.response, &jkt)
            .await?;
        if addition.is_none() {
            // Consume the failed challenge like any other refused assertion.
            verdict = None;
        }
        addition
    } else {
        None
    };
    // Read after the verifier's wait, so a challenge that expired during it is not consumed.
    let now = (routes.clock)()?;
    let commit_step =
        move |store: &S::Store, changes: &mut Changes| -> RouteOutcome<(UserId, TokenPair)> {
            let is_consumed = consume_challenge(
                store,
                &challenge,
                &transaction_id,
                Ceremony::Authentication,
                ChallengeOwner::Authentication,
                now,
            )?;
            if !is_consumed {
                return Ok(Err(ControlPlaneRefusal::refuse_passkey_challenge()));
            }
            let Some((assertion, holder)) = verdict else {
                return Ok(Err(ControlPlaneRefusal::refuse_passkey_verification()));
            };
            let holder_id = &holder.credential.user_id;
            // Matches only while the passkey is still the holder's and its counter is below the
            // presented one, so a revoke or a racing sign-in in between refuses this one.
            if !advance_counter(
                store,
                &credential_id,
                holder_id,
                &holder.credential.public_key,
                assertion.new_counter,
                now,
            )? {
                return Ok(Err(ControlPlaneRefusal::refuse_passkey_verification()));
            }
            let owner = match &enrollment {
                None => None,
                Some(addition) => {
                    let Some(owner) = addition.commit(store, changes, holder_id, now)? else {
                        return Ok(Err(ControlPlaneRefusal::refuse_passkey_verification()));
                    };
                    Some(owner)
                }
            };
            let pair = issue_token_pair(store, &settings.token_keys, holder_id, owner, &jkt, now)?;
            Ok(Ok((holder.user_id, pair)))
        };
    routes.run_update(commit_step).await
}

/// Reads the passkey with its owner's identity in the same step that reads the challenge.
pub(crate) fn read_holder<S: AccountStore>(
    store: &S,
    credential_id: &str,
) -> Result<Option<PasskeyHolder>, AccountStoreError> {
    let Some(credential) = read_credential(store, credential_id)? else {
        return Ok(None);
    };
    Ok(
        read_user(store, &credential.user_id)?.map(|user| PasskeyHolder {
            credential,
            user_id: user.id,
            identity_ref: user.identity_ref.as_str().to_owned(),
        }),
    )
}

/// Checks the user handle, credential id, origin, verification flag, signature and counter.
/// A failed check gives no verdict. A verifier failure is an internal error.
pub(crate) async fn check_assertion<V: PasskeyVerifier>(
    verifier: &V,
    settings: &AccountSettings,
    response: &AuthenticationResponse,
    challenge: &str,
    holder: Option<PasskeyHolder>,
) -> Result<Option<(VerifiedAssertion, PasskeyHolder)>, VerifierError> {
    let Some(holder) = holder else {
        return Ok(None);
    };
    if response.id != response.raw_id
        || response
            .response
            .user_handle
            .as_ref()
            .is_none_or(|handle| handle.as_str() != holder.identity_ref)
    {
        return Ok(None);
    }
    let public_key = URL_SAFE_NO_PAD.encode(&holder.credential.public_key);
    let passkey = StoredPasskey {
        credential_id: response.id.as_str(),
        public_key: &public_key,
        counter: u32::try_from(holder.credential.signature_counter)
            .expect("a stored counter was written from a u32"),
    };
    let relying_party = RelyingParty {
        id: settings.relying_party_id.as_str(),
        origins: &settings.relying_party_origins,
    };
    Ok(
        check_authentication(verifier, response, challenge, relying_party, passkey)
            .await?
            .map(|assertion| (assertion, holder)),
    )
}

/// Preserve the verified assertion in the chain's bounded signature fields.
pub(in crate::account) fn statement_signature(
    response: &AuthenticationResponse,
    nonce: &ChallengeNonce,
) -> Option<TrustStatementSignature> {
    let answer = &response.response;
    Some(TrustStatementSignature::Passkey {
        passkey_id: response.id.clone(),
        authenticator_data: Base64UrlText::encode(&answer.authenticator_data.decode())?,
        client_data_json: Base64UrlText::encode(&answer.client_data_json.decode())?,
        signature: Base64UrlText::encode(&answer.signature.decode())?,
        challenge_nonce: nonce.clone(),
    })
}
