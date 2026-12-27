//! Remote Control permission belongs to the account even while a computer is offline.
//! Registration only updates the platform and version of an already permitted machine.

use axum::Json;
use axum::extract::{Extension, State};
use jiff::Timestamp;
use serde::Deserialize;
use serde_with::serde_as;
use sidekicks_contracts::machine::id::MachineId;
use sidekicks_contracts::machine::registration::{
    MachineRegisterRequest, MachineRemoteControlReadRequest, MachineRemoteControlResponse,
    MachineRemoteControlUpdateRequest, MachineRemoveRequest, MachineRenameRequest,
    MachineStatementAcknowledgeRequest,
};
use sidekicks_contracts::machine::zone::machine_label;
use sidekicks_contracts::method_descriptor::EmptyPayload;
use sidekicks_contracts::trust_statement::{MachineIdentityKey, TrustStatementHash};

use super::devices::{Change, snapshot};
use super::statement_chain;
use super::token::issuer::FamilyOwner;
use super::token::refresh_family::{FamilyRevokeReason, end_sign_ins};
use super::webauthn::verifier::PasskeyVerifier;
use super::{AccountRoutes, settle};
use crate::account_store::{
    AccountStore, AccountStoreError, SharedAccountStore, SqlValue, read_chain_head,
};
use crate::server::received_json::ReceivedJson;
use crate::server::router::{ControlPlaneRefusal, RequestId, SignedInUser};

/// The registration that still matches the signed machine key on this account.
pub(super) struct Enrollment {
    /// The enrolled public key.
    pub(super) key: MachineIdentityKey,
    /// Whether this registration may accept Remote Control connections.
    pub(super) enabled: bool,
    applied: Option<TrustStatementHash>,
}

/// The key and owner of a registered machine, including a pending first enrollment.
#[serde_as]
#[derive(Deserialize)]
pub(super) struct MachineKey {
    /// The only account allowed to replace this enrollment.
    pub(super) user_id: String,
    /// The previously approved identity key.
    #[serde_as(as = "serde_with::Bytes")]
    pub(super) public_key: Vec<u8>,
}

/// Check a proposed id inside the transaction that will enroll it.
pub(super) fn registered_key(
    store: &impl AccountStore,
    id: &str,
) -> Result<Option<MachineKey>, AccountStoreError> {
    Ok(store
        .query(
            "SELECT user_id, public_key FROM machines WHERE machine_id = ?1",
            &[SqlValue::Text(id.to_owned())],
        )?
        .pop())
}

/// Identity and display information from the sign-in or confirmed link.
pub(super) struct Registration {
    /// The confirmed Ed25519 public key.
    pub(super) public_key: Vec<u8>,
    /// The initial name, retained if a sign-in replaces the key.
    pub(super) name: String,
    /// Platform of the enrolling computer.
    pub(super) platform: String,
    /// Service version of the enrolling computer.
    pub(super) version: String,
}

/// Called after checking the proposed id and any replacement proof under the same writer.
/// A new key never inherits access, a forwarding region or acknowledged revocations.
pub(super) fn enroll(
    store: &impl AccountStore,
    user: &str,
    id: &str,
    registration: Registration,
    now: Timestamp,
) -> Result<(), AccountStoreError> {
    store.execute(
        "INSERT INTO machines (machine_id, user_id, public_key, key_algorithm, name, \
         platform, service_version, registered_at) \
         VALUES (?1, ?2, ?3, 'ed25519', ?4, ?5, ?6, ?7) \
         ON CONFLICT(machine_id) DO UPDATE SET public_key = excluded.public_key, \
         platform = excluded.platform, service_version = excluded.service_version, \
         remote_control = 0, applied_statement_head = NULL, forwarding_region = NULL, \
         zone_label = NULL, challenge_value = NULL, challenge_expires_at = NULL",
        &[
            SqlValue::Text(id.to_owned()),
            SqlValue::Text(user.to_owned()),
            SqlValue::Blob(registration.public_key),
            SqlValue::Text(registration.name),
            SqlValue::Text(registration.platform),
            SqlValue::Text(registration.version),
            SqlValue::Integer(now.as_second()),
        ],
    )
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
            Ok(
                read_enrollment(store, &caller.claims.user_id, &request.machine_id)?
                    .map(|machine| MachineRemoteControlResponse {
                        enabled: machine.enabled,
                    })
                    .ok_or_else(ControlPlaneRefusal::refuse_machine_access),
            )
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
        .run_update(&routes, move |store, caller, changes| {
            let user = &caller.claims.user_id;
            let Some(machine) = read_enrollment(store, user, &request.machine_id)? else {
                return Ok(Err(ControlPlaneRefusal::refuse_machine_access()));
            };
            let local = caller.machine_id.as_ref() == Some(&request.machine_id);
            if request.enabled && !local {
                return Ok(Err(ControlPlaneRefusal::refuse_remote_enable()));
            }
            if let Some(selected) = &request.expected_head {
                if statement_chain::head(store, user)?.as_ref() != Some(selected) {
                    return Ok(Err(ControlPlaneRefusal::refuse_statement()));
                }
            } else if !local {
                return Ok(Err(ControlPlaneRefusal::refuse_statement()));
            }
            if request.enabled != machine.enabled {
                store.execute(
                    "UPDATE machines SET remote_control = ?3, zone_label = ?4, \
                     challenge_value = NULL, challenge_expires_at = NULL \
                     WHERE user_id = ?1 AND machine_id = ?2",
                    &[
                        SqlValue::Text(user.clone()),
                        SqlValue::Text(request.machine_id.as_str().to_owned()),
                        SqlValue::Integer(i64::from(request.enabled)),
                        if request.enabled {
                            SqlValue::Text(machine_label(&request.machine_id))
                        } else {
                            SqlValue::Null
                        },
                    ],
                )?;
                let change = if request.enabled {
                    Change::Refresh
                } else {
                    Change::Disabled(request.machine_id)
                };
                changes.record(user, change);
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
        .run_update(&routes, move |store, caller, changes| {
            if caller.machine_id.as_ref() != Some(&request.machine_id) {
                return Ok(Err(ControlPlaneRefusal::refuse_machine_access()));
            }
            let Some(machine) =
                read_enrollment(store, &caller.claims.user_id, &request.machine_id)?
            else {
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
            changes.record(
                &caller.claims.user_id,
                Change::Registered(request.machine_id),
            );
            Ok(Ok(EmptyPayload {}))
        })
        .await;
    settle(request_id.as_deref(), outcome).map(Json)
}

/// Publish a signed rename without changing registration or permission.
pub(super) async fn rename<S: SharedAccountStore, V: PasskeyVerifier, L>(
    State(routes): State<AccountRoutes<S, V, L>>,
    request_id: Option<Extension<RequestId>>,
    caller: SignedInUser,
    ReceivedJson(request): ReceivedJson<MachineRenameRequest>,
) -> Result<Json<EmptyPayload>, ControlPlaneRefusal> {
    let id = request.statement.machine_id.clone();
    let name = request.statement.name.clone();
    statement_chain::edit(
        &routes,
        &caller,
        request_id.as_deref(),
        request.statement.into(),
        move |store, user, _| {
            if read_enrollment(store, user, &id)?.is_none() {
                return Ok(Err(ControlPlaneRefusal::refuse_machine_access()));
            }
            store.execute(
                "UPDATE machines SET name = ?3 WHERE user_id = ?1 AND machine_id = ?2",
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

/// End the machine's sign-ins and registration, retaining its signed history.
pub(super) async fn remove<S: SharedAccountStore, V: PasskeyVerifier, L>(
    State(routes): State<AccountRoutes<S, V, L>>,
    request_id: Option<Extension<RequestId>>,
    caller: SignedInUser,
    ReceivedJson(request): ReceivedJson<MachineRemoveRequest>,
) -> Result<Json<EmptyPayload>, ControlPlaneRefusal> {
    let id = request.statement.machine_id.clone();
    let clock = routes.clock;
    statement_chain::edit(
        &routes,
        &caller,
        request_id.as_deref(),
        request.statement.into(),
        move |store, user, changes| {
            if read_enrollment(store, user, &id)?.is_none() {
                return Ok(Err(ControlPlaneRefusal::refuse_machine_access()));
            }
            end_sign_ins(
                store,
                changes,
                user,
                FamilyOwner::Machine(id.as_str()),
                FamilyRevokeReason::MachineRemoved,
                clock()?,
            )?;
            store.execute(
                "DELETE FROM machines WHERE user_id = ?1 AND machine_id = ?2",
                &[
                    SqlValue::Text(user.to_owned()),
                    SqlValue::Text(id.as_str().to_owned()),
                ],
            )?;
            Ok(Ok(()))
        },
    )
    .await
}

/// A machine reports only its own applied head. An earlier report racing a
/// more recent one is harmless. A hash from another enrollment is refused.
pub(super) async fn acknowledge<S: SharedAccountStore, V, L>(
    State(routes): State<AccountRoutes<S, V, L>>,
    request_id: Option<Extension<RequestId>>,
    caller: SignedInUser,
    ReceivedJson(request): ReceivedJson<MachineStatementAcknowledgeRequest>,
) -> Result<Json<EmptyPayload>, ControlPlaneRefusal> {
    let outcome = caller
        .run_update(&routes, move |store, caller, changes| {
            let user = &caller.claims.user_id;
            let Some(id) = &caller.machine_id else {
                return Ok(Err(ControlPlaneRefusal::refuse_machine_access()));
            };
            let Some(machine) = read_enrollment(store, user, id)? else {
                return Ok(Err(ControlPlaneRefusal::refuse_machine_access()));
            };
            let proposed = &request.statement_head;
            let Some(advances) =
                snapshot::advances(store, user, id, machine.applied.as_ref(), proposed)?
            else {
                return Ok(Err(ControlPlaneRefusal::refuse_unknown_statement()));
            };
            if advances {
                store.execute(
                    "UPDATE machines SET applied_statement_head = ?3 \
                     WHERE user_id = ?1 AND machine_id = ?2",
                    &[
                        SqlValue::Text(user.clone()),
                        SqlValue::Text(id.as_str().to_owned()),
                        SqlValue::Text(proposed.as_str().to_owned()),
                    ],
                )?;
                changes.record(user, Change::Refresh);
            }
            Ok(Ok(EmptyPayload {}))
        })
        .await;
    settle(request_id.as_deref(), outcome).map(Json)
}

/// A row can exist before the opening statements arrive. Require the chain's current
/// enrollment and the account row to agree in the same transaction as the decision.
pub(super) fn read_enrollment<S: AccountStore>(
    store: &S,
    user_id: &str,
    machine_id: &MachineId,
) -> Result<Option<Enrollment>, AccountStoreError> {
    #[derive(Deserialize)]
    struct Permission {
        remote_control: i64,
        applied_statement_head: Option<TrustStatementHash>,
    }

    let Some(key) =
        read_chain_head(store, user_id, machine_id.as_str())?.and_then(|head| head.machine_key)
    else {
        return Ok(None);
    };
    let MachineIdentityKey::Ed25519 { public_key } = &key;
    Ok(store
        .query::<Permission>(
            "SELECT remote_control, applied_statement_head FROM machines \
             WHERE user_id = ?1 AND machine_id = ?2 AND public_key = ?3",
            &[
                SqlValue::Text(user_id.to_owned()),
                SqlValue::Text(machine_id.as_str().to_owned()),
                SqlValue::Blob(public_key.as_bytes().to_vec()),
            ],
        )?
        .pop()
        .map(|permission| Enrollment {
            key,
            enabled: permission.remote_control == 1,
            applied: permission.applied_statement_head,
        }))
}
