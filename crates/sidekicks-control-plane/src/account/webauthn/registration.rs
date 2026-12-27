//! Registration options for account creation or adding a passkey. The sign-in page commits
//! the first credential and its user together. Later additions require a signed-in caller.

use std::sync::Arc;

use axum::Json;
use axum::extract::{Extension, FromRequest, Request, State};
use sidekicks_contracts::app_identity::APP_DISPLAY_NAME;
use sidekicks_contracts::trust_statement::CoseAlgorithm;
use sidekicks_contracts::webauthn::ceremony::{
    AuthenticatorSelection, CEREMONY_TIMEOUT_MS, CredentialDescriptor, CredentialParameter,
    NoAttestation, PublicKeyCredentialType, RegistrationExtensions, RegistrationOptions,
    RelyingPartyEntity, RelyingPartyText, Required, Transports, UserEntity,
    WebAuthnAccountCreationOptionsIssueRequest, WebAuthnRegistrationOptionsIssueRequest,
    WebAuthnRegistrationOptionsIssueResponse, WebAuthnRegistrationVerifyRequest,
    WebAuthnRegistrationVerifyResponse,
};
use sidekicks_contracts::wire::BoolLiteral;
use strum::VariantArray as _;

use super::activation::{PendingCredential, has_chain};
use crate::account::oauth::pending::start_creation;
use crate::account::settings::AccountSettings;
use crate::account::user_record::read_user;
use crate::account::webauthn::authenticator_list::{AuthenticatorList, read_provider_name};
use crate::account::webauthn::challenge::{
    Ceremony, ChallengeOwner, issue_challenge, read_challenge, spend_challenge,
};
use crate::account::webauthn::credential::{insert_credential, list_credentials, read_credential};
use crate::account::webauthn::verifier::{PasskeyVerifier, RelyingParty, check_registration};
use crate::account::{AccountRoutes, RouteOutcome, settle};
use crate::account_store::{AccountStore, AccountStoreError, SharedAccountStore, SqlValue};
use crate::server::received_json::ReceivedJson;
use crate::server::router::{
    AuthenticationFault, ControlPlaneRefusal, RequestId, SignedInCheck, SignedInUser,
};

/// The relying party's name, which an authenticator may show beside the passkey.
const RELYING_PARTY_NAME: &str = APP_DISPLAY_NAME;

enum RegistrationCaller {
    Creation(WebAuthnAccountCreationOptionsIssueRequest),
    SignedIn(SignedInUser),
}

/// Issues options for an unspent creation request or authenticates an existing account
/// before issuing options to add a credential.
pub(crate) async fn issue_registration_options<S, V, L>(
    State(routes): State<AccountRoutes<S, V, L>>,
    request_id: Option<Extension<RequestId>>,
    request: Request,
) -> Result<Json<WebAuthnRegistrationOptionsIssueResponse>, ControlPlaneRefusal>
where
    S: SharedAccountStore,
    V: PasskeyVerifier,
    L: AuthenticatorList,
{
    let request_id = request_id.map(|Extension(request_id)| request_id);
    let settings = routes.read_settings(request_id.as_ref())?;
    let (parts, body) = request.into_parts();
    let ReceivedJson(request) =
        ReceivedJson::from_request(Request::from_parts(parts.clone(), body), &routes).await?;
    let caller = match request {
        WebAuthnRegistrationOptionsIssueRequest::AccountCreation(creation) => {
            RegistrationCaller::Creation(creation)
        }
        WebAuthnRegistrationOptionsIssueRequest::PasskeyAddition(_) => {
            RegistrationCaller::SignedIn(routes.check_signed_in(&parts).await?)
        }
    };
    let outcome = compose_registration_options(&routes, settings, caller).await;
    settle(request_id.as_ref(), outcome).map(Json)
}

/// Verify the signed-in caller's registration and return the attested key for signing.
/// On an open chain the credential becomes usable only after signed activation.
pub(crate) async fn verify_registration<S, V, L>(
    State(routes): State<AccountRoutes<S, V, L>>,
    request_id: Option<Extension<RequestId>>,
    caller: SignedInUser,
    ReceivedJson(request): ReceivedJson<WebAuthnRegistrationVerifyRequest>,
) -> Result<Json<WebAuthnRegistrationVerifyResponse>, ControlPlaneRefusal>
where
    S: SharedAccountStore,
    V: PasskeyVerifier,
    L: AuthenticatorList,
{
    let request_id = request_id.map(|Extension(request_id)| request_id);
    let settings = routes.read_settings(request_id.as_ref())?;
    let relying_party = RelyingParty {
        id: settings.relying_party_id.as_str(),
        origins: &settings.relying_party_origins,
    };
    let outcome =
        register_passkey(&routes, caller, request, relying_party, request_id.as_ref()).await;
    settle(request_id.as_ref(), outcome).map(Json)
}

// Records the caller's registration challenge and composes the options around it in one step.
async fn compose_registration_options<S, V, L>(
    routes: &AccountRoutes<S, V, L>,
    settings: Arc<AccountSettings>,
    caller: RegistrationCaller,
) -> RouteOutcome<WebAuthnRegistrationOptionsIssueResponse>
where
    S: SharedAccountStore,
{
    let now = (routes.clock)()?;
    let step = move |store: &S::Store| -> RouteOutcome<WebAuthnRegistrationOptionsIssueResponse> {
        let mut exclude_credentials = Vec::new();
        let (owner, user) = match &caller {
            RegistrationCaller::Creation(creation) => {
                let user = match start_creation(
                    store,
                    &creation.request_uri,
                    creation.display_name.clone(),
                    now,
                )? {
                    Ok(user) => user,
                    Err(refusal) => return Ok(Err(refusal)),
                };
                (ChallengeOwner::Page(&creation.request_uri), user)
            }
            RegistrationCaller::SignedIn(caller) => {
                if !caller.authorized(store)? {
                    return Ok(Err(ControlPlaneRefusal::Unauthenticated(
                        AuthenticationFault::TokenInvalid,
                    )));
                }
                let Some(user) = read_user(store, &caller.claims.user_id)? else {
                    return Ok(Err(ControlPlaneRefusal::Unauthenticated(
                        AuthenticationFault::TokenInvalid,
                    )));
                };

                for listed in list_credentials(store, &caller.claims.user_id)? {
                    let transports = match listed.transports {
                        Some(text) => {
                            serde_json::from_str(&text).map_err(AccountStoreError::from)?
                        }
                        None => Transports::new(Vec::new()).expect("no transports is in bounds"),
                    };
                    exclude_credentials.push(CredentialDescriptor {
                        credential_type: PublicKeyCredentialType::Value,
                        id: listed.credential_id,
                        transports,
                    });
                }

                (
                    ChallengeOwner::User {
                        user_id: &caller.claims.user_id,
                        family_id: &caller.claims.family_id,
                    },
                    UserEntity {
                        id: user.identity_ref,
                        name: user.display_name.clone(),
                        display_name: user.display_name,
                    },
                )
            }
        };
        let issued = issue_challenge(store, Ceremony::Registration, owner, None, now)?;
        Ok(Ok(WebAuthnRegistrationOptionsIssueResponse {
            transaction_id: issued.transaction_id,
            options: RegistrationOptions {
                rp: RelyingPartyEntity {
                    name: RelyingPartyText::new(RELYING_PARTY_NAME.to_owned())
                        .expect("the relying party's name is in bounds"),
                    id: settings.relying_party_id.clone(),
                },
                user,
                challenge: issued.challenge,
                pub_key_cred_params: CoseAlgorithm::VARIANTS
                    .iter()
                    .map(|algorithm| CredentialParameter {
                        credential_type: PublicKeyCredentialType::Value,
                        alg: *algorithm,
                    })
                    .collect(),
                timeout: CEREMONY_TIMEOUT_MS,
                exclude_credentials,
                authenticator_selection: AuthenticatorSelection {
                    resident_key: Required::Value,
                    require_resident_key: BoolLiteral,
                    user_verification: Required::Value,
                },
                attestation: NoAttestation::Value,
                extensions: RegistrationExtensions {
                    cred_props: BoolLiteral,
                },
                hints: Vec::new(),
            },
        }))
    };
    routes.store.run_step(step).await
}

async fn register_passkey<S, V, L>(
    routes: &AccountRoutes<S, V, L>,
    caller: SignedInUser,
    request: WebAuthnRegistrationVerifyRequest,
    relying_party: RelyingParty<'_>,
    request_id: Option<&RequestId>,
) -> RouteOutcome<WebAuthnRegistrationVerifyResponse>
where
    S: SharedAccountStore,
    V: PasskeyVerifier,
    L: AuthenticatorList,
{
    let now = (routes.clock)()?;
    let transaction_id = request.transaction_id;
    let challenge = caller
        .run_step(&routes.store, move |store, caller| {
            Ok(Ok(read_challenge(
                store,
                &transaction_id,
                Ceremony::Registration,
                ChallengeOwner::User {
                    user_id: &caller.claims.user_id,
                    family_id: &caller.claims.family_id,
                },
                now,
            )?))
        })
        .await?;
    let challenge = match challenge {
        Ok(challenge) => challenge,
        Err(refusal) => return Ok(Err(refusal)),
    };
    let Some(challenge) = challenge else {
        return Ok(Err(ControlPlaneRefusal::refuse_passkey_challenge()));
    };
    let verdict = check_registration(
        &routes.verifier,
        &request.response,
        &challenge,
        relying_party,
    )
    .await?
    // The attestation must name the credential the response says it made.
    .filter(|passkey| passkey.credential_id == request.response.id);
    let provider_name = match &verdict {
        Some(passkey) => {
            read_provider_name(
                &routes.authenticator_list,
                &passkey.aaguid,
                request_id.map(|id| id.0.as_str()),
            )
            .await
        }
        None => None,
    };
    let clock = routes.clock;
    let transports = request.response.response.transports;
    caller
        .run_step(&routes.store, move |store, caller| {
            let now = clock()?;
            let user_id = &caller.claims.user_id;
            // While the first machine still owes its opening, a second credential
            // must wait for the opening before it can publish its own signed addition.
            let deferred = has_chain(store, user_id)?
                || !store
                    .query::<serde_json::Value>(
                        "SELECT 1 FROM machines WHERE user_id = ?1 UNION ALL \
                 SELECT 1 FROM authorization_requests WHERE approved_user_id = ?1 \
                 AND first_passkey_proof IS NOT NULL LIMIT 1",
                        &[SqlValue::Text(user_id.clone())],
                    )?
                    .is_empty();
            let verdict = match verdict {
                Some(key) if read_credential(store, key.credential_id.as_str())?.is_none() => {
                    Some(key)
                }
                _ => None,
            };
            let pending = if deferred {
                verdict
                    .as_ref()
                    .map(|passkey| {
                        serde_json::to_string(&PendingCredential {
                            passkey: passkey.clone(),
                            provider_name: provider_name.clone(),
                            transports: transports.clone(),
                        })
                    })
                    .transpose()
                    .map_err(AccountStoreError::from)?
            } else {
                None
            };
            if !spend_challenge(
                store,
                &challenge,
                &transaction_id,
                Ceremony::Registration,
                ChallengeOwner::User {
                    user_id,
                    family_id: &caller.claims.family_id,
                },
                now,
                pending,
            )? {
                return Ok(Err(ControlPlaneRefusal::refuse_passkey_challenge()));
            }
            let Some(passkey) = verdict else {
                return Ok(Err(ControlPlaneRefusal::refuse_passkey_verification()));
            };
            if !deferred
                && !insert_credential(
                    store,
                    user_id,
                    &passkey,
                    transports.as_ref(),
                    None,
                    provider_name.as_ref(),
                    now,
                )?
            {
                return Ok(Err(ControlPlaneRefusal::refuse_passkey_verification()));
            }
            Ok(Ok(WebAuthnRegistrationVerifyResponse {
                passkey_id: passkey.credential_id,
                public_key: passkey.public_key,
                aaguid: passkey.aaguid,
                provider_name,
            }))
        })
        .await
}
