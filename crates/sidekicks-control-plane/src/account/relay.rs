//! The account negotiates a connection under the same sign-in check as registration.
//! Only the machine that owns the target may open its listener. A different machine is
//! a channel peer, just like a linked phone or browser.

use axum::Json;
use axum::extract::{Extension, State};
use sidekicks_contracts::channel::PeerId;
use sidekicks_contracts::jsonrpc::issue::{Issue, IssuePathSegment};
use sidekicks_contracts::machine::id::MachineId;
use sidekicks_contracts::relay::negotiation::{
    RELAY_TOKEN_SECONDS, RelayNegotiationRequest, RelayNegotiationResponse, RelayTransport,
};
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::wire::text::FreeFormText;

use super::devices::snapshot;
use super::machine::read_enrollment;
use super::token::connection::Pair;
use super::token::issuer::TokenIssueError;
use super::{AccountRoutes, RouteOutcome, settle};
use crate::account_store::{AccountStore, SharedAccountStore};
use crate::server::received_json::ReceivedJson;
use crate::server::router::{ControlPlaneRefusal, RequestId, SignedInUser};

/// The public upgrade route never carries a token in its URL.
pub(crate) const CONNECT: &str = "/relay.connect/";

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
            let (assertion, connection_token) =
                settings
                    .token_keys
                    .connection_issuer()
                    .issue(&caller.claims, &pair, clock()?)?;
            let mut endpoint = settings.origin.clone();
            endpoint
                .set_scheme("wss")
                .map_err(|()| TokenIssueError::Form)?;
            endpoint.set_path(&format!("{CONNECT}{assertion}"));
            Ok(Ok(RelayNegotiationResponse {
                relay_endpoint: FreeFormText::new(endpoint.into())
                    .map_err(|_error| TokenIssueError::Form)?,
                forwarding_object,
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
    let user = &caller.claims.user_id;
    let denied = || Ok(Err(ControlPlaneRefusal::refuse_machine_access()));
    let Some(target) = read_enrollment(store, user, &machine_id)? else {
        return denied();
    };
    let peer = match (&caller.machine_id, &caller.device_id) {
        (Some(id), None) => PeerId::Machine {
            machine_id: id.clone(),
        },
        (None, Some(id)) if snapshot::is_linked(store, user, id)? => PeerId::Device {
            device_id: id.clone(),
        },
        _ => return denied(),
    };
    let pair = Pair { peer, machine_id };
    if !pair.listener()
        && let PeerId::Machine { machine_id } = &pair.peer
    {
        let Some(source) = read_enrollment(store, user, machine_id)? else {
            return denied();
        };
        if !source.enabled {
            return denied();
        }
    }
    if !target.enabled {
        return Ok(Err(ControlPlaneRefusal::refuse_remote_control_off()));
    }
    Ok(Ok(pair))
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
