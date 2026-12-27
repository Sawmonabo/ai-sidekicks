//! The relay supplies an opaque stream and a port, never an HTTP identity.
//! Only a linked device can mint a ticket, and only this machine reads it.

use std::num::NonZeroU16;
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use hyper::body::Incoming;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Method, Request, Response, StatusCode, header};
use hyper_util::rt::{TokioIo, TokioTimer};
use rustls::ServerConfig;
use rustls::sign::SingleCertAndKey;
use secrecy::ExposeSecret as _;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::preview::port::{
    PORT_TUNNEL_WINDOW, PREVIEW_PORT_TICKET_PATH, PreviewPortTicketIssueRequest,
    PreviewPortTicketIssueResponse,
};
use sidekicks_contracts::relay::negotiation::RELAY_UPGRADE_SECONDS;
use sidekicks_contracts::web_address::HttpsAddress;
use sidekicks_contracts::wire::integer::Port;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_ipc::registry::{CallOrigin, HandlerError};
use sidekicks_std::mutex_lock::lock;
use tokio::io::DuplexStream;
use tokio::sync::{mpsc, oneshot};
use tokio_rustls::TlsAcceptor;

use super::super::SharedPort;
use super::{Authority, PortCertificate, Registration, SharedPorts, closed, port_not_shared};

mod proxy;
mod tickets;
pub(super) use tickets::Tickets;

const OPEN_WAIT: Duration = Duration::from_secs(RELAY_UPGRADE_SECONDS);
const COOKIE: &str = "__Host-sidekicks-port";

impl SharedPorts {
    pub(super) fn issue_ticket(
        &self,
        request: PreviewPortTicketIssueRequest,
        origin: &CallOrigin,
    ) -> Result<PreviewPortTicketIssueResponse, HandlerError> {
        if !matches!(origin, CallOrigin::ForwardedDevice { .. }) {
            return Err(DomainError::new(
                "Open this port from a linked device.",
                RefusalCode::AuthCallerRefused,
            )
            .into());
        }
        let PreviewPortTicketIssueRequest { port, path } = request;
        let registration = lock(&self.tunnels.active).upgrade().ok_or_else(closed)?;
        let _hold = registration.grant.hold().ok_or_else(closed)?;
        let authority = registration.authority(origin)?;
        let shared = self.share(port).ok_or_else(|| port_not_shared(port))?;
        let certificate = registration.web_certificate().ok_or_else(|| {
            DomainError::new(
                "The web address for this port isn’t available.",
                RefusalCode::PreviewPortUnreachable,
            )
        })?;
        let number = NonZeroU16::new(port.get()).expect("a port is nonzero");
        let host = certificate.zone.port_host(number);
        let token = registration
            .tickets
            .issue(&shared, &host, authority, path)?;
        let address = HttpsAddress::new(&format!(
            "https://{host}{PREVIEW_PORT_TICKET_PATH}{}",
            token.expose_secret()
        ))
        .expect("a validated zone and hex ticket form an HTTPS address");
        Ok(PreviewPortTicketIssueResponse { address })
    }

    /// Terminate one browser connection within the current listening grant. A port
    /// removed while the handshake is in flight cannot be replaced under this route.
    pub(crate) async fn serve_web(self: Arc<Self>, port: NonZeroU16, stream: DuplexStream) {
        let Some(registration) = lock(&self.tunnels.active).upgrade() else {
            return;
        };
        let Some(_hold) = registration.grant.hold() else {
            return;
        };
        let Some(certificate) = registration.web_certificate() else {
            return;
        };
        let shared = self.share(Port::new(port.get()).expect("a nonzero TCP port"));
        let ended = async {
            if let Some(share) = &shared {
                share.closed.cancelled().await;
            } else {
                std::future::pending::<()>().await;
            }
        };
        tokio::select! {
            biased;
            () = registration.stop.cancelled() => {}
            () = ended => {}
            () = registration.serve(&self, shared.as_ref(), stream, port, certificate) => {}
        }
    }
}

impl Registration {
    fn web_certificate(&self) -> Option<PortCertificate> {
        self.certificate
            .borrow()
            .as_ref()
            .filter(|cert| cert.is_valid())
            .cloned()
    }

    async fn serve(
        &self,
        ports: &SharedPorts,
        share: Option<&Arc<SharedPort>>,
        stream: DuplexStream,
        port: NonZeroU16,
        certificate: PortCertificate,
    ) {
        let host = certificate.zone.port_host(port);
        let Ok(builder) = ServerConfig::builder_with_provider(Arc::new(
            rustls::crypto::aws_lc_rs::default_provider(),
        ))
        .with_protocol_versions(&[&rustls::version::TLS13]) else {
            return;
        };
        let resolver = SingleCertAndKey::from(Arc::clone(&certificate.key));
        let config = builder
            .with_no_client_auth()
            .with_cert_resolver(Arc::new(resolver));
        let acceptor = TlsAcceptor::from(Arc::new(config));
        let Ok(Ok(tls)) = tokio::time::timeout(OPEN_WAIT, acceptor.accept(stream)).await else {
            return;
        };
        let named = tls.get_ref().1.server_name() == Some(host.as_str());

        // One request per connection. Keep both drivers and any upgrade inside
        // this task so cancellation drops both sockets, even under backpressure.
        let (offer, mut receive) = mpsc::channel(1);
        let service = service_fn(move |request| {
            let (reply, answer) = oneshot::channel::<Response<Body>>();
            let _sent = offer.try_send((request, reply));
            answer
        });
        let server = http1::Builder::new()
            .timer(TokioTimer::new())
            .header_read_timeout(OPEN_WAIT)
            .max_buf_size(PORT_TUNNEL_WINDOW)
            .serve_connection(TokioIo::new(tls), service)
            .with_upgrades();
        tokio::pin!(server);
        let Some((mut request, reply)) = (tokio::select! {
            _ = &mut server => return,
            request = receive.recv() => request,
        }) else {
            return;
        };
        drop(receive);
        let access = share
            .filter(|_| {
                named
                    && certificate.is_valid()
                    && self
                        .web_certificate()
                        .is_some_and(|current| current.zone.name() == certificate.zone.name())
                    && proxy::addressed_to(&request, &host)
            })
            .and_then(|share| self.admit(share, &host, &mut request));
        match access {
            Some(Access::Forward(shared, authority)) => {
                let Ok(_slot) = self.reserve(authority.peer.id()) else {
                    let _sent = reply.send(empty(StatusCode::SERVICE_UNAVAILABLE));
                    let _ended = server.await;
                    return;
                };
                tokio::select! {
                    biased;
                    () = authority.revoked() => {}
                    _ = async {
                        tokio::try_join!(server, proxy::forward(ports, shared, request, reply))
                    } => {}
                }
            }
            answer => {
                let response = if let Some(Access::Redeemed(response)) = answer {
                    response
                } else {
                    empty(StatusCode::NOT_FOUND)
                };
                let _sent = reply.send(response);
                let _ended = server.await;
            }
        }
    }

    fn admit<'a>(
        &self,
        shared: &'a Arc<SharedPort>,
        host: &str,
        request: &mut Request<Incoming>,
    ) -> Option<Access<'a>> {
        if let Some(ticket) = request.uri().path().strip_prefix(PREVIEW_PORT_TICKET_PATH) {
            if request.method() != Method::GET || request.uri().query().is_some() {
                return None;
            }
            let (token, path) = self.tickets.redeem(shared, host, ticket)?;
            let mut response = empty(StatusCode::SEE_OTHER);
            let headers = response.headers_mut();
            // Always prefix the verified origin, even for a path beginning with two slashes.
            let origin = url::Url::parse(&format!("https://{host}")).ok()?;
            let path = path.as_ref().map_or("/", |path| path.as_str());
            let address = url::Url::parse(&format!("https://{host}{path}")).ok()?;
            if origin.origin() != address.origin() {
                return None;
            }
            let mut destination = header::HeaderValue::from_str(address.as_str()).ok()?;
            destination.set_sensitive(true);
            headers.insert(header::LOCATION, destination);
            headers.insert(
                header::REFERRER_POLICY,
                header::HeaderValue::from_static("no-referrer"),
            );
            let mut cookie = header::HeaderValue::from_str(&format!(
                "{COOKIE}={}; Secure; HttpOnly; SameSite=Lax; Path=/",
                token.expose_secret()
            ))
            .ok()?;
            cookie.set_sensitive(true);
            headers.insert(header::SET_COOKIE, cookie);
            return Some(Access::Redeemed(response));
        }
        let cookie = proxy::take_cookie(request.headers_mut())?;
        let authority = self.tickets.authorize(shared, host, &cookie)?;
        Some(Access::Forward(shared, authority))
    }
}

enum Access<'a> {
    Redeemed(Response<Body>),
    Forward(&'a Arc<SharedPort>, Authority),
}

fn empty(status: StatusCode) -> Response<Body> {
    let mut response = Response::new(Body::empty());
    *response.status_mut() = status;
    response.headers_mut().insert(
        header::CONNECTION,
        header::HeaderValue::from_static("close"),
    );
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        header::HeaderValue::from_static("no-store"),
    );
    response
}
