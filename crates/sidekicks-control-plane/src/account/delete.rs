//! The account's delete: every row that names the user removed in one step, table by table, since
//! most references carry no cascade, its live sign-ins among them. `revoked_jtis` keeps its rows
//! with the user nulled by its own reference; the signed-in check and the trade refuse a token
//! whose account is gone.

use axum::Json;
use axum::extract::{Extension, State};
use serde::Deserialize;
use sidekicks_contracts::method_descriptor::EmptyPayload;

use crate::account::AccountRoutes;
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
    let request_id = request_id.map(|Extension(request_id)| request_id);
    let SignedInUser { user_id } = caller;
    // The families this delete ended, for the streams open under them.
    let _ended_family_ids = routes
        .store
        .run_step(move |store| erase_user(store, &user_id))
        .await
        .map_err(|error| {
            ControlPlaneRefusal::refuse_internal_failure(request_id.as_ref(), &error)
        })?;
    Ok(Json(EmptyPayload {}))
}

// Deletes every row that names `user_id`, its live families among them, and the user's own row;
// answers the families it ended.
fn erase_user<S: AccountStore>(store: &S, user_id: &str) -> Result<Vec<String>, AccountStoreError> {
    #[derive(Deserialize)]
    struct Family {
        family_id: String,
    }

    let user = SqlValue::Text(user_id.to_owned());
    let families: Vec<Family> = store.query(
        "SELECT family_id FROM refresh_token_families WHERE user_id = ?1",
        std::slice::from_ref(&user),
    )?;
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
    Ok(families
        .into_iter()
        .map(|Family { family_id }| family_id)
        .collect())
}
