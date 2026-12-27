//! The account negotiates a connection under the same sign-in check as registration.
//! Only the machine that owns the target may open its listener. A different machine is
//! a channel peer, just like a linked phone or browser.

use axum::Json;
use axum::extract::{Extension, State};
use axum::http::HeaderMap;
use sidekicks_contracts::channel::PeerId;
use sidekicks_contracts::jsonrpc::issue::{Issue, IssuePathSegment};
use sidekicks_contracts::machine::id::MachineId;
use sidekicks_contracts::relay::negotiation::{
    RELAY_CONNECT_PATH, RELAY_TOKEN_SECONDS, RelayNegotiationRequest, RelayNegotiationResponse,
    RelayTransport,
};
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::wire::text::FreeFormText;

use super::devices::snapshot;
use super::machine::read_enrollment;
use super::token::connection::Pair;
use super::token::issuer::TokenIssueError;
use super::{AccountRoutes, RouteOutcome, settle};
use crate::account_store::{AccountStore, SharedAccountStore};
use crate::relay::{self, Admission};
use crate::server::received_json::ReceivedJson;
use crate::server::router::{ControlPlaneRefusal, RequestId, SignedInUser};

impl<S: SharedAccountStore, V, L> AccountRoutes<S, V, L> {
    /// A WebSocket handshake is a separate request. Check the signed route, family and
    /// current enrollment before upgrading, then check permission at admission too.
    pub(crate) async fn check_connection(
        &self,
        path: &str,
        headers: &HeaderMap,
    ) -> Result<Admission, ControlPlaneRefusal> {
        let settings = self.read_settings(None)?;
        let now = (self.clock)()
            .map_err(|error| ControlPlaneRefusal::refuse_internal_failure(None, &error))?;
        let admission = relay::verify(
            settings.token_keys.connection_verifier(),
            path,
            headers,
            now,
        )?;
        let check = admission.clone();
        let outcome = self
            .store
            .run_step(move |store| check.authorized(store, now))
            .await;
        settle(None, outcome)?;
        Ok(admission)
    }
}

impl Admission {
    /// Reuse the account writer's live grant check without consuming another DPoP proof.
    pub(super) fn authorized(
        &self,
        store: &impl AccountStore,
        now: jiff::Timestamp,
    ) -> RouteOutcome<()> {
        if self.caller.claims.expires_at <= now || !self.caller.authorized(store)? {
            return Ok(Err(ControlPlaneRefusal::refuse_relay_authentication()));
        }
        Ok(
            permitted_pair(store, &self.caller, self.pair.machine_id.clone())?.and_then(|pair| {
                if pair == self.pair {
                    Ok(())
                } else {
                    Err(ControlPlaneRefusal::refuse_relay_authentication())
                }
            }),
        )
    }
}

/// Issue one token for the selected pair without opening a socket or moving a machine.
pub(super) async fn negotiate<S: SharedAccountStore, V, L>(
    State(routes): State<AccountRoutes<S, V, L>>,
    request_id: Option<Extension<RequestId>>,
    #[cfg(target_arch = "wasm32")] edge: Option<Extension<worker::Cf>>,
    caller: SignedInUser,
    ReceivedJson(request): ReceivedJson<RelayNegotiationRequest>,
) -> Result<Json<RelayNegotiationResponse>, ControlPlaneRefusal> {
    if !request
        .transport_preferences
        .as_slice()
        .iter()
        .any(|name| name.as_str() == RelayTransport::TEXT)
    {
        return Err(ControlPlaneRefusal::ParamsInvalid {
            issues: vec![Issue {
                path: vec![IssuePathSegment::Member("transportPreferences".to_owned())],
                message: "Offer WebSocket to connect to this relay.".to_owned(),
                params: None,
            }],
        });
    }
    let settings = routes.read_settings(request_id.as_deref())?;
    let clock = routes.clock;
    #[cfg(target_arch = "wasm32")]
    let continent = edge.and_then(|edge| edge.continent());
    #[cfg(all(feature = "self-host", not(target_arch = "wasm32")))]
    let delegated = routes.delegated_zone;
    let outcome = caller
        .run_step(&routes.store, move |store, caller| {
            let pair = match permitted_pair(store, caller, request.machine_id)? {
                Ok(pair) => pair,
                Err(refusal) => return Ok(Err(refusal)),
            };
            #[cfg(target_arch = "wasm32")]
            let (forwarding_object, stun) = {
                let Some(name) = object_name(store, &pair, continent)? else {
                    return Ok(Err(ControlPlaneRefusal::MachineUnreachable));
                };
                (Some(name), "stun.cloudflare.com:3478".to_owned())
            };
            #[cfg(not(target_arch = "wasm32"))]
            let (forwarding_object, stun) =
                (None, format!("{}:3478", settings.relying_party_id.as_str()));
            // The same transaction already verified the target's current enrollment
            // and permission. A LAN relay or an undelegated host advertises no zone.
            #[cfg(all(feature = "self-host", not(target_arch = "wasm32")))]
            let web_port_zone = if delegated {
                sidekicks_contracts::machine::zone::MachineZone::new(
                    &pair.machine_id,
                    settings.relying_party_id.as_str(),
                )
                .and_then(|zone| sidekicks_contracts::relay::Hostname::new(zone.name().to_owned()))
            } else {
                None
            };
            #[cfg(any(not(feature = "self-host"), target_arch = "wasm32"))]
            let web_port_zone = None;
            let (assertion, connection_token) =
                settings
                    .token_keys
                    .connection_issuer()
                    .issue(&caller.claims, &pair, clock()?)?;
            let mut endpoint = settings.origin.clone();
            endpoint
                .set_scheme("wss")
                .map_err(|()| TokenIssueError::Form)?;
            endpoint.set_path(&format!("{RELAY_CONNECT_PATH}{assertion}"));
            Ok(Ok(RelayNegotiationResponse {
                relay_endpoint: FreeFormText::new(endpoint.into())
                    .map_err(|_error| TokenIssueError::Form)?,
                forwarding_object,
                web_port_zone,
                stun_address: FreeFormText::new(stun).map_err(|_error| TokenIssueError::Form)?,
                transport_protocol: RelayTransport::Value,
                connection_token,
                ttl: SafeInt::new(RELAY_TOKEN_SECONDS).ok_or(TokenIssueError::Form)?,
            }))
        })
        .await;
    settle(request_id.as_deref(), outcome).map(Json)
}

/// Derive both endpoints inside the authorized store step, including at upgrade. A passkey
/// sign-in alone does not confer a device identity.
fn permitted_pair(
    store: &impl AccountStore,
    caller: &SignedInUser,
    machine_id: MachineId,
) -> RouteOutcome<Pair> {
    let Some(peer) = Pair::identity(caller.machine_id.as_ref(), caller.device_id.as_ref()) else {
        return Ok(Err(ControlPlaneRefusal::refuse_machine_access()));
    };
    let pair = Pair { peer, machine_id };
    Ok(pair
        .permission(store, &caller.claims.user_id)?
        .map(|()| pair))
}

impl Pair {
    /// Apply the same enrollment and opt-in checks at negotiation, admission and recovery.
    pub(super) fn permission(
        &self,
        store: &impl AccountStore,
        user: &str,
    ) -> Result<Result<(), ControlPlaneRefusal>, crate::account_store::AccountStoreError> {
        let denied = || Ok(Err(ControlPlaneRefusal::refuse_machine_access()));
        let Some(target) = read_enrollment(store, user, &self.machine_id)? else {
            return denied();
        };
        match &self.peer {
            PeerId::Device { device_id } => {
                if !snapshot::is_linked(store, user, device_id)? {
                    return denied();
                }
            }
            PeerId::Machine { machine_id } => {
                if !self.listener()
                    && !read_enrollment(store, user, machine_id)?
                        .is_some_and(|source| source.enabled)
                {
                    return denied();
                }
            }
        }
        if !target.enabled {
            return Ok(Err(ControlPlaneRefusal::refuse_remote_control_off()));
        }
        Ok(Ok(()))
    }
}

/// The visitor's region never chooses where a machine lives. Only an authenticated
/// listening connection may establish a new region.
#[cfg(target_arch = "wasm32")]
pub(crate) fn object_name(
    store: &impl AccountStore,
    pair: &Pair,
    continent: Option<String>,
) -> Result<Option<FreeFormText<512>>, crate::account_store::AccountStoreError> {
    use crate::account_store::SqlValue;

    #[derive(serde::Deserialize)]
    struct Location {
        forwarding_region: Option<String>,
    }

    let region = if pair.listener() {
        continent
    } else {
        store
            .query::<Location>(
                "SELECT forwarding_region FROM machines WHERE machine_id = ?1",
                &[SqlValue::Text(pair.machine_id.as_str().to_owned())],
            )?
            .pop()
            .and_then(|row| row.forwarding_region)
    };
    let Some(code) = region.filter(|s| s.len() == 2 && s.bytes().all(|b| b.is_ascii_uppercase()))
    else {
        return Ok(None);
    };
    Ok(FreeFormText::new(format!("{code}:{}", pair.machine_id.as_str())).ok())
}

/// Serve a WebSocket on the single-process relay. The Worker routes upgrades at the edge.
#[cfg(not(target_arch = "wasm32"))]
pub(super) async fn upgrade<S: SharedAccountStore, V, L>(
    State(routes): State<AccountRoutes<S, V, L>>,
    uri: axum::http::Uri,
    headers: HeaderMap,
    websocket: Result<
        axum::extract::WebSocketUpgrade,
        axum::extract::ws::rejection::WebSocketUpgradeRejection,
    >,
) -> Result<axum::response::Response, ControlPlaneRefusal> {
    use sidekicks_contracts::relay::forwarding::MAX_ENVELOPE_BYTES;
    use sidekicks_contracts::relay::negotiation::RELAY_SUBPROTOCOL;

    let websocket =
        websocket.map_err(|_error| ControlPlaneRefusal::refuse_relay_authentication())?;
    if uri.query().is_some() {
        return Err(ControlPlaneRefusal::refuse_relay_authentication());
    }
    let admission = routes.check_connection(uri.path(), &headers).await?;
    let sockets = routes.sockets();
    Ok(websocket
        .protocols([RELAY_SUBPROTOCOL])
        .max_frame_size(MAX_ENVELOPE_BYTES)
        .max_message_size(MAX_ENVELOPE_BYTES)
        .write_buffer_size(0)
        .max_write_buffer_size(MAX_ENVELOPE_BYTES * 2)
        .on_upgrade(move |stream| relay::native::serve(sockets, admission, stream)))
}
