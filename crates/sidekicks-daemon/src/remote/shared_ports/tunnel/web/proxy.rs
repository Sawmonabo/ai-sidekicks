//! A single HTTP exchange through the approved loopback dial. Hyper streams the
//! two bodies with backpressure. Only an accepted WebSocket takes over both sockets.

use std::sync::Arc;

use axum::body::Body;
use hyper::body::Incoming;
use hyper::client::conn::http1;
use hyper::header::{self, HeaderMap, HeaderName, HeaderValue};
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use sidekicks_contracts::preview::port::PORT_TUNNEL_WINDOW;
use tokio::sync::oneshot;

use super::{COOKIE, SharedPort, SharedPorts, empty};

/// Require origin-form, the exact HTTPS host and a matching origin for writes
/// and WebSocket upgrades. A navigation (including the initial redirect) may arrive
/// from the web client. A sibling port is same-site but a different origin.
pub(super) fn addressed_to(request: &Request<Incoming>, host: &str) -> bool {
    let headers = request.headers();
    let uri = request.uri();
    if request.method() == Method::CONNECT
        || uri.authority().is_some()
        || uri.scheme().is_some()
        || !uri.path().starts_with('/')
        || unique(headers, header::HOST) != Some(host)
    {
        return false;
    }
    let upgrading = headers.contains_key(header::UPGRADE);
    if upgrading && (request.method() != Method::GET || !websocket(headers)) {
        return false;
    }
    if headers.contains_key(header::ORIGIN) {
        return unique(headers, header::ORIGIN)
            .is_some_and(|value| value.strip_prefix("https://") == Some(host));
    }
    !upgrading
        && (request.method() == Method::GET || request.method() == Method::HEAD)
        && (headers
            .get("sec-fetch-site")
            .is_none_or(|site| site == "same-origin" || site == "none")
            || headers
                .get("sec-fetch-mode")
                .is_some_and(|mode| mode == "navigate"))
}

fn unique(headers: &HeaderMap, name: HeaderName) -> Option<&str> {
    let mut values = headers.get_all(name).iter();
    let value = values.next()?.to_str().ok()?;
    values.next().is_none().then_some(value)
}

fn websocket(headers: &HeaderMap) -> bool {
    unique(headers, header::UPGRADE).is_some_and(|value| value.eq_ignore_ascii_case("websocket"))
        && headers.get_all(header::CONNECTION).iter().any(|value| {
            value.to_str().is_ok_and(|list| {
                list.split(',')
                    .any(|word| word.trim().eq_ignore_ascii_case("upgrade"))
            })
        })
}

/// Remove the bearer from every Cookie field. Reject an ambiguous session
/// instead of guessing which one a server would read first.
pub(super) fn take_cookie(headers: &mut HeaderMap) -> Option<String> {
    let mut access = None;
    let mut application = Vec::new();
    for line in headers.get_all(header::COOKIE) {
        for pair in line.to_str().ok()?.split(';').map(str::trim) {
            if pair.is_empty() {
                continue;
            }
            let (name, value) = pair.split_once('=')?;
            if name.trim().eq_ignore_ascii_case(COOKIE) {
                if name != COOKIE || access.is_some() {
                    return None;
                }
                access = Some(value.to_owned());
            } else {
                application.push(pair);
            }
        }
    }
    let rest = application.join("; ");
    headers.remove(header::COOKIE);
    if !rest.is_empty() {
        let mut value = HeaderValue::from_str(&rest).ok()?;
        value.set_sensitive(true);
        headers.insert(header::COOKIE, value);
    }
    access
}

// Regenerate framing and the two upgrade headers. Connection may name more
// fields that belong only to one hop.
fn prepare(headers: &mut HeaderMap, upgrade: bool) {
    let hop: Vec<_> = headers
        .get_all(header::CONNECTION)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .filter_map(|name| HeaderName::from_bytes(name.trim().as_bytes()).ok())
        .collect();
    for name in hop {
        headers.remove(name);
    }
    for name in [
        header::CONNECTION,
        header::TRANSFER_ENCODING,
        header::TRAILER,
        header::TE,
        header::UPGRADE,
        header::PROXY_AUTHENTICATE,
        header::PROXY_AUTHORIZATION,
        HeaderName::from_static("proxy-connection"),
        HeaderName::from_static("keep-alive"),
    ] {
        headers.remove(name);
    }
    if upgrade {
        headers.insert(header::CONNECTION, HeaderValue::from_static("upgrade"));
        headers.insert(header::UPGRADE, HeaderValue::from_static("websocket"));
    } else {
        headers.insert(header::CONNECTION, HeaderValue::from_static("close"));
    }
}

fn upstream(headers: &mut HeaderMap, port: u16, upgrade: bool) {
    let origin = headers.contains_key(header::ORIGIN);
    prepare(headers, upgrade);
    for name in [
        "referer",
        "forwarded",
        "x-forwarded-host",
        "x-forwarded-proto",
        "x-forwarded-for",
        "x-forwarded-port",
    ] {
        headers.remove(name);
    }
    let local = format!("localhost:{port}");
    headers.insert(
        header::HOST,
        HeaderValue::from_str(&local).expect("localhost and a port"),
    );
    if origin {
        headers.insert(
            header::ORIGIN,
            HeaderValue::from_str(&format!("http://{local}")).expect("the loopback origin"),
        );
    }
}

fn downstream(headers: &mut HeaderMap, upgrade: bool) {
    prepare(headers, upgrade);
    // The application can set its own cookies, never the machine's. Do not
    // allow a port to plant a domain cookie on its siblings or the relay.
    let keep: Vec<_> = headers
        .get_all(header::SET_COOKIE)
        .iter()
        .filter(|value| {
            value.to_str().is_ok_and(|line| {
                let mut fields = line.split(';');
                fields
                    .next()
                    .and_then(|first| first.split_once('='))
                    .is_some_and(|(name, _)| !name.trim().eq_ignore_ascii_case(COOKIE))
                    && !fields.any(|field| {
                        field
                            .split_once('=')
                            .is_some_and(|(name, _)| name.trim().eq_ignore_ascii_case("domain"))
                    })
            })
        })
        .cloned()
        .collect();
    headers.remove(header::SET_COOKIE);
    for value in keep {
        headers.append(header::SET_COOKIE, value);
    }
}

pub(super) async fn forward(
    ports: &SharedPorts,
    shared: &Arc<SharedPort>,
    mut request: Request<Incoming>,
    reply: oneshot::Sender<Response<Body>>,
) -> hyper::Result<()> {
    let Ok(connection) = ports.connect_loopback(shared).await else {
        let _sent = reply.send(empty(StatusCode::BAD_GATEWAY));
        return Ok(());
    };
    let (stream, _closed) = connection.into_parts();
    let Ok((mut sender, driver)) = http1::Builder::new()
        .max_buf_size(PORT_TUNNEL_WINDOW)
        .handshake(TokioIo::new(stream))
        .await
    else {
        let _sent = reply.send(empty(StatusCode::BAD_GATEWAY));
        return Ok(());
    };
    let upgrade = request.headers().contains_key(header::UPGRADE);
    let browser = upgrade.then(|| hyper::upgrade::on(&mut request));
    upstream(request.headers_mut(), shared.port.get(), upgrade);

    let exchange = async move {
        let result = sender.send_request(request).await;
        drop(sender);
        let Ok(mut response) = result else {
            let _sent = reply.send(empty(StatusCode::BAD_GATEWAY));
            return;
        };
        let switching = response.status() == StatusCode::SWITCHING_PROTOCOLS;
        if switching && (!upgrade || !websocket(response.headers())) {
            let _sent = reply.send(empty(StatusCode::BAD_GATEWAY));
            return;
        }
        let server = switching.then(|| hyper::upgrade::on(&mut response));
        downstream(response.headers_mut(), switching);
        if reply.send(response.map(Body::new)).is_ok()
            && let (Some(browser), Some(server)) = (browser, server)
            && let Ok((browser, server)) = tokio::try_join!(browser, server)
        {
            let _end = tokio::io::copy_bidirectional(
                &mut TokioIo::new(browser),
                &mut TokioIo::new(server),
            )
            .await;
        }
    };
    // A transport error before headers is reported by send_request. Once the
    // response starts the body or upgrade owns any later transport error.
    let (_drained, ()) = tokio::join!(driver.with_upgrades(), exchange);
    Ok(())
}
