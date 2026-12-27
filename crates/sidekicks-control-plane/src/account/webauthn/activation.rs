//! A passkey can sign only once its verified public key is on the account chain.
//! Check the proposed statement outside the transaction, then require the same
//! head and grant when changing the credential and publishing its statement.

use axum::Json;
use axum::extract::{Extension, State};
use serde::{Deserialize, Serialize};
use sidekicks_contracts::method_descriptor::EmptyPayload;
use sidekicks_contracts::trust_statement::{
    AccountPasskeyRemovedStatement, PlatformDescription, TrustStatement, TrustStatementHash,
};
use sidekicks_contracts::webauthn::ceremony::Transports;
use sidekicks_contracts::webauthn::credential::{
    WebAuthnCredentialActivateRequest, WebAuthnCredentialRevokeRequest,
};

use super::credential::{insert_credential, read_credential, revoke_credential};
use super::verifier::{PasskeyVerifier, RegisteredPasskey};
use crate::account::devices::Changes;
use crate::account::statement_chain::{append_verified, verify_chain};
use crate::account::{AccountRoutes, RouteOutcome, settle};
use crate::account_store::{
    AccountStore, AccountStoreError, SharedAccountStore, SqlValue, list_chain,
};
use crate::rate_limit::limiter::Clock;
use crate::server::received_json::ReceivedJson;
use crate::server::router::{ControlPlaneRefusal, RequestId, SignedInUser};

/// Attested material held only until the original registration transaction expires.
#[derive(Serialize, Deserialize)]
pub(super) struct PendingCredential {
    /// The verifier's result, never key material selected by the requester.
    pub(super) passkey: RegisteredPasskey,
    /// The provider the verifier identified when registering this key.
    pub(super) provider_name: Option<PlatformDescription>,
    /// Transports the client reported with this attestation.
    pub(super) transports: Option<Transports>,
}

#[derive(Deserialize)]
struct PendingRow {
    pending_credential: String,
}

/// Has the first machine already published the account's opening?
pub(super) fn has_chain<S: AccountStore>(store: &S, user: &str) -> Result<bool, AccountStoreError> {
    Ok(!store
        .query::<serde_json::Value>(
            "SELECT 1 FROM trust_statements WHERE user_id = ?1 LIMIT 1",
            &[SqlValue::Text(user.to_owned())],
        )?
        .is_empty())
}

/// Activate exactly the key the caller verified. An expired or spent transaction,
/// a different sign-in, a key mismatch or an invalid statement writes nothing.
pub(crate) async fn activate_passkey<S: SharedAccountStore, V: PasskeyVerifier, L>(
    State(routes): State<AccountRoutes<S, V, L>>,
    request_id: Option<Extension<RequestId>>,
    caller: SignedInUser,
    ReceivedJson(request): ReceivedJson<WebAuthnCredentialActivateRequest>,
) -> Result<Json<EmptyPayload>, ControlPlaneRefusal> {
    let outcome = apply_change(
        &routes,
        &caller,
        request_id.as_deref(),
        Change::Add(request),
    )
    .await;
    settle(request_id.as_deref(), outcome).map(Json)
}

/// Revoke only the caller's credential. Absent and foreign ids answer identically.
/// An opened chain requires its signed removal, even for the last passkey.
pub(crate) async fn revoke_passkey<S: SharedAccountStore, V: PasskeyVerifier, L>(
    State(routes): State<AccountRoutes<S, V, L>>,
    request_id: Option<Extension<RequestId>>,
    caller: SignedInUser,
    ReceivedJson(request): ReceivedJson<WebAuthnCredentialRevokeRequest>,
) -> Result<Json<EmptyPayload>, ControlPlaneRefusal> {
    let outcome = match request {
        WebAuthnCredentialRevokeRequest::Statement(statement) => {
            apply_change(
                &routes,
                &caller,
                request_id.as_deref(),
                Change::Remove(statement),
            )
            .await
        }
        WebAuthnCredentialRevokeRequest::PasskeyId(id) => {
            caller
                .run_step(&routes.store, move |store, caller| {
                    let user = &caller.claims.user_id;
                    if owns_key(store, user, id.as_str())? {
                        if has_chain(store, user)? {
                            return Ok(Err(ControlPlaneRefusal::refuse_statement()));
                        }
                        revoke_credential(store, id.as_str(), user)?;
                    }
                    Ok(Ok(EmptyPayload {}))
                })
                .await
        }
    };
    settle(request_id.as_deref(), outcome).map(Json)
}

fn owns_key<S: AccountStore>(store: &S, user: &str, id: &str) -> Result<bool, AccountStoreError> {
    Ok(read_credential(store, id)?.is_some_and(|key| key.user_id == user))
}

enum Change {
    Add(WebAuthnCredentialActivateRequest),
    Remove(AccountPasskeyRemovedStatement),
}

fn pending_key<S: AccountStore>(
    store: &S,
    caller: &SignedInUser,
    request: &WebAuthnCredentialActivateRequest,
    now: jiff::Timestamp,
) -> RouteOutcome<PendingCredential> {
    let Some(row) = store
        .query::<PendingRow>(
            "SELECT pending_credential FROM webauthn_challenges WHERE transaction_id = ?1 \
         AND user_id = ?2 AND family_id = ?3 AND expires_at > ?4 AND ceremony = 'activation'",
            &[
                SqlValue::Text(request.transaction_id.text().as_str().to_owned()),
                SqlValue::Text(caller.claims.user_id.clone()),
                SqlValue::Text(caller.claims.family_id.clone()),
                SqlValue::Integer(now.as_second()),
            ],
        )?
        .pop()
    else {
        return Ok(Err(ControlPlaneRefusal::refuse_passkey_challenge()));
    };
    let pending: PendingCredential =
        serde_json::from_str(&row.pending_credential).map_err(AccountStoreError::from)?;
    if pending.passkey.credential_id != request.statement.passkey_id
        || pending.passkey.public_key != request.statement.public_key
    {
        return Ok(Err(ControlPlaneRefusal::refuse_passkey_verification()));
    }
    Ok(Ok(pending))
}

async fn apply_change<S: SharedAccountStore, V: PasskeyVerifier, L>(
    routes: &AccountRoutes<S, V, L>,
    caller: &SignedInUser,
    request_id: Option<&RequestId>,
    change: Change,
) -> RouteOutcome<EmptyPayload> {
    let clock = routes.clock;
    let prepare = caller
        .run_step(&routes.store, move |store, caller| {
            let user = &caller.claims.user_id;
            match &change {
                Change::Add(request) => {
                    if let Err(refusal) = pending_key(store, caller, request, clock()?)? {
                        return Ok(Err(refusal));
                    }
                }
                Change::Remove(removal) => {
                    if !owns_key(store, user, removal.passkey_id.as_str())? {
                        return Ok(Ok(None));
                    }
                }
            }
            Ok(Ok(Some((change, list_chain(store, user)?))))
        })
        .await?;
    let (change, mut chain) = match prepare {
        Ok(None) => return Ok(Ok(EmptyPayload {})),
        Err(refusal) => return Ok(Err(refusal)),
        Ok(Some(prepared)) => prepared,
    };
    let settings = match routes.read_settings(request_id) {
        Ok(settings) => settings,
        Err(refusal) => return Ok(Err(refusal)),
    };
    let (statement, previous): (TrustStatement, TrustStatementHash) = match &change {
        Change::Add(request) => (
            request.statement.clone().into(),
            request.statement.previous_hash.clone(),
        ),
        Change::Remove(removal) => (removal.clone().into(), removal.previous_hash.clone()),
    };
    chain.push(statement.clone());
    if !verify_chain(&routes.verifier, &settings, &chain).await? {
        return Ok(Err(ControlPlaneRefusal::refuse_statement()));
    }
    caller
        .run_update(routes, move |store, caller, changes| {
            commit_change(store, changes, caller, change, statement, previous, clock)
        })
        .await
}

// The verifier ran outside the transaction. Check the head, the credential and any
// pending transaction once more before making both changes in the same writer step.
fn commit_change<S: AccountStore>(
    store: &S,
    changes: &mut Changes,
    caller: &SignedInUser,
    change: Change,
    statement: TrustStatement,
    previous: TrustStatementHash,
    clock: Clock,
) -> RouteOutcome<EmptyPayload> {
    let user = &caller.claims.user_id;
    if let Change::Remove(removal) = &change
        && !owns_key(store, user, removal.passkey_id.as_str())?
    {
        return Ok(Ok(EmptyPayload {}));
    }
    let current = store.query::<serde_json::Value>(
        "SELECT 1 FROM trust_statements WHERE user_id = ?1 AND statement_hash = ?2 \
         AND NOT EXISTS (SELECT 1 FROM trust_statements \
                         WHERE user_id = ?1 AND previous_hash = ?2)",
        &[
            SqlValue::Text(user.clone()),
            SqlValue::Text(previous.as_str().to_owned()),
        ],
    )?;
    if current.is_empty() {
        return Ok(Err(ControlPlaneRefusal::refuse_statement()));
    }
    match change {
        Change::Add(request) => {
            let now = clock()?;
            let pending = match pending_key(store, caller, &request, now)? {
                Ok(key) => key,
                Err(refusal) => return Ok(Err(refusal)),
            };
            if !insert_credential(
                store,
                user,
                &pending.passkey,
                pending.transports.as_ref(),
                None,
                pending.provider_name.as_ref(),
                now,
            )? {
                return Ok(Err(ControlPlaneRefusal::refuse_passkey_verification()));
            }
            store.execute(
                "DELETE FROM webauthn_challenges WHERE transaction_id = ?1",
                &[SqlValue::Text(
                    request.transaction_id.text().as_str().to_owned(),
                )],
            )?;
        }
        Change::Remove(removal) => revoke_credential(store, removal.passkey_id.as_str(), user)?,
    }
    append_verified(store, changes, user, Some(previous), &[statement])?;
    Ok(Ok(EmptyPayload {}))
}
