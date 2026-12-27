//! A browser approves one pushed request. Verification awaits outside SQLite, then the
//! transaction spends the challenges even on refusal. Only the code grant issues tokens.

use axum::Json;
use axum::extract::{Extension, State};
use axum::http::{HeaderMap, HeaderValue};
use axum::response::{IntoResponse, Redirect, Response};
use jiff::Timestamp;
use schemars::JsonSchema;
use serde::Deserialize;
use sidekicks_contracts::account::oauth::{OAuth32ByteValue, OAuthFirstPasskey, OAuthRequestUri};
use sidekicks_contracts::trust::canonical::bound_challenge;
use sidekicks_contracts::trust_statement::{
    MachineAddedStatement, PasskeyPublicKey, PlatformDescription, TrustStatementSignature,
    UnsignedMachineAddedStatement,
};
use sidekicks_contracts::web_address::WebAddress;
use sidekicks_contracts::webauthn::ceremony::{
    AuthenticationResponse, SignInPageAccountCreationRequest, SignInPageApprovalRequest,
    SignInPageRedirect, WebAuthnTransactionId,
};
use sidekicks_contracts::wire::True;
use sidekicks_contracts::wire::base64::Base64UrlText;
use sidekicks_contracts::wire::id::mint_uuid_v7;

use crate::account::oauth::pending::{Action, PendingRequest};
use crate::account::oauth::refusal::add_no_store;
use crate::account::settings::AccountSettings;
use crate::account::webauthn::authentication::{PasskeyHolder, check_assertion, read_holder};
use crate::account::webauthn::authenticator_list::{AuthenticatorList, read_provider_name};
use crate::account::webauthn::challenge::{
    Ceremony, ChallengeOwner, consume_challenge, read_challenge, read_random_bytes,
};
use crate::account::webauthn::credential::{advance_counter, insert_credential};
use crate::account::webauthn::verifier::{
    PasskeyVerifier, RegisteredPasskey, RelyingParty, StoredPasskey, check_authentication,
    check_registration,
};
use crate::account::{AccountRouteError, AccountRoutes, RouteOutcome, settle};
use crate::account_store::{AccountStore, AccountStoreError, SharedAccountStore, SqlValue};
use crate::server::received_json::ReceivedJson;
use crate::server::router::{ControlPlaneRefusal, RequestId};

/// The lifetime of a code from the instant of approval.
const CODE_LIFETIME_SECONDS: i64 = 60;

/// The browser's three explicit acts. The machine and return address always come from storage.
#[derive(Deserialize, JsonSchema, garde::Validate)]
#[serde(untagged)]
pub(crate) enum Decision {
    /// Make an account with a new credential and its first assertion.
    Create(#[garde(dive)] Box<SignInPageAccountCreationRequest>),
    /// Approve with an existing passkey.
    Approve(#[garde(dive)] Box<SignInPageApprovalRequest>),
    /// End the attempt without granting a code.
    Decline(#[garde(dive)] Decline),
}

/// A decline names only the request being declined.
#[derive(Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub(crate) struct Decline {
    request_uri: OAuthRequestUri,
    #[serde(rename = "decline")]
    _decline: True,
}

struct Transaction {
    id: WebAuthnTransactionId,
    ceremony: Ceremony,
    challenge: Option<String>,
}

struct Approval {
    user_id: String,
    counter: u32,
    first: Option<OAuthFirstPasskey>,
    machine: Option<MachineAddedStatement>,
}

impl Decision {
    fn uri(&self) -> &OAuthRequestUri {
        match self {
            Self::Create(request) => &request.request_uri,
            Self::Approve(request) => &request.request_uri,
            Self::Decline(request) => &request.request_uri,
        }
    }
}

impl Transaction {
    fn read<S: AccountStore>(
        store: &S,
        uri: &OAuthRequestUri,
        id: WebAuthnTransactionId,
        ceremony: Ceremony,
        now: Timestamp,
    ) -> Result<Self, AccountStoreError> {
        let challenge = read_challenge(store, &id, ceremony, ChallengeOwner::Page(uri), now)?;
        Ok(Self {
            id,
            ceremony,
            challenge,
        })
    }

    fn consume<S: AccountStore>(
        &self,
        store: &S,
        uri: &OAuthRequestUri,
        now: Timestamp,
    ) -> Result<bool, AccountStoreError> {
        let Some(challenge) = &self.challenge else {
            return Ok(false);
        };
        consume_challenge(
            store,
            challenge,
            &self.id,
            self.ceremony,
            ChallengeOwner::Page(uri),
            now,
        )
    }
}

/// Answers a decline with a redirect, an approval with its navigation target and an
/// unrecognized or expired request with no return address.
pub(crate) async fn authorize<S: SharedAccountStore, V: PasskeyVerifier, L: AuthenticatorList>(
    State(routes): State<AccountRoutes<S, V, L>>,
    request_id: Option<Extension<RequestId>>,
    mut headers: HeaderMap,
    ReceivedJson(decision): ReceivedJson<Decision>,
) -> Result<Response, ControlPlaneRefusal> {
    let request_id = request_id.map(|Extension(id)| id);
    let settings = routes.read_settings(request_id.as_ref())?;
    let issuer = settings.origin_text.clone();
    let shown = headers
        .remove("x-sidekicks-sign-in-action")
        .ok_or_else(ControlPlaneRefusal::refuse_expired_request)?;
    let now = (routes.clock)().map_err(|error| {
        ControlPlaneRefusal::refuse_internal_failure(request_id.as_ref(), &error)
    })?;
    let outcome = if let Decision::Decline(decline) = decision {
        routes
            .store
            .run_step(move |store: &S::Store| -> RouteOutcome<Response> {
                let Some(row) = PendingRequest::read(store, &decline.request_uri, now)? else {
                    return Ok(Err(ControlPlaneRefusal::refuse_expired_request()));
                };
                if shown != row.action().as_ref() {
                    return Ok(Err(ControlPlaneRefusal::refuse_expired_request()));
                }
                store.execute(
                    "DELETE FROM authorization_requests WHERE request_uri = ?1",
                    &[SqlValue::Text(decline.request_uri.as_str().to_owned())],
                )?;
                Ok(Ok(Redirect::to(
                    row.redirect(issuer.as_str(), None).as_str(),
                )
                .into_response()))
            })
            .await
    } else {
        approve(
            &routes,
            &settings,
            request_id.as_ref(),
            decision,
            shown,
            now,
        )
        .await
    };
    let mut response = settle(request_id.as_ref(), outcome)?;
    add_no_store(&mut response);
    Ok(response)
}

async fn approve<S: SharedAccountStore, V: PasskeyVerifier, L: AuthenticatorList>(
    routes: &AccountRoutes<S, V, L>,
    settings: &AccountSettings,
    request_id: Option<&RequestId>,
    decision: Decision,
    shown: HeaderValue,
    now: Timestamp,
) -> RouteOutcome<Response> {
    let read = routes
        .store
        .run_step(move |store: &S::Store| {
            let uri = decision.uri();
            let row = PendingRequest::read(store, uri, now)?;
            let (id, registration, holder) = match &decision {
                Decision::Create(request) => (
                    request.authentication_transaction_id,
                    Some(Transaction::read(
                        store,
                        uri,
                        request.registration_transaction_id,
                        Ceremony::Registration,
                        now,
                    )?),
                    None,
                ),
                Decision::Approve(request) => (
                    request.transaction_id,
                    None,
                    read_holder(store, request.response.id.as_str())?,
                ),
                Decision::Decline(_) => unreachable!("declines never start verification"),
            };
            let authentication = Transaction::read(store, uri, id, Ceremony::Authentication, now)?;
            Ok::<_, AccountStoreError>((decision, row, registration, authentication, holder))
        })
        .await?;
    let (decision, row, registration, authentication, holder) = read;
    // A credential id can be revoked and registered with a different key while verification awaits.
    let checked_key = holder
        .as_ref()
        .map(|holder| holder.credential.public_key.clone());
    let verified = match (&decision, row.as_ref(), authentication.challenge.as_deref()) {
        (Decision::Create(request), Some(row), Some(challenge))
            if row.action() == Action::Create =>
        {
            if let Some(attestation) = registration
                .as_ref()
                .and_then(|leg| leg.challenge.as_deref())
            {
                verify_creation(
                    routes,
                    settings,
                    request_id,
                    row,
                    request,
                    attestation,
                    challenge,
                )
                .await
            } else {
                Ok(None)
            }
        }
        (Decision::Approve(request), Some(row), Some(challenge)) if row.user_id.is_some() => {
            verify_sign_in(
                routes,
                settings,
                request_id,
                row,
                &request.response,
                challenge,
                holder,
            )
            .await
        }
        _ => Ok(None),
    }
    .map_err(|error| ControlPlaneRefusal::refuse_internal_failure(request_id, &error));

    let issuer = settings.origin_text.clone();
    let now = (routes.clock)()?;
    routes
        .store
        .run_step(move |store: &S::Store| -> RouteOutcome<Response> {
            let uri = decision.uri();
            let authenticated = authentication.consume(store, uri, now)?;
            let registered = match registration {
                Some(leg) => leg.consume(store, uri, now)?,
                None => true,
            };
            let Some(current) = PendingRequest::read(store, uri, now)? else {
                return Ok(Err(ControlPlaneRefusal::refuse_expired_request()));
            };
            // A second sign-in can turn an addition into a replacement while the tab is open.
            if shown != current.action().as_ref() {
                return Ok(Err(ControlPlaneRefusal::refuse_expired_request()));
            }
            if !authenticated || !registered {
                return Ok(Err(ControlPlaneRefusal::refuse_passkey_challenge()));
            }
            let refused = || Ok(Err(ControlPlaneRefusal::refuse_passkey_verification()));
            let approval = match verified {
                Ok(Some(approval)) => approval,
                Ok(None) => return refused(),
                Err(refusal) => return Ok(Err(refusal)),
            };
            if row.is_none_or(|row| {
                row.action() != current.action() || row.user_id != current.user_id
            }) {
                return refused();
            }
            let user = &approval.user_id;
            let credential_id = match &decision {
                Decision::Create(request) => {
                    let (Some(handle), Some(name), Some(proof)) = (
                        &current.pending_identity_ref,
                        &current.pending_display_name,
                        &approval.first,
                    ) else {
                        return refused();
                    };
                    store.execute(
                        "INSERT INTO users (id, display_name, identity_ref, created_at) \
                         VALUES (?1, ?2, ?3, ?4)",
                        &[
                            SqlValue::Text(user.clone()),
                            SqlValue::Text(name.as_str().to_owned()),
                            SqlValue::Text(handle.as_str().to_owned()),
                            SqlValue::Integer(now.as_second()),
                        ],
                    )?;
                    let passkey = RegisteredPasskey {
                        credential_id: proof.passkey_id.clone(),
                        public_key: proof.public_key.clone(),
                        aaguid: proof.aaguid.clone(),
                        counter: approval.counter,
                    };
                    let inserted = insert_credential(
                        store,
                        user,
                        &passkey,
                        request.attestation.response.transports.as_ref(),
                        Some(&proof.browser),
                        now,
                    )?;
                    if !inserted {
                        store.execute(
                            "DELETE FROM users WHERE id = ?1",
                            &[SqlValue::Text(user.clone())],
                        )?;
                        return refused();
                    }
                    &proof.passkey_id
                }
                Decision::Approve(request) => {
                    let Some(key) = checked_key else {
                        return refused();
                    };
                    if !advance_counter(
                        store,
                        request.response.id.as_str(),
                        user,
                        &key,
                        approval.counter,
                        now,
                    )? {
                        return refused();
                    }
                    &request.response.id
                }
                Decision::Decline(_) => unreachable!("declines never start verification"),
            };
            let code = OAuth32ByteValue::encode(&read_random_bytes()?)
                .expect("32 bytes are 43 characters");
            store.execute(
                "UPDATE authorization_requests SET approved_user_id = ?2, authorization_code = ?3, \
                 code_expires_at = ?4, first_passkey_proof = ?5, machine_added = ?6, \
                 approved_credential_id = ?7, \
                 approved_prior_key = (SELECT public_key FROM machines \
                     WHERE machine_id = authorization_requests.machine_id AND user_id = ?2), \
                 pending_identity_ref = NULL, pending_display_name = NULL, \
                 pending_credential = NULL, challenge_nonce = NULL WHERE request_uri = ?1",
                &[
                    SqlValue::Text(uri.as_str().to_owned()),
                    SqlValue::Text(approval.user_id),
                    SqlValue::Text(code.as_str().to_owned()),
                    SqlValue::Integer(now.as_second() + CODE_LIFETIME_SECONDS),
                    approval
                        .first
                        .as_ref()
                        .map(serde_json::to_string)
                        .transpose()
                        .map_err(AccountStoreError::from)?
                        .map_or(SqlValue::Null, SqlValue::Text),
                    approval
                        .machine
                        .as_ref()
                        .map(serde_json::to_string)
                        .transpose()
                        .map_err(AccountStoreError::from)?
                        .map_or(SqlValue::Null, SqlValue::Text),
                    SqlValue::Text(credential_id.as_str().to_owned()),
                ],
            )?;
            let target = current.redirect(issuer.as_str(), Some(code.as_str()));
            Ok(Ok(Json(SignInPageRedirect {
                redirect_to: WebAddress::new(target.as_str())
                    .expect("the return is an admitted URL"),
            })
            .into_response()))
        })
        .await
}

async fn verify_creation<S, V: PasskeyVerifier, L: AuthenticatorList>(
    routes: &AccountRoutes<S, V, L>,
    settings: &AccountSettings,
    request_id: Option<&RequestId>,
    row: &PendingRequest,
    request: &SignInPageAccountCreationRequest,
    registration: &str,
    authentication: &str,
) -> Result<Option<Approval>, AccountRouteError> {
    let (Some(nonce), Some(handle), Some(credential)) = (
        &row.challenge_nonce,
        &row.pending_identity_ref,
        &row.pending_credential,
    ) else {
        return Ok(None);
    };
    let attestation = &request.attestation;
    let assertion = &request.assertion;
    if attestation.id != *credential
        || attestation.raw_id != *credential
        || assertion.id != *credential
        || assertion.raw_id != *credential
        || assertion.response.user_handle.as_ref() != Some(handle)
        || bound_challenge(&nonce.decode(), &row.code_challenge.decode()).as_str() != authentication
    {
        return Ok(None);
    }
    let relying_party = RelyingParty {
        id: settings.relying_party_id.as_str(),
        origins: &settings.relying_party_origins,
    };
    let Some(passkey) =
        check_registration(&routes.verifier, attestation, registration, relying_party)
            .await?
            .filter(|passkey| passkey.credential_id == *credential)
    else {
        return Ok(None);
    };
    let stored = StoredPasskey {
        credential_id: credential.as_str(),
        public_key: passkey.public_key.cose_key.as_str(),
        counter: passkey.counter,
    };
    let Some(verified) = check_authentication(
        &routes.verifier,
        assertion,
        authentication,
        relying_party,
        stored,
    )
    .await?
    else {
        return Ok(None);
    };
    let provider_name = read_provider_name(
        &routes.authenticator_list,
        &passkey.aaguid,
        request_id.map(|id| id.0.as_str()),
    )
    .await;
    Ok(Some(Approval {
        user_id: mint_uuid_v7().to_string(),
        counter: verified.new_counter,
        first: Some(OAuthFirstPasskey {
            passkey_id: passkey.credential_id,
            public_key: passkey.public_key,
            aaguid: passkey.aaguid,
            provider_name,
            browser: request.browser.clone(),
            assertion: assertion.response.clone(),
            challenge_nonce: nonce.clone(),
        }),
        machine: None,
    }))
}

async fn verify_sign_in<S, V: PasskeyVerifier, L: AuthenticatorList>(
    routes: &AccountRoutes<S, V, L>,
    settings: &AccountSettings,
    request_id: Option<&RequestId>,
    row: &PendingRequest,
    response: &AuthenticationResponse,
    challenge: &str,
    holder: Option<PasskeyHolder>,
) -> Result<Option<Approval>, AccountRouteError> {
    let Some((assertion, holder)) =
        check_assertion(&routes.verifier, settings, response, challenge, holder).await?
    else {
        return Ok(None);
    };
    let credential = holder.credential;
    if row.user_id.as_ref() != Some(&credential.user_id) || row.pending_credential.is_some() {
        return Ok(None);
    }
    let mut approval = Approval {
        user_id: credential.user_id,
        counter: assertion.new_counter,
        first: None,
        machine: None,
    };
    let Some(nonce) = &row.challenge_nonce else {
        return Ok((row.action() == Action::SignIn).then_some(approval));
    };
    let answer = &response.response;
    if let Some(statement) = &row.machine_added {
        let statement: UnsignedMachineAddedStatement =
            serde_json::from_str(statement).map_err(AccountStoreError::from)?;
        let (Some(authenticator_data), Some(client_data_json), Some(signature)) = (
            Base64UrlText::encode(&answer.authenticator_data.decode()),
            Base64UrlText::encode(&answer.client_data_json.decode()),
            Base64UrlText::encode(&answer.signature.decode()),
        ) else {
            return Ok(None);
        };
        approval.machine = Some(statement.sign(TrustStatementSignature::Passkey {
            passkey_id: response.id.clone(),
            authenticator_data,
            client_data_json,
            signature,
            challenge_nonce: nonce.clone(),
        }));
    } else {
        if bound_challenge(&nonce.decode(), &row.code_challenge.decode()).as_str() != challenge {
            return Ok(None);
        }
        let provider_name = read_provider_name(
            &routes.authenticator_list,
            &credential.aaguid,
            request_id.map(|id| id.0.as_str()),
        )
        .await;
        approval.first = Some(OAuthFirstPasskey {
            passkey_id: response.id.clone(),
            public_key: PasskeyPublicKey {
                cose_algorithm: credential.cose_algorithm,
                cose_key: Base64UrlText::encode(&credential.public_key)
                    .expect("the verifier recorded a bounded COSE key"),
            },
            aaguid: credential.aaguid,
            provider_name,
            browser: credential.browser.unwrap_or_else(|| {
                PlatformDescription::new("Browser".to_owned()).expect("a nonempty name")
            }),
            assertion: answer.clone(),
            challenge_nonce: nonce.clone(),
        });
    }
    Ok(Some(approval))
}
