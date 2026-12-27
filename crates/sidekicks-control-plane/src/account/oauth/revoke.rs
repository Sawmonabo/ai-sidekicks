//! The revoke (RFC 7009): a refresh token that opens ends its family; an access token that
//! verifies is listed in `revoked_jtis`; anything else still answers 200 (§2.2). No proof is
//! asked, since at sign-out the service's key may already be gone.

use axum::extract::{Extension, State};
use axum::response::{IntoResponse, Response};
use jiff::{SignedDuration, Timestamp};
use sidekicks_contracts::account::oauth::OAuthRevokeRequest;
use sidekicks_contracts::webauthn::ceremony::ACCESS_TOKEN_LIFETIME_SECONDS;

use crate::account::AccountRoutes;
use crate::account::devices::Change;
use crate::account::oauth::refusal::{OAuthForm, OAuthRefusal, add_no_store};
use crate::account::token::issuer::{AccessClaims, open_refresh_token, verify_access_token};
use crate::account::token::refresh_family::{FamilyRevokeReason, revoke_family};
use crate::account_store::{AccountStore, AccountStoreError, SharedAccountStore, SqlValue};
use crate::server::router::RequestId;

/// Revokes the token the form names, whichever kind it is; the hint is not needed to tell them
/// apart, so it is not read.
pub(crate) async fn revoke_token<S, V, L>(
    State(routes): State<AccountRoutes<S, V, L>>,
    request_id: Option<Extension<RequestId>>,
    OAuthForm(form): OAuthForm<OAuthRevokeRequest>,
) -> Result<Response, OAuthRefusal>
where
    S: SharedAccountStore,
{
    let request_id = request_id.map(|Extension(request_id)| request_id);
    let settings = routes
        .read_settings(request_id.as_ref())
        .map_err(OAuthRefusal::ControlPlane)?;
    let token = form.token.as_str();
    let now = (routes.clock)()
        .map_err(|error| OAuthRefusal::refuse_internal_failure(request_id.as_ref(), &error))?;
    let revoked = if let Ok(refresh) = open_refresh_token(&settings.token_keys, token) {
        routes
            .run_update(move |store, changes| {
                revoke_family(
                    store,
                    changes,
                    &refresh.family_id,
                    FamilyRevokeReason::SignOut,
                    now,
                )
            })
            .await
    } else if let Ok(access) = verify_access_token(&settings.token_keys, token) {
        routes
            .run_update(move |store, changes| {
                revoke_access_token(store, &access, now)?;
                changes.record(&access.user_id, Change::TokenEnded(access.jti));
                Ok(())
            })
            .await
    } else {
        Ok(())
    };
    revoked.map_err(|error| OAuthRefusal::refuse_internal_failure(request_id.as_ref(), &error))?;
    let mut response = ().into_response();
    add_no_store(&mut response);
    Ok(response)
}

// Lists the access token's `jti` until it would have expired, first dropping the rows whose time
// has passed; an account already gone is kept as no account.
fn revoke_access_token<S: AccountStore>(
    store: &S,
    access: &AccessClaims,
    now: Timestamp,
) -> Result<(), AccountStoreError> {
    let lifetime = SignedDuration::from_secs(i64::from(ACCESS_TOKEN_LIFETIME_SECONDS));
    store.execute(
        "DELETE FROM revoked_jtis WHERE expires_at < ?1",
        &[SqlValue::Integer(now.as_second())],
    )?;
    store.execute(
        "INSERT INTO revoked_jtis (jti, user_id, family_id, revoked_at, reason, expires_at) \
         VALUES (?1, (SELECT id FROM users WHERE id = ?2), ?3, ?4, ?5, ?6) \
         ON CONFLICT(jti) DO NOTHING",
        &[
            SqlValue::Text(access.jti.clone()),
            SqlValue::Text(access.user_id.clone()),
            SqlValue::Text(access.family_id.clone()),
            SqlValue::Integer(now.as_second()),
            SqlValue::Text(FamilyRevokeReason::SignOut.as_str().to_owned()),
            SqlValue::Integer(now.as_second() + lifetime.as_secs()),
        ],
    )
}
