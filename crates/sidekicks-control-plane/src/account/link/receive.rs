//! Only the installation that proved possession at redemption can collect its
//! confirmation. Neither a pairing id nor an authenticated account is sufficient.

use axum::Json;
use axum::extract::{Extension, State};
use axum::response::{IntoResponse, Response};
use jiff::Timestamp;
use sidekicks_contracts::device::link::proof::{
    admits_machine, admits_proposal, first_peer, machine_link, valid_proposal,
};
use sidekicks_contracts::device::{
    DeviceLinkClaimRequest, DeviceLinkClaimResponse, DeviceLinkPending, DeviceLinkRedeemRequest,
    DeviceLinkRedeemResponse, LinkRecipient,
};
use sidekicks_contracts::trust_statement::{
    ChannelPublicKey, IdentityPublicKey, MachineIdentityKey, TrustStatement,
};
use sidekicks_contracts::wire::id::mint_uuid_v7;

use super::pairing::Pairing;
use crate::account::machine;
use crate::account::oauth::refusal::add_no_store;
use crate::account::statement_chain::head;
use crate::account::token::dpop_proof::TokenProof;
use crate::account::token::issuer::{TokenKeys, mint_grant};
use crate::account::token::refresh_family::live_family;
use crate::account::user_record::read_user;
use crate::account::{AccountRoutes, RouteOutcome, settle};
use crate::account_store::{
    AccountStore, AccountStoreError, SharedAccountStore, SqlValue, list_chain,
};
use crate::server::received_json::ReceivedJson;
use crate::server::router::{ControlPlaneRefusal, RequestId};

/// Bind the proposal to the proof's actual thumbprint. Only an identical
/// request may recover the comparison after a lost reply.
pub(in crate::account) async fn redeem<S: SharedAccountStore, V, L>(
    State(routes): State<AccountRoutes<S, V, L>>,
    request_id: Option<Extension<RequestId>>,
    proof: TokenProof,
    ReceivedJson(request): ReceivedJson<DeviceLinkRedeemRequest>,
) -> Result<Json<DeviceLinkRedeemResponse>, ControlPlaneRefusal> {
    let clock = routes.clock;
    let id = request.pairing_id.clone();
    let outcome = routes
        .store
        .run_step(move |store| -> RouteOutcome<_> {
            let now = clock()?;
            let jkt = match proof.spend(store, now)? {
                Ok(key) => key,
                Err(error) => return Ok(Err(error)),
            };
            if !valid_proposal(&request) {
                return Ok(Err(ControlPlaneRefusal::refuse_statement()));
            }
            let Some(row) = Pairing::read(store, &request.pairing_id, now)? else {
                return Ok(Err(ControlPlaneRefusal::refuse_expired_link()));
            };
            if row.statement.is_some() {
                return Ok(Err(ControlPlaneRefusal::refuse_expired_link()));
            }
            let Some(comparison) = row.comparison(store)? else {
                return Ok(Err(ControlPlaneRefusal::refuse_statement()));
            };
            let Some(statement_head) = head(store, &row.user_id)? else {
                return Ok(Err(ControlPlaneRefusal::refuse_statement()));
            };
            let existing = row.pending()?;
            if let LinkRecipient::Machine { machine_id } = &request.recipient {
                let history = list_chain(store, &row.user_id)?;
                if machine::registered_key(store, machine_id.as_str())?.is_some() {
                    return Ok(Err(ControlPlaneRefusal::refuse_statement()));
                }
                let admitted = admits_proposal(&history, machine_id.as_str(), &request);
                if matches!(existing, DeviceLinkPending::Waiting {})
                    && (admitted || request.previous_enrollment.is_none())
                    && retired_proposal(&history, machine_id.as_str(), &request)
                {
                    return Ok(Err(ControlPlaneRefusal::refuse_machine_key_changed()));
                }
                if !admitted {
                    return Ok(Err(ControlPlaneRefusal::refuse_statement()));
                }
            }
            let pairing_id = request.pairing_id.clone();
            let pending = DeviceLinkPending::Redeemed {
                proposal: Box::new(request),
                proof_key_thumbprint: serde_json::from_value(serde_json::Value::String(jkt))
                    .map_err(AccountStoreError::from)?,
                machine_keys: comparison.machine_keys.clone(),
                statement_head,
            };
            let first = match existing {
                DeviceLinkPending::Waiting {} => {
                    store.execute(
                        "UPDATE device_links SET proposal = ?2 WHERE pairing_id = ?1",
                        &[
                            SqlValue::Text(pairing_id.into_string()),
                            SqlValue::Text(
                                serde_json::to_string(&pending).map_err(AccountStoreError::from)?,
                            ),
                        ],
                    )?;
                    true
                }
                previous if previous == pending => false,
                _ => return Ok(Err(ControlPlaneRefusal::refuse_statement())),
            };
            Ok(Ok((comparison, first)))
        })
        .await;
    let (response, first) = settle(request_id.as_deref(), outcome)?;
    if first {
        routes.pairings.changed(&id);
    }
    Ok(Json(response))
}

// Called only at an inactive id in the verified account history. A peer may have
// removed a confirmed proposal before the claimant could receive it. Only a precise
// match for that latest pair can invite one successor on the still-unused pairing.
fn retired_proposal(
    history: &[TrustStatement],
    id: &str,
    proposal: &DeviceLinkRedeemRequest,
) -> bool {
    let IdentityPublicKey::Ed25519 {
        public_key: proposed,
    } = &proposal.identity_key
    else {
        return false;
    };
    for (index, statement) in history.iter().enumerate().rev() {
        if let TrustStatement::MachineAdded {
            machine_id,
            identity_key: MachineIdentityKey::Ed25519 { public_key },
            channel_key,
            ..
        } = statement
            && machine_id.as_str() == id
        {
            if proposed != public_key || channel_key != &proposal.channel_key {
                return false;
            }
            if let Some(prior) = &proposal.previous_enrollment {
                return prior
                    .resolve(history, id)
                    .is_some_and(|hash| machine_link(history, index, Some(&hash)));
            }
            let ChannelPublicKey::X25519 {
                public_key: channel,
            } = channel_key;
            return first_peer(history, id, proposed.as_bytes(), channel.as_bytes()).is_some_and(
                |(first, hash)| first == index && admits_machine(history, id, Some(&hash)),
            );
        }
    }
    false
}

/// Wait at most once per call. The proof was spent at admission, so the
/// post-wake read reuses its verified key without accepting a replay.
pub(in crate::account) async fn claim<S: SharedAccountStore, V, L>(
    State(routes): State<AccountRoutes<S, V, L>>,
    request_id: Option<Extension<RequestId>>,
    proof: TokenProof,
    ReceivedJson(request): ReceivedJson<DeviceLinkClaimRequest>,
) -> Result<Response, ControlPlaneRefusal> {
    enum Possession {
        Presented(TokenProof),
        Verified(String),
    }
    let settings = routes.read_settings(request_id.as_deref())?;
    let mut listener = Some(routes.pairings.listen(&request.pairing_id));
    let clock = routes.clock;
    let mut possession = Possession::Presented(proof);
    loop {
        let keys = settings.clone();
        let id = request.pairing_id.clone();
        let outcome = routes
            .store
            .run_step(move |store| -> RouteOutcome<_> {
                let now = clock()?;
                let key = match possession {
                    Possession::Verified(jkt) => jkt,
                    Possession::Presented(proof) => match proof.spend(store, now)? {
                        Ok(key) => key,
                        Err(error) => return Ok(Err(error)),
                    },
                };
                let Some(row) = Pairing::read(store, &id, now)? else {
                    return Ok(Err(ControlPlaneRefusal::refuse_expired_link()));
                };
                let DeviceLinkPending::Redeemed {
                    proof_key_thumbprint,
                    ..
                } = row.pending()?
                else {
                    return Ok(Err(ControlPlaneRefusal::refuse_statement()));
                };
                if key != proof_key_thumbprint.as_str() {
                    return Ok(Err(TokenProof::refuse()));
                }
                let deadline = Timestamp::from_second(row.expires_at)?;
                Ok(
                    deliver(store, &keys.token_keys, &row, id.as_str(), &key, now)?
                        .map(|response| (response, key, deadline, now)),
                )
            })
            .await;
        let (reply, key, deadline, now) = settle(request_id.as_deref(), outcome)?;
        if let DeviceLinkClaimResponse::Waiting {} = reply
            && let Some(waiter) = listener.take()
        {
            possession = Possession::Verified(key);
            waiter.wait(deadline, now).await;
        } else {
            let mut response = Json(reply).into_response();
            add_no_store(&mut response);
            return Ok(response);
        }
    }
}

fn deliver(
    store: &impl AccountStore,
    keys: &TokenKeys,
    row: &Pairing,
    id: &str,
    jkt: &str,
    now: Timestamp,
) -> RouteOutcome<DeviceLinkClaimResponse> {
    let Some(statement) = row.receipt()? else {
        return Ok(Ok(DeviceLinkClaimResponse::Waiting {}));
    };
    let family_id = &row.family_id;
    let Some(family) = live_family(
        store,
        family_id,
        &row.user_id,
        jkt,
        row.access_jti.as_deref(),
    )?
    else {
        return Ok(Err(ControlPlaneRefusal::refuse_expired_link()));
    };
    let Some(refresh) = family.initial_jti(row.claimed_at, now) else {
        return Ok(Err(ControlPlaneRefusal::refuse_expired_link()));
    };
    let Some(user) = read_user(store, &row.user_id)? else {
        return Ok(Err(ControlPlaneRefusal::refuse_expired_link()));
    };
    let claimed = row.claimed_at.unwrap_or_else(|| now.as_second());
    let access = if let Some(jti) = &row.access_jti {
        jti.clone()
    } else {
        let jti = mint_uuid_v7().to_string();
        store.execute(
            "UPDATE device_links SET claimed_at = ?2, access_jti = ?3 WHERE pairing_id = ?1",
            &[
                SqlValue::Text(id.to_owned()),
                SqlValue::Integer(claimed),
                SqlValue::Text(jti.clone()),
            ],
        )?;
        jti
    };
    let pair = mint_grant(
        keys,
        &row.user_id,
        jkt,
        family_id,
        refresh,
        &access,
        Timestamp::from_second(claimed)?,
    )?;
    Ok(Ok(DeviceLinkClaimResponse::Linked {
        statement: Box::new(statement),
        grant: Box::new(pair.grant(user.id)),
    }))
}
