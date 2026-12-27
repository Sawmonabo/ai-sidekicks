//! A linked device registers only its own destination. An enabled machine on the same
//! account can submit one sealed notice. No account writer waits for a push service.

use axum::Json;
use axum::extract::{Extension, State};
use jiff::{SignedDuration, Timestamp};
use serde::Deserialize;
use sidekicks_contracts::device::{DevicePushAddressUpdateRequest, PushPlatform};
use sidekicks_contracts::method_descriptor::EmptyPayload;
use sidekicks_contracts::push::{DevicePushKeyReadResponse, DevicePushSendRequest};
use sidekicks_contracts::trust_statement::DeviceId;

use super::devices::snapshot::is_linked;
use super::machine::read_enrollment;
use super::{AccountRoutes, RouteOutcome, settle};
use crate::account_store::{AccountStore, AccountStoreError, SharedAccountStore, SqlValue};
use crate::server::received_json::ReceivedJson;
use crate::server::router::{ControlPlaneRefusal, RequestId, SignedInUser};
use delivery::Delivery;

mod credentials;
mod delivery;
#[cfg(not(target_arch = "wasm32"))]
mod native;
#[cfg(target_arch = "wasm32")]
mod worker;

#[cfg(not(target_arch = "wasm32"))]
use native as transport;
#[cfg(target_arch = "wasm32")]
use worker as transport;

pub(super) use credentials::Credentials;

/// Only the public point goes to the browser creating its subscription.
pub(super) async fn key<S: SharedAccountStore, V, L>(
    State(routes): State<AccountRoutes<S, V, L>>,
    request_id: Option<Extension<RequestId>>,
    caller: SignedInUser,
    ReceivedJson(_): ReceivedJson<EmptyPayload>,
) -> Result<Json<DevicePushKeyReadResponse>, ControlPlaneRefusal> {
    let settings = routes.read_settings(request_id.as_deref())?;
    let outcome = caller
        .run_step(&routes.store, move |store, caller| {
            if linked_device(store, caller)?.is_none() {
                return Ok(Err(ControlPlaneRefusal::refuse_push()));
            }
            Ok(settings
                .push
                .public_key()
                .map(|application_server_key| DevicePushKeyReadResponse {
                    application_server_key,
                })
                .ok_or_else(ControlPlaneRefusal::refuse_push))
        })
        .await;
    settle(request_id.as_deref(), outcome).map(Json)
}

/// Resolve only the device on this authenticated family.
fn linked_device<'a>(
    store: &impl AccountStore,
    caller: &'a SignedInUser,
) -> Result<Option<&'a DeviceId>, AccountStoreError> {
    let Some(id) = &caller.device_id else {
        return Ok(None);
    };
    Ok(is_linked(store, &caller.claims.user_id, id)?.then_some(id))
}

/// A repeated subscription at the same address still supersedes earlier failures.
/// Make registration time advance even for two updates in the same millisecond.
pub(super) async fn update<S: SharedAccountStore, V, L>(
    State(routes): State<AccountRoutes<S, V, L>>,
    request_id: Option<Extension<RequestId>>,
    caller: SignedInUser,
    ReceivedJson(request): ReceivedJson<DevicePushAddressUpdateRequest>,
) -> Result<Json<EmptyPayload>, ControlPlaneRefusal> {
    let (platform, address) = match &request {
        DevicePushAddressUpdateRequest::Apns { address } => (PushPlatform::Apns, address.as_str()),
        DevicePushAddressUpdateRequest::WebPush { address } => {
            (PushPlatform::WebPush, address.as_str())
        }
    };
    delivery::endpoint(platform, address).ok_or_else(ControlPlaneRefusal::refuse_push)?;
    let address = address.to_owned();
    let clock = routes.clock;
    let outcome = caller
        .run_update(&routes, move |store, caller, _| {
            let Some(id) = linked_device(store, caller)? else {
                return Ok(Err(ControlPlaneRefusal::refuse_push()));
            };
            store.execute(
                "UPDATE devices SET push_platform = ?3, push_address = ?4, \
                 push_registered_at_ms = MAX(?5, COALESCE(push_registered_at_ms + 1, ?5)) \
                 WHERE user_id = ?1 AND device_id = ?2 AND revoked_at IS NULL",
                &[
                    SqlValue::Text(caller.claims.user_id.clone()),
                    SqlValue::Text(id.as_str().to_owned()),
                    platform_value(platform),
                    SqlValue::Text(address),
                    SqlValue::Integer(clock()?.as_millisecond()),
                ],
            )?;
            Ok(Ok(EmptyPayload {}))
        })
        .await;
    settle(request_id.as_deref(), outcome).map(Json)
}

/// Match the registration column's closed platform set.
fn platform_value(platform: PushPlatform) -> SqlValue {
    SqlValue::Text(
        match platform {
            PushPlatform::Apns => "apns",
            PushPlatform::WebPush => "webPush",
        }
        .to_owned(),
    )
}

/// A single registration on a linked device, including its replacement boundary.
#[derive(Deserialize, PartialEq, Eq)]
struct Registration {
    /// Selects the provider that issued the address.
    push_platform: PushPlatform,
    /// The opaque APNs token or Web Push endpoint.
    push_address: String,
    /// Strictly increasing registration time on this device.
    push_registered_at_ms: i64,
}

impl Registration {
    /// Bind the sending machine and destination to the same verified account.
    fn current(
        store: &impl AccountStore,
        caller: &SignedInUser,
        device: &DeviceId,
    ) -> RouteOutcome<Self> {
        let user = &caller.claims.user_id;
        let Some(machine) = &caller.machine_id else {
            return Ok(Err(ControlPlaneRefusal::refuse_push()));
        };
        if !read_enrollment(store, user, machine)?.is_some_and(|record| record.enabled)
            || !is_linked(store, user, device)?
        {
            return Ok(Err(ControlPlaneRefusal::refuse_push()));
        }
        Ok(store
            .query(
                "SELECT push_platform, push_address, push_registered_at_ms FROM devices \
                 WHERE user_id = ?1 AND device_id = ?2 AND revoked_at IS NULL \
                 AND push_platform IS NOT NULL AND push_address IS NOT NULL \
                 AND push_registered_at_ms IS NOT NULL",
                &[
                    SqlValue::Text(user.clone()),
                    SqlValue::Text(device.as_str().to_owned()),
                ],
            )?
            .pop()
            .ok_or_else(ControlPlaneRefusal::refuse_push))
    }

    /// A permanent expiration is a provider fact, independent of whether the caller
    /// is still signed in. Never clear an address replaced while the post was in flight.
    fn expire(
        self,
        store: &impl AccountStore,
        user: String,
        device: DeviceId,
    ) -> Result<(), AccountStoreError> {
        store.execute(
            "UPDATE devices SET push_address = NULL, push_platform = NULL \
             WHERE user_id = ?1 AND device_id = ?2 AND push_platform = ?3 \
             AND push_address = ?4 AND push_registered_at_ms = ?5",
            &[
                SqlValue::Text(user),
                SqlValue::Text(device.as_str().to_owned()),
                platform_value(self.push_platform),
                SqlValue::Text(self.push_address),
                SqlValue::Integer(self.push_registered_at_ms),
            ],
        )
    }
}

/// Recheck the absolute expiry after signing. Web Push accepts a relative lifetime
/// in whole seconds, including zero for immediate delivery without storage.
fn lifetime(now: Timestamp, expires: Timestamp) -> Result<i64, ControlPlaneRefusal> {
    let remaining = expires.duration_since(now);
    (remaining.is_positive() && remaining <= SignedDuration::from_hours(24))
        .then_some(remaining.as_secs())
        .ok_or_else(ControlPlaneRefusal::refuse_push)
}

/// Sign for the exact push origin, then recheck the grant, switch and address after
/// signing. A replacement never receives a notice prepared for an earlier registration.
pub(super) async fn send<S: SharedAccountStore, V, L>(
    State(routes): State<AccountRoutes<S, V, L>>,
    request_id: Option<Extension<RequestId>>,
    caller: SignedInUser,
    ReceivedJson(request): ReceivedJson<DevicePushSendRequest>,
) -> Result<Json<EmptyPayload>, ControlPlaneRefusal> {
    let id = request_id.as_deref();
    let settings = routes.read_settings(id)?;
    let device = request.device_id.clone();
    let clock = routes.clock;
    let first = caller
        .run_step(&routes.store, move |store, caller| {
            let now = clock()?;
            Ok(Registration::current(store, caller, &device)?
                .map(|registration| (registration, now)))
        })
        .await;
    let (registration, now) = settle(id, first)?;
    let expires = request
        .expires_at
        .timestamp()
        .ok_or_else(ControlPlaneRefusal::refuse_push)?;
    lifetime(now, expires)?;
    let delivery = Delivery::prepare(&settings, &registration, &request, now, expires)
        .await
        .ok_or_else(ControlPlaneRefusal::refuse_push)?;
    let device = request.device_id.clone();
    let check = caller
        .run_update(&routes, move |store, caller, _| {
            let now = clock()?;
            Ok(
                Registration::current(store, caller, &device)?.and_then(|current| {
                    if registration != current {
                        return Err(ControlPlaneRefusal::refuse_push());
                    }
                    Ok((current, lifetime(now, expires)?))
                }),
            )
        })
        .await;
    let (registration, remaining) = settle(id, check)?;
    let result = delivery
        .post(remaining)
        .await
        .ok_or_else(ControlPlaneRefusal::refuse_push)?;
    if result.accepted() {
        return Ok(Json(EmptyPayload {}));
    }
    if result.expired(&registration) {
        let cleanup = routes
            .store
            .run_step(move |store| {
                registration.expire(store, caller.claims.user_id, request.device_id)?;
                Ok(Ok(()))
            })
            .await;
        settle(id, cleanup)?;
    }
    Err(ControlPlaneRefusal::refuse_push())
}
