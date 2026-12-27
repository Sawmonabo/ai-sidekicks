//! Opening, extending and reading the hosted account's chain during sign-in.

use std::collections::BTreeSet;

use axum::Json;
use axum::extract::{Extension, State};
use sidekicks_contracts::account::methods::AccountChainOpenRequest;
use sidekicks_contracts::device::{DeviceStatementListRequest, DeviceStatementListResponse};
use sidekicks_contracts::method_descriptor::EmptyPayload;
use sidekicks_contracts::trust::canonical::statement_hash;
use sidekicks_contracts::trust::chain::{check_chain, passkey_checks};
use sidekicks_contracts::trust_statement::{
    ChannelPublicKey, MachineIdentityKey, TrustStatement, TrustStatementHash,
};

use crate::account::devices::{Change, Changes};
use crate::account::settings::AccountSettings;
use crate::account::webauthn::verifier::{PasskeyVerifier, VerifierError, verify_assertion};
use crate::account::{AccountRoutes, RouteOutcome, settle};
use crate::account_store::{
    AccountStore, AccountStoreError, SharedAccountStore, SqlValue, list_chain,
    list_statements_after,
};
use crate::server::received_json::ReceivedJson;
use crate::server::router::{ControlPlaneRefusal, RequestId, SignedInUser};

/// Verifies both opening statements and stores them only if their keys are still enrolled
/// and no other machine opened the chain meanwhile.
pub(crate) async fn open_chain<S, V, L>(
    State(routes): State<AccountRoutes<S, V, L>>,
    request_id: Option<Extension<RequestId>>,
    caller: SignedInUser,
    ReceivedJson(request): ReceivedJson<AccountChainOpenRequest>,
) -> Result<Json<EmptyPayload>, ControlPlaneRefusal>
where
    S: SharedAccountStore,
    V: PasskeyVerifier,
{
    let request_id = request_id.map(|Extension(request_id)| request_id);
    let settings = routes.read_settings(request_id.as_ref())?;
    let machine = request.machine_added;
    if caller.machine_id.as_ref() != Some(&machine.machine_id) {
        return Err(ControlPlaneRefusal::refuse_statement());
    }
    let user_id = caller.claims.user_id.clone();
    let passkey = request.passkey_added;
    let MachineIdentityKey::Ed25519 { public_key } = &machine.identity_key;
    let ChannelPublicKey::X25519 {
        public_key: channel,
    } = &machine.channel_key;
    let parameters = [
        SqlValue::Text(user_id.clone()),
        SqlValue::Text(machine.machine_id.as_str().to_owned()),
        SqlValue::Blob(public_key.as_bytes().to_vec()),
        SqlValue::Text(passkey.passkey_id.as_str().to_owned()),
        SqlValue::Blob(passkey.public_key.cose_key.decode()),
        SqlValue::Integer(passkey.public_key.cose_algorithm.number()),
        SqlValue::Text(caller.claims.family_id.clone()),
        SqlValue::Blob(channel.as_bytes().to_vec()),
    ];
    let statements: [TrustStatement; 2] = [machine.into(), passkey.into()];
    let verified = verify_chain(&routes.verifier, &settings, &statements)
        .await
        .map_err(|error| {
            ControlPlaneRefusal::refuse_internal_failure(request_id.as_ref(), &error)
        })?;
    let outcome = caller
        .run_update(
            &routes,
            move |store, _, changes| -> RouteOutcome<EmptyPayload> {
                let opening = store.query::<serde_json::Value>(
                    "SELECT 1 FROM trust_statements WHERE user_id = ?1 AND previous_hash IS NULL",
                    &parameters[..1],
                )?;
                if !opening.is_empty() {
                    return Ok(Err(ControlPlaneRefusal::refuse_open_chain()));
                }
                if !verified
                    || store
                        .query::<serde_json::Value>(
                            "SELECT m.machine_id FROM machines m \
                             JOIN webauthn_credentials c ON m.user_id = c.user_id \
                             JOIN authorization_requests r ON r.approved_user_id = m.user_id \
                               AND r.machine_id = m.machine_id AND r.issued_family_id = ?7 \
                               AND r.approved_credential_id = c.credential_id \
                             WHERE m.user_id = ?1 AND m.machine_id = ?2 AND m.public_key = ?3 \
                               AND c.credential_id = ?4 AND c.public_key = ?5 AND c.cose_algorithm = ?6 \
                               AND r.first_passkey_proof IS NOT NULL \
                               AND r.identity_public_key = ?3 AND r.channel_public_key = ?8",
                            &parameters,
                        )?
                        .is_empty()
                {
                    return Ok(Err(ControlPlaneRefusal::refuse_statement()));
                }
                append_verified(store, changes, &user_id, None, &statements)?;
                Ok(Ok(EmptyPayload {}))
            },
        )
        .await;
    settle(request_id.as_ref(), outcome).map(Json)
}

/// Runs the common chain walk with only those passkey signatures the verifier accepted.
pub(crate) async fn verify_chain<V: PasskeyVerifier>(
    verifier: &V,
    settings: &AccountSettings,
    statements: &[TrustStatement],
) -> Result<bool, VerifierError> {
    let mut verified = BTreeSet::new();
    for signature in passkey_checks(
        statements,
        settings.relying_party_id.as_str(),
        &settings.relying_party_origins,
    ) {
        if verify_assertion(verifier, &signature.check)
            .await?
            .is_none()
        {
            return Ok(false);
        }
        verified.insert(signature.place);
    }
    Ok(check_chain(statements, &verified).is_ok())
}

/// Writes a verified suffix in the same transaction that checked its predecessor is still
/// the head. A failed insert aborts the whole transaction.
pub(super) fn append_verified<S: AccountStore>(
    store: &S,
    changes: &mut Changes,
    user_id: &str,
    mut previous: Option<TrustStatementHash>,
    statements: &[TrustStatement],
) -> Result<(), AccountStoreError> {
    for statement in statements {
        let hash = statement_hash(statement);
        let kind = serde_json::to_value(statement.kind())?;
        store.execute(
            "INSERT INTO trust_statements (statement_hash, user_id, previous_hash, kind, \
             statement) VALUES (?1, ?2, ?3, ?4, ?5)",
            &[
                SqlValue::Text(hash.as_str().to_owned()),
                SqlValue::Text(user_id.to_owned()),
                previous.map_or(SqlValue::Null, |link| {
                    SqlValue::Text(link.as_str().to_owned())
                }),
                SqlValue::Text(kind.as_str().expect("a kind writes as text").to_owned()),
                SqlValue::Blob(serde_json::to_vec(statement)?),
            ],
        )?;
        changes.record(user_id, Change::Statement(Box::new(statement.clone())));
        previous = Some(hash);
    }
    Ok(())
}

/// Answers the signed-in caller's statements after `after`, from the chain's opening when `after`
/// is `null`. An `after` that is no statement of the caller's chain is refused
/// `device.statement.notFound`.
pub(crate) async fn list_statements<S, V, L>(
    State(routes): State<AccountRoutes<S, V, L>>,
    request_id: Option<Extension<RequestId>>,
    caller: SignedInUser,
    ReceivedJson(DeviceStatementListRequest { after }): ReceivedJson<DeviceStatementListRequest>,
) -> Result<Json<DeviceStatementListResponse>, ControlPlaneRefusal>
where
    S: SharedAccountStore,
{
    let outcome = caller
        .run_step(&routes.store, move |store, caller| {
            let user_id = &caller.claims.user_id;
            let statements = match after {
                None => Some(list_chain(store, user_id)?),
                Some(after) => list_statements_after(store, user_id, &after)?,
            };
            Ok(statements
                .map(|statements| DeviceStatementListResponse { statements })
                .ok_or_else(ControlPlaneRefusal::refuse_unknown_statement))
        })
        .await;
    settle(request_id.as_deref(), outcome).map(Json)
}
