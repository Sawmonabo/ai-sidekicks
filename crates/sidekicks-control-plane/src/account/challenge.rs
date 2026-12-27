//! DNS-01 proofs belong to the same enrollment as the shared-port listener. Replacing
//! the machine key, disabling access or restoring a backup clears both in the writer.

use axum::Json;
use axum::extract::{Extension, State};
use serde::Deserialize;
use sidekicks_contracts::machine::id::MachineId;
use sidekicks_contracts::machine::registration::{
    CertificateChallengeValue, MachineCertificateChallengeUpdateRequest, challenge_bytes,
};
use sidekicks_contracts::machine::zone::machine_label;
use sidekicks_contracts::method_descriptor::EmptyPayload;
use sidekicks_contracts::trust::signature::verify_ed25519;
use sidekicks_contracts::trust_statement::MachineIdentityKey;

use super::machine::read_enrollment;
use super::{AccountRoutes, settle};
use crate::account_store::{AccountStore, AccountStoreError, SharedAccountStore, SqlValue};
use crate::server::received_json::ReceivedJson;
use crate::server::router::{AuthenticationFault, ControlPlaneRefusal, RequestId, SignedInUser};

/// One outstanding proof per enabled machine, valid for five minutes.
const VALID_SECONDS: i64 = 300;

/// Check both the sign-in and the enrolled signing key in the transaction that installs the TXT.
pub(super) async fn update<S: SharedAccountStore, V, L>(
    State(routes): State<AccountRoutes<S, V, L>>,
    request_id: Option<Extension<RequestId>>,
    caller: SignedInUser,
    ReceivedJson(request): ReceivedJson<MachineCertificateChallengeUpdateRequest>,
) -> Result<Json<EmptyPayload>, ControlPlaneRefusal> {
    let clock = routes.clock;
    let outcome = caller
        .run_step(&routes.store, move |store, caller| {
            let now = clock()?;
            if now >= caller.claims.expires_at {
                return Ok(Err(ControlPlaneRefusal::Unauthenticated(
                    AuthenticationFault::TokenExpired,
                )));
            }
            let user = &caller.claims.user_id;
            if caller.machine_id.as_ref() != Some(&request.machine_id) {
                return Ok(Err(ControlPlaneRefusal::refuse_machine_access()));
            }
            let Some(machine) = read_enrollment(store, user, &request.machine_id)? else {
                return Ok(Err(ControlPlaneRefusal::refuse_machine_access()));
            };
            let MachineIdentityKey::Ed25519 { public_key } = machine.key;
            let verified = machine.enabled
                && challenge_bytes(&request.machine_id, &request.challenge_value).is_ok_and(
                    |bytes| {
                        verify_ed25519(
                            public_key.as_bytes(),
                            bytes.as_bytes(),
                            request.machine_signature.as_bytes(),
                        )
                        .is_ok()
                    },
                );
            if !verified {
                return Ok(Err(ControlPlaneRefusal::refuse_machine_access()));
            }
            store.execute(
                "UPDATE machines SET challenge_value = ?3, challenge_expires_at = ?4 \
                 WHERE user_id = ?1 AND machine_id = ?2",
                &[
                    SqlValue::Text(user.clone()),
                    SqlValue::Text(request.machine_id.as_str().to_owned()),
                    SqlValue::Text(request.challenge_value.as_str().to_owned()),
                    SqlValue::Integer(now.as_second() + VALID_SECONDS),
                ],
            )?;
            Ok(Ok(EmptyPayload {}))
        })
        .await;
    settle(request_id.as_deref(), outcome).map(Json)
}

/// The indexed label finds a candidate. Its actual id, signed enrollment and switch
/// decide whether the relay can still answer for it or start a new port connection.
pub(crate) fn enabled_machine(
    store: &impl AccountStore,
    label: &str,
) -> Result<Option<(String, MachineId)>, AccountStoreError> {
    #[derive(Deserialize)]
    struct Owner {
        user_id: String,
        machine_id: MachineId,
    }

    let Some(owner) = store
        .query::<Owner>(
            "SELECT user_id, machine_id FROM machines WHERE zone_label = ?1 AND remote_control = 1",
            &[SqlValue::Text(label.to_owned())],
        )?
        .pop()
    else {
        return Ok(None);
    };
    let current = machine_label(&owner.machine_id) == label
        && read_enrollment(store, &owner.user_id, &owner.machine_id)?
            .is_some_and(|machine| machine.enabled);
    Ok(current.then_some((owner.user_id, owner.machine_id)))
}

/// A proof's absolute expiry caps its DNS cache lifetime as well as its lookup.
#[derive(Deserialize)]
pub(crate) struct Proof {
    /// The unpadded digest supplied by the daemon.
    pub(crate) challenge_value: CertificateChallengeValue,
    /// Unix seconds at which this proof becomes unusable.
    pub(crate) challenge_expires_at: i64,
}

/// Read only in the same transaction as the enabled machine lookup.
pub(crate) fn proof(
    store: &impl AccountStore,
    machine: &MachineId,
) -> Result<Option<Proof>, AccountStoreError> {
    Ok(store
        .query(
            "SELECT challenge_value, challenge_expires_at FROM machines \
             WHERE machine_id = ?1 AND challenge_expires_at > unixepoch()",
            &[SqlValue::Text(machine.as_str().to_owned())],
        )?
        .pop())
}
