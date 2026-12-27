//! The two clients keep the fragment secret and compare digits locally. The
//! account binds a single proposal and its proof key to the opening sign-in.
//! Only that sign-in can append the matching enrollment or cancel the link.

use axum::Json;
use axum::extract::{Extension, State};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use jiff::Timestamp;
use sidekicks_contracts::device::{
    DeviceLinkCancelRequest, DeviceLinkConfirmRequest, DeviceLinkPending, DeviceLinkReadRequest,
    DeviceLinkStartResponse, LINK_LIFETIME_SECONDS, LinkStatement, PairingId,
};
use sidekicks_contracts::method_descriptor::EmptyPayload;
use sidekicks_contracts::wire::instant::WireInstant;

use self::pairing::{Pairing, comparison};
use super::statement_chain::{self, prepare};
use super::token::issuer::open_family;
use super::webauthn::challenge::read_random_bytes;
use super::webauthn::verifier::PasskeyVerifier;
use super::{AccountRoutes, RouteOutcome, settle};
use crate::account_store::{AccountStore, SharedAccountStore, SqlValue};
use crate::server::received_json::ReceivedJson;
use crate::server::router::{AuthenticationFault, ControlPlaneRefusal, RequestId, SignedInUser};

mod enrollment;
mod pairing;
mod receive;
mod waits;

pub(super) use enrollment::{recovery_owner, register_device};
pub(super) use receive::{claim, redeem};
pub(super) use waits::Waits;

/// Open a link only for a verified signing peer, including a device after the last removal.
pub(super) async fn start<S: SharedAccountStore, V, L>(
    State(routes): State<AccountRoutes<S, V, L>>,
    request_id: Option<Extension<RequestId>>,
    caller: SignedInUser,
    ReceivedJson(EmptyPayload {}): ReceivedJson<EmptyPayload>,
) -> Result<Json<DeviceLinkStartResponse>, ControlPlaneRefusal> {
    let clock = routes.clock;
    let outcome = caller
        .run_step(&routes.store, move |store, caller| {
            let now = clock()?;
            if now >= caller.claims.expires_at {
                return Ok(Err(ControlPlaneRefusal::Unauthenticated(
                    AuthenticationFault::TokenExpired,
                )));
            }
            if comparison(
                store,
                &caller.claims.user_id,
                caller.machine_id.as_ref(),
                caller.device_id.as_ref(),
            )?
            .is_none()
            {
                return Ok(Err(ControlPlaneRefusal::refuse_statement()));
            }
            let expires = Timestamp::from_second(
                now.as_second()
                    + i64::try_from(LINK_LIFETIME_SECONDS).expect("five minutes fits i64"),
            )?;
            let pairing_id = PairingId::new(URL_SAFE_NO_PAD.encode(read_random_bytes()?))
                .expect("32 random bytes fit a pairing id");
            // An unclaimed reservation never issued a token. Its deletion also
            // removes the expired receipt through the family foreign key.
            store.execute(
                "DELETE FROM refresh_token_families WHERE family_id IN (\
                 SELECT family_id FROM device_links WHERE expires_at <= ?1 \
                 AND confirmed_by IS NOT NULL AND claimed_at IS NULL)",
                &[SqlValue::Integer(now.as_second())],
            )?;
            store.execute(
                "DELETE FROM device_links WHERE expires_at <= ?1",
                &[SqlValue::Integer(now.as_second())],
            )?;
            store.execute(
                "INSERT INTO device_links (pairing_id, family_id, expires_at) \
                 VALUES (?1, ?2, ?3)",
                &[
                    SqlValue::Text(pairing_id.as_str().to_owned()),
                    SqlValue::Text(caller.claims.family_id.clone()),
                    SqlValue::Integer(expires.as_second()),
                ],
            )?;
            Ok(Ok(DeviceLinkStartResponse {
                pairing_id,
                expires_at: WireInstant::from_timestamp(expires)
                    .expect("the clock reads a four-digit year"),
            }))
        })
        .await;
    settle(request_id.as_deref(), outcome).map(Json)
}

/// The original client receives the proposal for its local comparison. A wake
/// always re-enters through the same sign-in and expiration checks.
pub(super) async fn read<S: SharedAccountStore, V, L>(
    State(routes): State<AccountRoutes<S, V, L>>,
    request_id: Option<Extension<RequestId>>,
    caller: SignedInUser,
    ReceivedJson(request): ReceivedJson<DeviceLinkReadRequest>,
) -> Result<Json<DeviceLinkPending>, ControlPlaneRefusal> {
    let mut listener = Some(routes.pairings.listen(&request.pairing_id));
    let clock = routes.clock;
    loop {
        let id = request.pairing_id.clone();
        let outcome = caller
            .run_step(&routes.store, move |store, caller| {
                let now = clock()?;
                let row = match owned(store, &id, caller, now)? {
                    Ok(row) => row,
                    Err(error) => return Ok(Err(error)),
                };
                let pending = row.pending()?;
                if let DeviceLinkPending::Redeemed {
                    ref statement_head, ..
                } = pending
                    && statement_chain::head(store, &row.user_id)?.as_ref() != Some(statement_head)
                {
                    return Ok(Err(ControlPlaneRefusal::refuse_statement()));
                }
                let deadline =
                    Timestamp::from_second(row.expires_at)?.min(caller.claims.expires_at);
                Ok(Ok((pending, deadline, now)))
            })
            .await;
        let (pending, deadline, now) = settle(request_id.as_deref(), outcome)?;
        if let DeviceLinkPending::Waiting {} = pending
            && let Some(waiter) = listener.take()
        {
            waiter.wait(deadline, now).await;
        } else {
            return Ok(Json(pending));
        }
    }
}

/// Cancel only an uncommitted link. Never report cancellation after a successful append.
pub(super) async fn cancel<S: SharedAccountStore, V, L>(
    State(routes): State<AccountRoutes<S, V, L>>,
    request_id: Option<Extension<RequestId>>,
    caller: SignedInUser,
    ReceivedJson(request): ReceivedJson<DeviceLinkCancelRequest>,
) -> Result<Json<EmptyPayload>, ControlPlaneRefusal> {
    let clock = routes.clock;
    let id = request.pairing_id.clone();
    let outcome = caller
        .run_step(&routes.store, move |store, caller| {
            let row = match owned(store, &id, caller, clock()?)? {
                Ok(row) => row,
                Err(error) => return Ok(Err(error)),
            };
            if row.statement.is_some() {
                return Ok(Err(ControlPlaneRefusal::refuse_statement()));
            }
            store.execute(
                "DELETE FROM device_links WHERE pairing_id = ?1",
                &[SqlValue::Text(id.into_string())],
            )?;
            Ok(Ok(EmptyPayload {}))
        })
        .await;
    let result = settle(request_id.as_deref(), outcome)?;
    routes.pairings.changed(&request.pairing_id);
    Ok(Json(result))
}

/// A committed confirmation is an idempotent receipt for the same sign-in and
/// exact signed statement. A different proposal can never reuse the id.
pub(super) async fn confirm<S: SharedAccountStore, V: PasskeyVerifier, L>(
    State(routes): State<AccountRoutes<S, V, L>>,
    request_id: Option<Extension<RequestId>>,
    caller: SignedInUser,
    ReceivedJson(request): ReceivedJson<DeviceLinkConfirmRequest>,
) -> Result<Json<EmptyPayload>, ControlPlaneRefusal> {
    let clock = routes.clock;
    let id = request.pairing_id.clone();
    let signed = request.statement;
    let before = caller
        .run_step(&routes.store, move |store, caller| {
            let row = match owned(store, &id, caller, clock()?)? {
                Ok(row) => row,
                Err(error) => return Ok(Err(error)),
            };
            Ok(Ok(row.receipt()?))
        })
        .await;
    if let Some(previous) = settle(request_id.as_deref(), before)? {
        return confirmed(&previous, &signed).map(Json);
    }
    let statement = match &signed {
        LinkStatement::Device(value) => value.clone().into(),
        LinkStatement::Machine(value) => value.clone().into(),
    };
    let prepared = prepare(&routes, &caller, statement, request_id.as_deref()).await?;
    let id = request.pairing_id.clone();
    let outcome = caller
        .run_update(&routes, move |store, caller, changes| {
            let now = clock()?;
            let row = match owned(store, &id, caller, now)? {
                Ok(row) => row,
                Err(error) => return Ok(Err(error)),
            };
            if let Some(previous) = row.receipt()? {
                return Ok(confirmed(&previous, &signed));
            }
            let DeviceLinkPending::Redeemed {
                proposal,
                proof_key_thumbprint,
                machine_keys,
                statement_head,
            } = row.pending()?
            else {
                return Ok(Err(ControlPlaneRefusal::refuse_statement()));
            };
            if !prepared.current(store, caller)?
                || !row
                    .comparison(store)?
                    .is_some_and(|current| current.machine_keys == machine_keys)
                || !signed.matches_proposal(&proposal, &statement_head)
            {
                return Ok(Err(ControlPlaneRefusal::refuse_statement()));
            }
            let Some(owner) = enrollment::register(store, &row.user_id, &signed, &proposal, now)?
            else {
                return Ok(Err(ControlPlaneRefusal::refuse_statement()));
            };
            prepared.append(store, changes)?;
            let (family, _) = open_family(
                store,
                &row.user_id,
                Some(owner),
                proof_key_thumbprint.as_str(),
                now,
            )?;
            // Once committed, revoking the opener leaves the new peer trusted.
            // Its receipt follows the new family and ends with that family.
            store.execute(
                "UPDATE device_links SET statement = ?2, confirmed_by = family_id, \
                 family_id = ?3 WHERE pairing_id = ?1",
                &[
                    SqlValue::Text(id.into_string()),
                    SqlValue::Text(
                        serde_json::to_string(&signed)
                            .map_err(crate::account_store::AccountStoreError::from)?,
                    ),
                    SqlValue::Text(family),
                ],
            )?;
            Ok(Ok(EmptyPayload {}))
        })
        .await;
    let result = settle(request_id.as_deref(), outcome)?;
    routes.pairings.changed(&request.pairing_id);
    Ok(Json(result))
}

fn confirmed(
    previous: &LinkStatement,
    signed: &LinkStatement,
) -> Result<EmptyPayload, ControlPlaneRefusal> {
    (previous == signed)
        .then_some(EmptyPayload {})
        .ok_or_else(ControlPlaneRefusal::refuse_statement)
}

fn owned(
    store: &impl AccountStore,
    id: &PairingId,
    caller: &SignedInUser,
    now: Timestamp,
) -> RouteOutcome<Pairing> {
    if now >= caller.claims.expires_at {
        return Ok(Err(ControlPlaneRefusal::Unauthenticated(
            AuthenticationFault::TokenExpired,
        )));
    }
    Ok(Pairing::read(store, id, now)?
        .filter(|row| row.owner_family_id == caller.claims.family_id)
        .ok_or_else(ControlPlaneRefusal::refuse_expired_link))
}
