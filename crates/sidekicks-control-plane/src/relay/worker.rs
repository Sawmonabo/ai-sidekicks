//! Private Durable Object calls for the WebSocket upgrade. Only the edge reaches the
//! forwarding namespace for the first request, so placement follows the actual machine.
//! The account verifies the signed route both before placement and after socket acceptance.

use std::collections::{BTreeMap, HashSet};
use std::sync::{Arc, Mutex, PoisonError};

use axum::body::Body;
use axum::http::{Response as HttpResponse, header};
use axum::response::IntoResponse;
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use serde::{Deserialize, Serialize};
use sidekicks_contracts::relay::forwarding::{Envelope, Route};
use sidekicks_contracts::relay::negotiation::RELAY_CONNECT_PATH;
use worker::{Env, HttpRequest, Method, Request, RequestInit, Response, Result, Stub};

use super::{Connection, End};
use crate::account::relay::object_name;
use crate::account::token::connection::Pair;
use crate::account_store::{AccountObjectStore, AccountStore, AccountStoreError, SqlValue};
use crate::server::host::account_stub;
use crate::server::router::ControlPlaneRefusal;
use crate::worker::WorkerRoutes;

mod forwarder;

const PROTOCOL: &str = "Sec-WebSocket-Protocol";
const REGION: &str = "X-Relay-Region";
const PLACEMENT: &str = "X-Relay-Placement";
const DROP: &str = "/disconnect";
const RETIRE: &str = "/retire";
const LIST: &str = "/live";

#[derive(Serialize, Deserialize)]
struct Placement {
    object: String,
    listener: Route,
    route: Route,
    user: String,
}

impl Placement {
    fn decode(data: &[u8]) -> Result<Self> {
        let bytes = URL_SAFE_NO_PAD
            .decode(data)
            .map_err(|_error| worker::Error::BadEncoding)?;
        Ok(serde_json::from_slice(&bytes)?)
    }
}

/// An in-flight admission already has a private tag. Listing it here prevents an
/// overlapping read from retiring it before its attachment is published.
#[derive(Default, Serialize, Deserialize)]
pub(crate) struct Live {
    active: Vec<Connection>,
    opening: Vec<Route>,
}

impl Live {
    /// A read can retire only the exact prior route that the forwarder no longer owns.
    pub(crate) fn routes(self) -> HashSet<Route> {
        self.active
            .into_iter()
            .map(|s| s.route)
            .chain(self.opening)
            .collect()
    }
}

#[derive(Serialize, Deserialize)]
struct Disconnect {
    user: String,
    route: Route,
}

/// Handles a private closure to one exact socket. No Worker handles cross the writer.
pub(crate) struct Outlet {
    /// The machine's actual forwarding object.
    pub(crate) name: String,
    /// Tag attached by the object before the account publishes this connection.
    pub(crate) route: Route,
    /// A changed listener invalidates a pending device admission.
    pub(crate) listener: Route,
    retired: Retirements,
}

#[derive(Serialize, Deserialize)]
struct Retire {
    route: Route,
    end: End,
}

/// Only the account writer appends here. Flush after commit and before answering the request.
#[derive(Default, Clone)]
pub(crate) struct Retirements(Arc<Mutex<BTreeMap<String, Vec<Retire>>>>);

impl Outlet {
    /// Confirm that the object's name still matches the account's selection. A pending
    /// device can lose this race to a machine reconnecting from another continent.
    pub(crate) fn claim(
        &self,
        store: &impl AccountStore,
        pair: &Pair,
        user: &str,
    ) -> std::result::Result<bool, AccountStoreError> {
        let Some((continent, _)) = self.name.split_once(':') else {
            return Ok(false);
        };
        if object_name(store, pair, Some(continent.to_owned()))?
            .as_ref()
            .map(|n| n.as_str())
            != Some(self.name.as_str())
        {
            return Ok(false);
        }
        if pair.listener() {
            store.execute(
                "UPDATE machines SET forwarding_region = ?1 WHERE user_id = ?2 AND machine_id = ?3",
                &[
                    SqlValue::Text(continent.to_owned()),
                    SqlValue::Text(user.to_owned()),
                    SqlValue::Text(pair.machine_id.as_str().to_owned()),
                ],
            )?;
        }
        Ok(true)
    }

    /// Revocation and supersession share the same ordered list of close instructions.
    pub(crate) fn close(&self, socket: &Connection, end: End) {
        self.retired
            .0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .entry(self.name.clone())
            .or_default()
            .push(Retire {
                route: socket.route,
                end,
            });
    }
}

impl Retirements {
    /// Restore the return path from the live sockets, never from a persisted presence bit.
    pub(crate) fn outlet(&self, name: String, route: Route, listener: Route) -> Outlet {
        Outlet {
            name,
            route,
            listener,
            retired: self.clone(),
        }
    }

    /// Close all affected connections before completing a mutation. A repeated command
    /// cannot close a later incarnation, even if an earlier response was lost.
    pub(crate) async fn flush(&self, env: &Env) -> Result<()> {
        let changes = std::mem::take(&mut *self.0.lock().unwrap_or_else(PoisonError::into_inner));
        let mut failed = false;
        let requests = changes.into_iter().map(|(name, batch)| async move {
            let sent = async {
                let response = forwarding(env, &name)?
                    .fetch_with_request(post(RETIRE, &batch)?)
                    .await?;
                Ok::<_, worker::Error>(response.status_code() == 200)
            }
            .await;
            if !matches!(sent, Ok(true)) {
                self.0
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .entry(name)
                    .or_default()
                    .extend(batch);
                return false;
            }
            true
        });
        for sent in futures::future::join_all(requests).await {
            failed |= !sent;
        }
        if failed {
            return Err(worker::Error::RustError(
                "forwarding object did not confirm close".into(),
            ));
        }
        Ok(())
    }
}

fn forwarding(env: &Env, name: &str) -> Result<Stub> {
    env.durable_object("FORWARDING")?.get_by_name(name)
}

fn post(path: &str, payload: &impl Serialize) -> Result<Request> {
    let mut init = RequestInit::new();
    init.with_method(Method::Post)
        .with_body(Some(serde_json::to_string(payload)?.into()));
    Request::new_with_init(&format!("https://internal{path}"), &init)
}

/// Read current sockets, including hibernating ones. This is never a periodic wakeup.
pub(crate) async fn live(env: &Env, name: &str) -> Result<Live> {
    let request = Request::new(&format!("https://internal{LIST}"), Method::Get)?;
    let mut response = forwarding(env, name)?.fetch_with_request(request).await?;
    response.json().await
}

fn handshake(path: &str, method: Method, protocol: &str) -> Result<Request> {
    let mut request = Request::new(&format!("https://internal{path}"), method)?;
    request.headers_mut()?.set(PROTOCOL, protocol)?;
    Ok(request)
}

/// Construct fresh internal requests. Supplied headers cannot select another region,
/// supply a private placement, request a close or choose an object directly.
pub(crate) async fn upgrade(env: &Env, request: HttpRequest) -> Result<HttpResponse<Body>> {
    let path = request.uri().path();
    let credential = request
        .headers()
        .get(header::SEC_WEBSOCKET_PROTOCOL)
        .and_then(|h| h.to_str().ok());
    let valid = request.method() == axum::http::Method::GET
        && request.uri().query().is_none()
        && request
            .headers()
            .get(header::UPGRADE)
            .is_some_and(|v| v.as_bytes().eq_ignore_ascii_case(b"websocket"))
        && request
            .headers()
            .get_all(header::SEC_WEBSOCKET_PROTOCOL)
            .iter()
            .count()
            == 1
        && path.strip_prefix(RELAY_CONNECT_PATH).is_some_and(|id| {
            id.len() <= 4096
                && !id.is_empty()
                && id
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
        });
    let Some(protocol) = credential.filter(|value| valid && value.len() <= 5500) else {
        return Ok(ControlPlaneRefusal::refuse_relay_authentication().into_response());
    };
    let mut check = handshake(path, Method::Get, protocol)?;
    if let Some(continent) = request
        .extensions()
        .get::<worker::Cf>()
        .and_then(worker::Cf::continent)
    {
        check.headers_mut()?.set(REGION, &continent)?;
    }
    let mut placement = account_stub(env)?.fetch_with_request(check).await?;
    if placement.status_code() != 200 {
        return Ok(worker::HttpResponse::try_from(placement)?.map(Body::new));
    }
    let placement = placement.json::<Placement>().await?;
    let mut socket = handshake(path, Method::Get, protocol)?;
    socket.headers_mut()?.set("Upgrade", "websocket")?;
    socket.headers_mut()?.set(
        PLACEMENT,
        &URL_SAFE_NO_PAD.encode(serde_json::to_vec(&placement)?),
    )?;
    let response = forwarding(env, &placement.object)?
        .fetch_with_request(socket)
        .await?;
    Ok(worker::HttpResponse::try_from(response)?.map(Body::new))
}

/// The account object exposes these paths only through its private binding.
pub(crate) async fn account(
    routes: &WorkerRoutes,
    store: &AccountObjectStore,
    retired: &Retirements,
    mut request: Request,
) -> Result<Response> {
    if request.path() == DROP {
        let Disconnect { user, route } = request.json().await?;
        return match routes.sockets().disconnected(user, [route]).await {
            Ok(()) => Response::empty(),
            Err(error) => Response::try_from(
                ControlPlaneRefusal::refuse_internal_failure(None, &error).into_response(),
            ),
        };
    }
    let request = HttpRequest::try_from(request)?;
    let admission = match routes
        .check_connection(request.uri().path(), request.headers())
        .await
    {
        Ok(accepted) => accepted,
        Err(refusal) => return Response::try_from(refusal.into_response()),
    };
    if request.method() == axum::http::Method::GET {
        let region = crate::server::host::read_header_text(&request, REGION);
        let name = match object_name(store, &admission.pair, region) {
            Ok(Some(name)) => name,
            Ok(None) => {
                return Response::try_from(ControlPlaneRefusal::MachineUnreachable.into_response());
            }
            Err(error) => {
                return Response::try_from(
                    ControlPlaneRefusal::refuse_internal_failure(None, &error).into_response(),
                );
            }
        };
        let user = admission.caller.claims.user_id;
        let route = Envelope::open(admission.pair.peer.clone()).route;
        let listener = if admission.pair.listener() {
            route
        } else if let Some(active) = routes.sockets().listener(&user, &admission.pair.machine_id) {
            active
        } else {
            return Response::try_from(ControlPlaneRefusal::MachineUnreachable.into_response());
        };
        return Response::from_json(&Placement {
            object: name.as_str().to_owned(),
            listener,
            route,
            user,
        });
    }
    let data = request
        .headers()
        .get(PLACEMENT)
        .ok_or(worker::Error::BadEncoding)?;
    let placement = Placement::decode(data.as_bytes())?;
    if placement.user != admission.caller.claims.user_id
        || (placement.listener == placement.route) != admission.pair.listener()
    {
        return Response::try_from(
            ControlPlaneRefusal::refuse_relay_authentication().into_response(),
        );
    }
    let outlet = retired.outlet(placement.object, placement.route, placement.listener);
    match routes.sockets().connect(admission, outlet).await {
        Ok(socket) => Response::from_json(&socket),
        Err(refusal) => Response::try_from(refusal.into_response()),
    }
}

/// Private account paths. The edge never forwards a caller's method or private headers here.
pub(crate) fn internal(path: &str) -> bool {
    path == DROP || path.starts_with(RELAY_CONNECT_PATH)
}

/// Reconstitute the account's revocation index from the sockets themselves. The
/// registration selects a forwarding object but never asserts that it is online.
pub(crate) async fn restore(
    env: &Env,
    routes: &WorkerRoutes,
    store: &AccountObjectStore,
    retired: &Retirements,
) -> Result<()> {
    use futures::stream::{self, StreamExt, TryStreamExt};
    #[derive(Deserialize)]
    struct Machine {
        user_id: String,
        machine_id: String,
        forwarding_region: String,
    }
    let read_error = |error: AccountStoreError| worker::Error::RustError(error.to_string());
    let machines = store
        .query::<Machine>(
            "SELECT user_id, machine_id, forwarding_region FROM machines \
             WHERE forwarding_region IS NOT NULL",
            &[],
        )
        .map_err(read_error)?;
    let active = stream::iter(machines)
        .map(|machine| async move {
            let name = format!("{}:{}", machine.forwarding_region, machine.machine_id);
            let mut active = live(env, &name).await?.active;
            active.retain(|socket| {
                socket.user == machine.user_id
                    && socket.pair.machine_id.as_str() == machine.machine_id
                    && socket.object == name
            });
            Ok::<_, worker::Error>(active)
        })
        .buffer_unordered(4)
        .try_collect::<Vec<_>>()
        .await?;
    routes
        .sockets()
        .restore(active.into_iter().flatten().collect(), retired.clone())
        .await
        .map_err(read_error)?;
    retired.flush(env).await
}
