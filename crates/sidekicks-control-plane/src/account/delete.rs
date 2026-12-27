//! The account's delete: every row that names the user removed in one step, table by table, since
//! most references carry no cascade, its live sign-ins among them. `revoked_jtis` keeps its rows
//! with the user nulled by its own reference; the signed-in check and the trade refuse a token
//! whose account is gone.

use axum::Json;
use axum::extract::{Extension, State};
use sidekicks_contracts::method_descriptor::EmptyPayload;

use crate::account::devices::Change;
use crate::account::{AccountRoutes, settle};
use crate::account_store::{AccountStore, AccountStoreError, SharedAccountStore, SqlValue};
use crate::server::received_json::ReceivedJson;
use crate::server::router::{ControlPlaneRefusal, RequestId, SignedInUser};

/// Every table whose rows name a user by `user_id`, in the order they are deleted: each before
/// the rows it references.
const USER_TABLES: [&str; 7] = [
    "webauthn_challenges",
    "webauthn_credentials",
    "trust_statements",
    "devices",
    "machines",
    "revoked_token_families",
    "refresh_token_families",
];

/// Deletes the signed-in caller's account. A second call is refused as signed out, since the
/// signed-in check refuses a token whose account is gone.
pub(crate) async fn delete_account<S, V, L>(
    State(routes): State<AccountRoutes<S, V, L>>,
    request_id: Option<Extension<RequestId>>,
    caller: SignedInUser,
    ReceivedJson(EmptyPayload {}): ReceivedJson<EmptyPayload>,
) -> Result<Json<EmptyPayload>, ControlPlaneRefusal>
where
    S: SharedAccountStore,
{
    let outcome = caller
        .run_update(&routes, |store, caller, changes| {
            erase_user(store, &caller.claims.user_id)?;
            changes.record(&caller.claims.user_id, Change::AccountEnded);
            Ok(Ok(()))
        })
        .await;
    settle(request_id.as_deref(), outcome)?;
    Ok(Json(EmptyPayload {}))
}

// All access, refresh and queued signed operations consult these same family rows.
// Removing the rows in the account step ends every grant, including after restart.
fn erase_user<S: AccountStore>(store: &S, user_id: &str) -> Result<(), AccountStoreError> {
    let user = SqlValue::Text(user_id.to_owned());
    store.execute(
        "DELETE FROM authorization_requests WHERE approved_user_id = ?1",
        std::slice::from_ref(&user),
    )?;
    for table in USER_TABLES {
        store.execute(
            &format!("DELETE FROM {table} WHERE user_id = ?1"),
            std::slice::from_ref(&user),
        )?;
    }
    store.execute("DELETE FROM users WHERE id = ?1", &[user])?;
    Ok(())
}
