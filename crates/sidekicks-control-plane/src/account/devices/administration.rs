//! Changes to an account's linked devices. Only a revoke ends grants and push delivery.
//! Forgetting a revoked card leaves its statements and everything it signed intact.

use axum::Json;
use axum::extract::{Extension, State};
use sidekicks_contracts::device::{DeviceForgetRequest, DeviceRenameRequest, DeviceRevokeRequest};
use sidekicks_contracts::method_descriptor::EmptyPayload;

use super::Change;
use super::snapshot::{LinkState, is_linked, link_state};
use crate::account::statement_chain;
use crate::account::token::issuer::FamilyOwner;
use crate::account::token::refresh_family::{FamilyRevokeReason, end_sign_ins};
use crate::account::webauthn::verifier::PasskeyVerifier;
use crate::account::{AccountRoutes, settle};
use crate::account_store::{AccountStore, SharedAccountStore, SqlValue};
use crate::server::received_json::ReceivedJson;
use crate::server::router::{ControlPlaneRefusal, RequestId, SignedInUser};

/// Change only the name of the link identified by the signed statement.
pub(in crate::account) async fn rename<S: SharedAccountStore, V: PasskeyVerifier, L>(
    State(routes): State<AccountRoutes<S, V, L>>,
    request_id: Option<Extension<RequestId>>,
    caller: SignedInUser,
    ReceivedJson(request): ReceivedJson<DeviceRenameRequest>,
) -> Result<Json<EmptyPayload>, ControlPlaneRefusal> {
    let id = request.statement.device_id.clone();
    let name = request.statement.name.clone();
    statement_chain::edit(
        &routes,
        &caller,
        request_id.as_deref(),
        request.statement.into(),
        move |store, user, _| {
            if !is_linked(store, user, &id)? {
                return Ok(Err(ControlPlaneRefusal::refuse_statement()));
            }
            store.execute(
                "UPDATE devices SET name = ?3 WHERE user_id = ?1 AND device_id = ?2",
                &[
                    SqlValue::Text(user.to_owned()),
                    SqlValue::Text(id.as_str().to_owned()),
                    SqlValue::Text(name.into_string()),
                ],
            )?;
            Ok(Ok(()))
        },
    )
    .await
}

/// End every sign-in and clear push delivery in the same commit as the signed revocation.
pub(in crate::account) async fn revoke<S: SharedAccountStore, V: PasskeyVerifier, L>(
    State(routes): State<AccountRoutes<S, V, L>>,
    request_id: Option<Extension<RequestId>>,
    caller: SignedInUser,
    ReceivedJson(request): ReceivedJson<DeviceRevokeRequest>,
) -> Result<Json<EmptyPayload>, ControlPlaneRefusal> {
    let id = request.statement.device_id.clone();
    let clock = routes.clock;
    statement_chain::edit(
        &routes,
        &caller,
        request_id.as_deref(),
        request.statement.into(),
        move |store, user, changes| {
            if !is_linked(store, user, &id)? {
                return Ok(Err(ControlPlaneRefusal::refuse_statement()));
            }
            let now = clock()?;
            end_sign_ins(
                store,
                changes,
                user,
                FamilyOwner::Device(id.as_str()),
                FamilyRevokeReason::DeviceRevoked,
                now,
            )?;
            store.execute(
                "UPDATE devices SET revoked_at = ?3, push_platform = NULL, push_address = NULL, \
                 push_registered_at_ms = NULL \
                 WHERE user_id = ?1 AND device_id = ?2",
                &[
                    SqlValue::Text(user.to_owned()),
                    SqlValue::Text(id.as_str().to_owned()),
                    SqlValue::Integer(now.as_second()),
                ],
            )?;
            Ok(Ok(()))
        },
    )
    .await
}

/// Forget only a revoked card from the selected version of this account's device list.
pub(in crate::account) async fn forget<S: SharedAccountStore, V, L>(
    State(routes): State<AccountRoutes<S, V, L>>,
    request_id: Option<Extension<RequestId>>,
    caller: SignedInUser,
    ReceivedJson(request): ReceivedJson<DeviceForgetRequest>,
) -> Result<Json<EmptyPayload>, ControlPlaneRefusal> {
    let outcome = caller
        .run_update(&routes, move |store, caller, changes| {
            let user = &caller.claims.user_id;
            let id = request.device_id;
            if statement_chain::head(store, user)?.as_ref() != Some(&request.statement_head)
                || !statement_chain::enrolled(store, caller)?
                || link_state(store, user, &id)? != Some(LinkState::Revoked)
            {
                return Ok(Err(ControlPlaneRefusal::refuse_statement()));
            }
            store.execute(
                "DELETE FROM devices WHERE user_id = ?1 AND device_id = ?2 \
                 AND revoked_at IS NOT NULL",
                &[
                    SqlValue::Text(user.clone()),
                    SqlValue::Text(id.as_str().to_owned()),
                ],
            )?;
            changes.record(user, Change::Forgotten(id));
            Ok(Ok(EmptyPayload {}))
        })
        .await;
    settle(request_id.as_deref(), outcome).map(Json)
}
