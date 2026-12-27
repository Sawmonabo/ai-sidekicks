//! Remote Control permission belongs to the account even while a computer is offline.
//! Registration only updates the platform and version of an already permitted machine.

use axum::Json;
use axum::extract::{Extension, State};
use serde::Deserialize;
use sidekicks_contracts::machine::id::MachineId;
use sidekicks_contracts::machine::registration::{
    MachineRegisterRequest, MachineRemoteControlReadRequest, MachineRemoteControlResponse,
    MachineRemoteControlUpdateRequest,
};
use sidekicks_contracts::method_descriptor::EmptyPayload;
use sidekicks_contracts::trust_statement::MachineIdentityKey;

use super::{AccountRoutes, settle};
use crate::account_store::{
    AccountStore, AccountStoreError, SharedAccountStore, SqlValue, read_chain_head,
};
use crate::server::received_json::ReceivedJson;
use crate::server::router::{ControlPlaneRefusal, RequestId, SignedInUser};

struct Enrollment {
    key: MachineIdentityKey,
    enabled: bool,
}

/// Read permission before registration. A machine outside the account is refused.
pub(super) async fn read_permission<S: SharedAccountStore, V, L>(
    State(routes): State<AccountRoutes<S, V, L>>,
    request_id: Option<Extension<RequestId>>,
    caller: SignedInUser,
    ReceivedJson(request): ReceivedJson<MachineRemoteControlReadRequest>,
) -> Result<Json<MachineRemoteControlResponse>, ControlPlaneRefusal> {
    let outcome = caller
        .run_step(&routes.store, move |store, caller| {
            Ok(read_enrollment(store, caller, &request.machine_id)?
                .map(|machine| MachineRemoteControlResponse {
                    enabled: machine.enabled,
                })
                .ok_or_else(ControlPlaneRefusal::refuse_machine_access))
        })
        .await;
    settle(request_id.as_deref(), outcome).map(Json)
}

/// Any signed-in device can disable a machine on its account. Refuse an opt-in unless
/// the current sign-in belongs to that machine.
pub(super) async fn update_permission<S: SharedAccountStore, V, L>(
    State(routes): State<AccountRoutes<S, V, L>>,
    request_id: Option<Extension<RequestId>>,
    caller: SignedInUser,
    ReceivedJson(request): ReceivedJson<MachineRemoteControlUpdateRequest>,
) -> Result<Json<MachineRemoteControlResponse>, ControlPlaneRefusal> {
    let outcome = caller
        .run_step(&routes.store, move |store, caller| {
            let Some(machine) = read_enrollment(store, caller, &request.machine_id)? else {
                return Ok(Err(ControlPlaneRefusal::refuse_machine_access()));
            };
            if request.enabled && caller.machine_id.as_ref() != Some(&request.machine_id) {
                return Ok(Err(ControlPlaneRefusal::refuse_remote_enable()));
            }
            if request.enabled != machine.enabled {
                store.execute(
                    "UPDATE machines SET remote_control = ?3 WHERE user_id = ?1 AND machine_id = ?2",
                    &[
                        SqlValue::Text(caller.claims.user_id.clone()),
                        SqlValue::Text(request.machine_id.as_str().to_owned()),
                        SqlValue::Integer(i64::from(request.enabled)),
                    ],
                )?;
            }
            Ok(Ok(MachineRemoteControlResponse {
                enabled: request.enabled,
            }))
        })
        .await;
    settle(request_id.as_deref(), outcome).map(Json)
}

/// Refuse a different caller, changed key or intervening disablement in the step
/// that writes the registration. Signing in already supplied the initial name.
pub(super) async fn register<S: SharedAccountStore, V, L>(
    State(routes): State<AccountRoutes<S, V, L>>,
    request_id: Option<Extension<RequestId>>,
    caller: SignedInUser,
    ReceivedJson(request): ReceivedJson<MachineRegisterRequest>,
) -> Result<Json<EmptyPayload>, ControlPlaneRefusal> {
    let outcome = caller
        .run_step(&routes.store, move |store, caller| {
            if caller.machine_id.as_ref() != Some(&request.machine_id) {
                return Ok(Err(ControlPlaneRefusal::refuse_machine_access()));
            }
            let Some(machine) = read_enrollment(store, caller, &request.machine_id)? else {
                return Ok(Err(ControlPlaneRefusal::refuse_machine_access()));
            };
            if request.identity_key != machine.key {
                return Ok(Err(ControlPlaneRefusal::refuse_machine_key_changed()));
            }
            if !machine.enabled {
                return Ok(Err(ControlPlaneRefusal::refuse_remote_control_off()));
            }
            store.execute(
                "UPDATE machines SET platform = ?3, service_version = ?4 \
                 WHERE user_id = ?1 AND machine_id = ?2",
                &[
                    SqlValue::Text(caller.claims.user_id.clone()),
                    SqlValue::Text(request.machine_id.as_str().to_owned()),
                    SqlValue::Text(request.platform.into_string()),
                    SqlValue::Text(request.service_version.into_string()),
                ],
            )?;
            Ok(Ok(EmptyPayload {}))
        })
        .await;
    settle(request_id.as_deref(), outcome).map(Json)
}

// A row can exist before the opening statements arrive. Require the chain's current
// enrollment and the account row to agree in the same transaction as the decision.
fn read_enrollment<S: AccountStore>(
    store: &S,
    caller: &SignedInUser,
    machine_id: &MachineId,
) -> Result<Option<Enrollment>, AccountStoreError> {
    #[derive(Deserialize)]
    struct Permission {
        remote_control: i64,
    }

    let user_id = &caller.claims.user_id;
    let Some(key) =
        read_chain_head(store, user_id, machine_id.as_str())?.and_then(|head| head.machine_key)
    else {
        return Ok(None);
    };
    let MachineIdentityKey::Ed25519 { public_key } = &key;
    Ok(store
        .query::<Permission>(
            "SELECT remote_control FROM machines \
             WHERE user_id = ?1 AND machine_id = ?2 AND public_key = ?3",
            &[
                SqlValue::Text(user_id.clone()),
                SqlValue::Text(machine_id.as_str().to_owned()),
                SqlValue::Blob(public_key.as_bytes().to_vec()),
            ],
        )?
        .pop()
        .map(|permission| Enrollment {
            key,
            enabled: permission.remote_control == 1,
        }))
}
