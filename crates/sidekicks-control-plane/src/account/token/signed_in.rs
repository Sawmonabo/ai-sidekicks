//! The signed-in check every signed-in route runs: the access token in `Authorization: DPoP`,
//! the resource-request `DPoP` proof beside it bound to the same key, the token not revoked and the
//! proof's single use spent, all before the route reads anything.

use std::future::Future;

use axum::http::HeaderMap;
use axum::http::header::AUTHORIZATION;
use axum::http::request::Parts;
use jiff::Timestamp;
use sidekicks_contracts::dpop::DPOP_AUTHORIZATION_SCHEME;

use super::refresh_family::{LiveFamily, live_family};
use crate::account::devices::Changes;
use crate::account::token::dpop_proof::{
    CheckedProof, ProofForm, check_dpop_proof, record_proof_jti,
};
use crate::account::token::issuer::{AccessClaims, TokenRefusal, verify_access_token};
use crate::account::{AccountRoutes, RouteOutcome};
use crate::account_store::{AccountStore, AccountStoreError, SharedAccountStore};
use crate::server::router::{
    AuthenticationFault, ControlPlaneRefusal, RequestId, SignedInCheck, SignedInUser,
};

impl<S: SharedAccountStore, V, L> SignedInCheck for AccountRoutes<S, V, L> {
    fn check_signed_in(
        &self,
        parts: &Parts,
    ) -> impl Future<Output = Result<SignedInUser, ControlPlaneRefusal>> + Send {
        let request_id = parts.extensions.get::<RequestId>().cloned();
        let checked = self.check_token_and_proof(parts, request_id.as_ref());
        let store = self.store.clone();
        async move {
            let (claims, proof, now) = checked?;
            store
                .run_step(move |store| {
                    let Some(family) = access_family(store, &claims)? else {
                        return Ok(Err(AuthenticationFault::TokenInvalid));
                    };
                    if !record_proof_jti(store, &proof, now)? {
                        return Ok(Err(AuthenticationFault::ProofInvalid));
                    }
                    Ok::<_, AccountStoreError>(Ok(SignedInUser {
                        claims,
                        machine_id: family.machine_id,
                        device_id: family.device_id,
                    }))
                })
                .await
                .map_err(|error| {
                    ControlPlaneRefusal::refuse_internal_failure(request_id.as_ref(), &error)
                })?
                .map_err(ControlPlaneRefusal::Unauthenticated)
        }
    }
}

impl<S, V, L> AccountRoutes<S, V, L> {
    // The checks that read only the request: the token's signature and claims, and the proof
    // under the token's key, with the time they were made at.
    fn check_token_and_proof(
        &self,
        parts: &Parts,
        request_id: Option<&RequestId>,
    ) -> Result<(AccessClaims, CheckedProof, Timestamp), ControlPlaneRefusal> {
        let refuse = |fault| ControlPlaneRefusal::Unauthenticated(fault);
        let settings = self.read_settings(request_id)?;
        let token = read_dpop_token(&parts.headers).ok_or(refuse(AuthenticationFault::NoToken))?;
        let claims =
            verify_access_token(&settings.token_keys, token).map_err(|refusal| match refusal {
                TokenRefusal::Expired => refuse(AuthenticationFault::TokenExpired),
                TokenRefusal::Invalid => refuse(AuthenticationFault::TokenInvalid),
            })?;
        let now = (self.clock)()
            .map_err(|error| ControlPlaneRefusal::refuse_internal_failure(request_id, &error))?;
        let mut target = settings.origin.clone();
        target.set_path(parts.uri.path());
        let form = ProofForm::ResourceRequest {
            access_token: token,
        };
        let proof = check_dpop_proof(&parts.headers, &parts.method, &target, now, form)
            .map_err(|_fault| refuse(AuthenticationFault::ProofInvalid))?;
        if proof.jkt != claims.jkt {
            return Err(refuse(AuthenticationFault::KeyMismatch));
        }
        Ok((claims, proof, now))
    }
}

// The token of the one `Authorization` header whose scheme is `DPoP`, in any letter case.
fn read_dpop_token(headers: &HeaderMap) -> Option<&str> {
    let mut values = headers.get_all(AUTHORIZATION).iter();
    let (Some(value), None) = (values.next(), values.next()) else {
        return None;
    };
    let (scheme, token) = value.to_str().ok()?.split_once(' ')?;
    let token = token.trim();
    (scheme.eq_ignore_ascii_case(DPOP_AUTHORIZATION_SCHEME) && !token.is_empty()).then_some(token)
}

fn access_family<S: AccountStore>(
    store: &S,
    claims: &AccessClaims,
) -> Result<Option<LiveFamily>, AccountStoreError> {
    live_family(
        store,
        &claims.family_id,
        &claims.user_id,
        &claims.jkt,
        Some(&claims.jti),
    )
}

impl SignedInUser {
    /// Check the exact sign-in again inside the step that uses it. A route may have
    /// waited for a body or a verifier since admission. Never spend the proof twice.
    pub(in crate::account) fn authorized<S: AccountStore>(
        &self,
        store: &S,
    ) -> Result<bool, AccountStoreError> {
        Ok(access_family(store, &self.claims)?.is_some_and(|family| {
            family.machine_id == self.machine_id && family.device_id == self.device_id
        }))
    }

    /// Run a signed-in account operation only while its grant remains live in this
    /// transaction. An ended grant returns a refusal. A store error aborts the step.
    pub(in crate::account) async fn run_step<S: SharedAccountStore, T: Send + 'static>(
        &self,
        store: &S,
        action: impl FnOnce(&S::Store, &Self) -> RouteOutcome<T> + Send + 'static,
    ) -> RouteOutcome<T> {
        let caller = self.clone();
        store
            .run_step(move |store| caller.with_grant(store, || action(store, &caller)))
            .await
    }

    /// A signed-in step whose changes reach listeners only after commit. Ended grants
    /// give the same refusal as a read and a storage failure rolls back the step.
    pub(in crate::account) fn run_update<S: SharedAccountStore, V, L, T: Send + 'static>(
        &self,
        routes: &AccountRoutes<S, V, L>,
        action: impl FnOnce(&S::Store, &Self, &mut Changes) -> RouteOutcome<T> + Send + 'static,
    ) -> impl Future<Output = RouteOutcome<T>> + Send {
        let caller = self.clone();
        let clock = routes.clock;
        routes.run_update(move |store, changes| {
            caller.with_grant(store, || {
                if clock()? >= caller.claims.expires_at {
                    return Ok(Err(ControlPlaneRefusal::Unauthenticated(
                        AuthenticationFault::TokenExpired,
                    )));
                }
                action(store, &caller, changes)
            })
        })
    }

    fn with_grant<S: AccountStore, T>(
        &self,
        store: &S,
        action: impl FnOnce() -> RouteOutcome<T>,
    ) -> RouteOutcome<T> {
        if !self.authorized(store)? {
            return Ok(Err(ControlPlaneRefusal::Unauthenticated(
                AuthenticationFault::TokenInvalid,
            )));
        }
        action()
    }
}
