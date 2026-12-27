//! The account's user record for passkeys and account settings: the user a signed-in caller is, or
//! the one a passkey belongs to, with the user handle their passkeys were made under. A row that
//! does not read as these types fails the read.

use axum::Json;
use axum::extract::{Extension, State};
use serde::Deserialize;
use sidekicks_contracts::account::methods::{
    AccountNameUpdateRequest, AccountNameUpdateResponse, AccountReadResponse,
};
use sidekicks_contracts::method_descriptor::EmptyPayload;
use sidekicks_contracts::session::id::UserId;
use sidekicks_contracts::webauthn::ceremony::UserHandle;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::wire::text::FreeFormText;

use super::devices::Change;
use super::{AccountRoutes, RouteOutcome, settle};
use crate::account_store::{AccountStore, AccountStoreError, SharedAccountStore, SqlValue};
use crate::server::received_json::ReceivedJson;
use crate::server::router::{AuthenticationFault, ControlPlaneRefusal, RequestId, SignedInUser};

/// One user: their id, the name a passkey is labeled with, and the user handle every passkey of
/// theirs holds, kept as the base64url text of the handle's bytes.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub(crate) struct UserRecord {
    /// The user's id.
    pub(crate) id: UserId,
    /// The account's display name.
    pub(crate) display_name: FreeFormText<{ usize::MAX }>,
    /// The user handle.
    pub(crate) identity_ref: UserHandle,
}

impl UserRecord {
    /// The signed-in account's projection on reads and the device stream.
    pub(super) fn account(self) -> AccountReadResponse {
        AccountReadResponse {
            user_id: self.id,
            display_name: self.display_name,
        }
    }
}

/// The user `user_id` names, or `None` when there is none.
pub(crate) fn read_user<S: AccountStore>(
    store: &S,
    user_id: &str,
) -> Result<Option<UserRecord>, AccountStoreError> {
    Ok(store
        .query(
            "SELECT id, display_name, identity_ref FROM users WHERE id = ?1",
            &[SqlValue::Text(user_id.to_owned())],
        )?
        .pop())
}

/// Return just the signed-in caller's id and display name. Refuse a deleted account
/// even when deletion landed between admission and the account step.
pub(super) async fn read_account<S: SharedAccountStore, V, L>(
    State(routes): State<AccountRoutes<S, V, L>>,
    request_id: Option<Extension<RequestId>>,
    caller: SignedInUser,
    ReceivedJson(EmptyPayload {}): ReceivedJson<EmptyPayload>,
) -> Result<Json<AccountReadResponse>, ControlPlaneRefusal> {
    let outcome = caller
        .run_step(
            &routes.store,
            move |store, caller| -> RouteOutcome<AccountReadResponse> {
                Ok(read_user(store, &caller.claims.user_id)?
                    .map(UserRecord::account)
                    .ok_or(ControlPlaneRefusal::Unauthenticated(
                        AuthenticationFault::TokenInvalid,
                    )))
            },
        )
        .await;
    settle(request_id.as_deref(), outcome).map(Json)
}

/// Update the caller's name in the same transaction that verifies the row still exists.
/// Leave the account id, passkey handle and recorded actions untouched.
pub(super) async fn update_name<S: SharedAccountStore, V, L>(
    State(routes): State<AccountRoutes<S, V, L>>,
    request_id: Option<Extension<RequestId>>,
    caller: SignedInUser,
    ReceivedJson(request): ReceivedJson<AccountNameUpdateRequest>,
) -> Result<Json<AccountNameUpdateResponse>, ControlPlaneRefusal> {
    let clock = routes.clock;
    let outcome = caller
        .run_update(
            &routes,
            move |store, caller, changes| -> RouteOutcome<AccountNameUpdateResponse> {
                let updated_at = WireInstant::from_timestamp(clock()?)
                    .expect("the clock reads a four-digit year");
                store.execute(
                    "UPDATE users SET display_name = ?1 WHERE id = ?2",
                    &[
                        SqlValue::Text(request.display_name.into_string()),
                        SqlValue::Text(caller.claims.user_id.clone()),
                    ],
                )?;
                changes.record(&caller.claims.user_id, Change::Refresh);
                Ok(Ok(AccountNameUpdateResponse { updated_at }))
            },
        )
        .await;
    settle(request_id.as_deref(), outcome).map(Json)
}
