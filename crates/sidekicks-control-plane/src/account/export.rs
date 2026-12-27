//! A single snapshot of the signed-in user's public account records.
//! Connection state, push addresses and credential material stay out of it.

use axum::Json;
use axum::extract::{Extension, State};
use sidekicks_contracts::account::methods::{
    AccountExportResponse, AccountRecord, ExportedPasskey,
};
use sidekicks_contracts::method_descriptor::EmptyPayload;

use super::records::{Machine, read_devices, read_machines};
use super::{AccountRoutes, RouteOutcome, settle};
use crate::account_store::{AccountStore, SharedAccountStore, SqlValue};
use crate::server::received_json::ReceivedJson;
use crate::server::router::{AuthenticationFault, ControlPlaneRefusal, RequestId, SignedInUser};

const ACCOUNT_SQL: &str = "SELECT id AS userId, display_name AS displayName, \
     strftime('%Y-%m-%dT%H:%M:%fZ', created_at, 'unixepoch') AS createdAt \
     FROM users WHERE id = ?1";

const PASSKEYS_SQL: &str = "SELECT credential_id AS credentialId, provider_name AS providerName, \
     strftime('%Y-%m-%dT%H:%M:%fZ', registered_at, 'unixepoch') AS registeredAt, \
     strftime('%Y-%m-%dT%H:%M:%fZ', last_used_at, 'unixepoch') AS lastUsedAt \
     FROM webauthn_credentials WHERE user_id = ?1 ORDER BY registered_at, credential_id";

/// Read only rows owned by the grant verified in this step, including revoked devices.
pub(super) async fn export_account<S: SharedAccountStore, V, L>(
    State(routes): State<AccountRoutes<S, V, L>>,
    request_id: Option<Extension<RequestId>>,
    caller: SignedInUser,
    ReceivedJson(EmptyPayload {}): ReceivedJson<EmptyPayload>,
) -> Result<Json<AccountExportResponse>, ControlPlaneRefusal> {
    let outcome = caller
        .run_step(
            &routes.store,
            |store, caller| -> RouteOutcome<AccountExportResponse> {
                let user = [SqlValue::Text(caller.claims.user_id.clone())];
                let Some(account) = store.query::<AccountRecord>(ACCOUNT_SQL, &user)?.pop() else {
                    return Ok(Err(ControlPlaneRefusal::Unauthenticated(
                        AuthenticationFault::TokenInvalid,
                    )));
                };
                let machines = read_machines(store, &caller.claims.user_id)?
                    .into_iter()
                    .map(Machine::export)
                    .collect::<Result<_, _>>()?;
                let devices = read_devices(store, &caller.claims.user_id)?;
                let passkeys = store.query::<ExportedPasskey>(PASSKEYS_SQL, &user)?;
                Ok(Ok(AccountExportResponse {
                    account,
                    machines,
                    devices,
                    passkeys,
                }))
            },
        )
        .await;
    settle(request_id.as_deref(), outcome).map(Json)
}
