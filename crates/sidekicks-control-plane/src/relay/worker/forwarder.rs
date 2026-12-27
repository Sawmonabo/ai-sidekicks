//! A hibernatable socket set for one machine in one region. The runtime owns the route
//! index and answers idle pings. Ordinary frames never visit the account or durable storage.

use bytes::Bytes;
use serde::{Deserialize, Serialize};
use sidekicks_contracts::relay::forwarding::{PING, PONG, Route, SILENCE_SECONDS};
use sidekicks_contracts::relay::negotiation::RELAY_SUBPROTOCOL;
use wasm_bindgen::{JsCast, JsValue, prelude::wasm_bindgen};
use worker::{
    Date, DurableObject, Env, Error, Method, Request, Response, Result, State, WebSocket,
    WebSocketIncomingMessage, WebSocketPair, WebSocketRequestResponsePair, durable_object,
};

use super::{
    DROP, Disconnect, LIST, Live, PLACEMENT, PROTOCOL, Placement, RETIRE, Retire, handshake, post,
};
use crate::rate_limit::limiter::read_wall_clock;
use crate::relay::{Connection, End, Transfer};
use crate::server::host::account_stub;

/// The forwarding object has no account keys and never decodes a channel message.
#[durable_object]
pub struct ForwardingObject {
    state: State,
    env: Env,
}

#[derive(Serialize, Deserialize)]
struct Attached {
    socket: Connection,
    received: u64,
}

// worker-sys declares the auto-response setter but omits the paired timestamp getter.
#[wasm_bindgen]
extern "C" {
    type AutoResponseState;
    #[wasm_bindgen(method,catch,js_name=getWebSocketAutoResponseTimestamp)]
    fn last_reply(
        this: &AutoResponseState,
        socket: &JsValue,
    ) -> std::result::Result<Option<js_sys::Date>, JsValue>;
}

fn now() -> Result<u64> {
    let stamp = read_wall_clock().map_err(|e| Error::RustError(e.to_string()))?;
    u64::try_from(stamp.as_millisecond()).map_err(|error| Error::RustError(error.to_string()))
}

fn tag(route: Route) -> Result<String> {
    Ok(serde_json::to_string(&route)?)
}

fn close(ws: &WebSocket, end: End) -> Result<()> {
    let (code, reason) = end.close();
    ws.close(Some(code), Some(reason))
}

impl DurableObject for ForwardingObject {
    fn new(state: State, env: Env) -> Self {
        Self { state, env }
    }

    async fn fetch(&self, mut request: Request) -> Result<Response> {
        match request.path().as_str() {
            LIST => {
                let mut live = Live::default();
                for raw in self.state.as_raw().get_websockets()? {
                    let ws = WebSocket::from(raw);
                    if let Some(attached) = ws.deserialize_attachment::<Attached>()? {
                        if self.is_current(&ws, &attached)? {
                            live.active.push(attached.socket);
                        }
                    } else if ws.as_ref().ready_state() == 1
                        && let Some(tag) = self
                            .state
                            .as_raw()
                            .get_tags(ws.as_ref())?
                            .first()
                            .and_then(JsValue::as_string)
                    {
                        live.opening.push(serde_json::from_str(&tag)?);
                    }
                }
                Response::from_json(&live)
            }
            RETIRE => {
                for retired in request.json::<Vec<Retire>>().await? {
                    if let Some(ws) = self.find(&tag(retired.route)?)? {
                        self.finish(&ws, retired.end, false)?;
                    }
                }
                Response::empty()
            }
            _ => self.admit(request).await,
        }
    }

    async fn websocket_message(
        &self,
        ws: WebSocket,
        message: WebSocketIncomingMessage,
    ) -> Result<()> {
        let Some(mut source) = self.current(&ws)? else {
            return Ok(());
        };
        source.received = now()?;
        ws.serialize_attachment(&source)?;
        let transfer = match message {
            WebSocketIncomingMessage::String(text) if text == PING => {
                return ws.send_with_str(PONG);
            }
            WebSocketIncomingMessage::Binary(bytes) => {
                source.socket.transfer(Bytes::from(bytes)).ok()
            }
            WebSocketIncomingMessage::String(_) => None,
        };
        let (route, bytes) = match transfer {
            Some(Transfer::ToDevice(route, data)) => (route, Ok(data)),
            Some(Transfer::Close(route, reason)) => (route, Err(reason)),
            Some(Transfer::ToMachine(data)) => (source.socket.listener, Ok(data)),
            None => return self.finish(&ws, End::Closed, true),
        };
        if let Some((recipient, target)) = self.active(route)?
            && target.socket.listener == source.socket.listener
            && target.socket.pair.listener() != source.socket.pair.listener()
        {
            return match bytes {
                Ok(frame) => self.send(&recipient, frame),
                Err(end) => self.finish(&recipient, end, true),
            };
        }
        if !source.socket.pair.listener() {
            self.finish(&ws, End::Closed, true)?;
        }
        Ok(())
    }

    async fn websocket_close(
        &self,
        ws: WebSocket,
        _code: usize,
        _reason: String,
        _was_clean: bool,
    ) -> Result<()> {
        self.finish(&ws, End::Closed, true)
    }

    async fn websocket_error(&self, ws: WebSocket, _error: Error) -> Result<()> {
        self.finish(&ws, End::Closed, true)
    }
}

impl ForwardingObject {
    async fn admit(&self, request: Request) -> Result<Response> {
        let protocol = request.headers().get(PROTOCOL)?.ok_or(Error::BadEncoding)?;
        let data = request
            .headers()
            .get(PLACEMENT)?
            .ok_or(Error::BadEncoding)?;
        let placement = Placement::decode(data.as_bytes())?;
        if placement.listener != placement.route && self.active(placement.listener)?.is_none() {
            return Response::try_from(axum::response::IntoResponse::into_response(
                crate::server::router::ControlPlaneRefusal::MachineUnreachable,
            ));
        }
        let socket = WebSocketPair::new()?;
        let mut response = Response::from_websocket(socket.client)?;
        response.headers_mut().set(PROTOCOL, RELAY_SUBPROTOCOL)?;
        let ws = socket.server;
        let tags = vec![JsValue::from(tag(placement.route)?)];
        let state = self.state.as_raw();
        if state.get_websocket_auto_response()?.is_none() {
            state.set_websocket_auto_response(&WebSocketRequestResponsePair::new(PING, PONG)?)?;
        }
        state.accept_websocket_with_tags(ws.as_ref(), tags)?;
        // The provisional socket can be retired by route while admission is in flight.
        // No frames can leave it until the final recheck succeeds.
        let result = self
            .commit(&request.path(), &protocol, &data, &ws, response)
            .await;
        if !matches!(&result, Ok(answer) if answer.status_code() == 101) {
            self.disconnect(Disconnect {
                user: placement.user,
                route: placement.route,
            });
            self.finish(&ws, End::Closed, false)?;
        }
        result
    }

    async fn commit(
        &self,
        path: &str,
        protocol: &str,
        data: &str,
        ws: &WebSocket,
        response: Response,
    ) -> Result<Response> {
        let mut commit = handshake(path, Method::Post, protocol)?;
        commit.headers_mut()?.set(PLACEMENT, data)?;
        let mut answer = account_stub(&self.env)?.fetch_with_request(commit).await?;
        if answer.status_code() != 200 {
            return Ok(answer);
        }
        let socket = answer.json::<Connection>().await?;
        let attachment = Attached {
            socket,
            received: now()?,
        };
        if ws.as_ref().ready_state() != 1 || ws.serialize_attachment(&attachment).is_err() {
            return Err(Error::BadEncoding);
        }
        if !attachment.socket.pair.listener() {
            let Some((machine, _)) = self.active(attachment.socket.listener)? else {
                return Err(Error::BadEncoding);
            };
            self.send(
                &machine,
                attachment
                    .socket
                    .announcement(true)
                    .map_err(|_| Error::BadEncoding)?,
            )?;
        }
        Ok(response)
    }

    fn find(&self, tag: &str) -> Result<Option<WebSocket>> {
        Ok(self
            .state
            .as_raw()
            .get_websockets_with_tag(tag)?
            .into_iter()
            .find(|ws| ws.ready_state() == 1)
            .map(WebSocket::from))
    }

    fn active(&self, route: Route) -> Result<Option<(WebSocket, Attached)>> {
        let Some(ws) = self.find(&tag(route)?)? else {
            return Ok(None);
        };
        Ok(self.current(&ws)?.map(|attached| (ws, attached)))
    }

    /// No alarm or separate heartbeat. A ping answered by the runtime while the object
    /// slept is as recent as any message handled here.
    fn current(&self, ws: &WebSocket) -> Result<Option<Attached>> {
        let Some(attached) = ws.deserialize_attachment::<Attached>()? else {
            return Ok(None);
        };
        Ok(self.is_current(ws, &attached)?.then_some(attached))
    }

    // Closing an expired socket can leave it in the runtime's open set until the close
    // handshake finishes. It must never be mistaken for an admission still in progress.
    fn is_current(&self, ws: &WebSocket, attached: &Attached) -> Result<bool> {
        let state = self.state.as_raw().unchecked_ref::<AutoResponseState>();
        let replied = state
            .last_reply(ws.as_ref().as_ref())?
            .map(|time| Date::from(time).as_millis());
        let last = replied.map_or(attached.received, |at| at.max(attached.received));
        if ws.as_ref().ready_state() != 1 || now()?.saturating_sub(last) >= SILENCE_SECONDS * 1000 {
            self.finish(ws, End::Closed, true)?;
            return Ok(false);
        }
        Ok(true)
    }

    fn send(&self, ws: &WebSocket, frame: Bytes) -> Result<()> {
        // Never accumulate an application backlog. Respect a runtime queue limit or refusal.
        if ws.as_ref().buffered_amount() > 512 * 1024 || ws.send_with_bytes(frame).is_err() {
            self.finish(ws, End::Overloaded, true)?;
        }
        Ok(())
    }

    fn finish(&self, ws: &WebSocket, end: End, report: bool) -> Result<()> {
        let attached = ws.deserialize_attachment::<Attached>()?;
        let cleared = ws.serialize_attachment(Option::<Attached>::None);
        let closed = close(ws, end);
        if let Some(Attached { socket, .. }) = attached {
            if report {
                self.disconnect(Disconnect {
                    user: socket.user.clone(),
                    route: socket.route,
                });
            }
            if !socket.pair.listener()
                && let Some((machine, _)) = self.active(socket.listener)?
            {
                self.send(
                    &machine,
                    socket.announcement(false).map_err(|_| Error::BadEncoding)?,
                )?;
            }
        }
        cleared.and(closed)
    }

    fn disconnect(&self, change: Disconnect) {
        let env = self.env.clone();
        self.state.wait_until(async move {
            let result = async {
                account_stub(&env)?
                    .fetch_with_request(post(DROP, &change)?)
                    .await
            }
            .await;
            if !matches!(result, Ok(answer) if answer.status_code() == 200) {
                worker::console_error!("account did not confirm a relay disconnect");
            }
        });
    }
}
