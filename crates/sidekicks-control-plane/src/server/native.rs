//! The self-hosted relay's startup and HTTP edge. Only this process opens its account file.

use std::io::{self, Write as _};
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::extract::{ConnectInfo, Request, State};
use axum::http::StatusCode;
use axum::middleware::{Next, from_fn_with_state};
use axum::response::Response;
use clap::Parser as _;
use sidekicks_platforms::{BackupRequest, StopRequest};
use tokio::net::{TcpListener, UdpSocket};

use self::banner::Binds;
use self::config::{Action, Arguments, Deployment, Edge};
use self::passkeys::{CommunityList, Verifier};
use self::volume::Volume;
use super::router::{RequestId, SourceAddress, build_router};
use crate::account::{AccountRoutes, Sockets, build_account_router, build_stateless_routers};
use crate::rate_limit::enforcement_pipeline::AccountFileAdmission;
use crate::rate_limit::limiter::read_wall_clock;

mod banner;
mod config;
mod database;
mod dns;
mod front;
mod passkeys;
mod source_limit;
mod stun;
mod volume;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

/// Perform an offline command or serve the configured listener. Fail before accepting any
/// requests on invalid configuration, a missing ceremony, or an unreadable account file.
pub fn run() -> Result<()> {
    let arguments = Arguments::parse();
    tracing_subscriber::fmt()
        .with_writer(io::stderr)
        .try_init()?;
    if let Some(action) = arguments.action {
        let volume = Volume::open()?;
        match action {
            Action::FirstRun => volume.ensure_initialized(true)?,
            Action::Restore => {
                volume.ensure_initialized(false)?;
                database::restore(&volume)?;
                writeln!(
                    io::stdout().lock(),
                    "Restored with Remote Control off. Sign in again. Check the saved passkeys and devices before enabling access. Changes after the backup are absent."
                )?;
            }
        }
        return Ok(());
    }

    let config = Deployment::read(&arguments)?;
    let volume = Arc::new(Volume::open()?);
    volume.ensure_initialized(false)?;
    let settings = volume.settings(&config)?;
    let store = Arc::new(Mutex::new(database::open(&volume)?));
    let admission = AccountFileAdmission::new(Arc::clone(&store), read_wall_clock);
    let mut stateless = build_stateless_routers(|name| config.public_setting(name));
    stateless.push(super::web::routes(Ok(settings.origin.clone())));
    let routes = AccountRoutes::new(
        Arc::clone(&store),
        Verifier,
        CommunityList,
        Ok(settings),
        read_wall_clock,
    )
    .with_delegated_zone(config.dns_bind().is_some());
    let sockets = routes.sockets();
    let router = build_router(build_account_router(routes, admission), stateless)
        .layer(from_fn_with_state(config.proxy(), identify));
    // Drop the runtime, including any blocking tasks still finishing, before the volume lock.
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()?;
    runtime.block_on(serve(router, config, store, sockets, &volume))
}

type Store = Arc<Mutex<rusqlite::Connection>>;

async fn serve(
    router: Router,
    config: Deployment,
    store: Store,
    sockets: Sockets<Store>,
    volume: &Arc<Volume>,
) -> Result<()> {
    let mut stop = StopRequest::listen()?;
    let backups = BackupRequest::listen()?;
    let listener = TcpListener::bind(config.bind).await?;
    let stun = UdpSocket::bind(config.stun).await?;
    let front = match &config.edge {
        Edge::Caddy { bind, target, .. } => Some((TcpListener::bind(*bind).await?, *target)),
        Edge::Local | Edge::Insecure => None,
    };
    let dns = dns::bind(&config, store).await?;
    let binds = Binds {
        relay: listener.local_addr()?,
        stun: stun.local_addr()?,
        sni: front
            .as_ref()
            .map(|(listener, _)| listener.local_addr())
            .transpose()?,
        dns: config.dns_bind(),
    };
    let hostname = config.host.clone();
    let serve_front = async move {
        let Some((listener, target)) = front else {
            return std::future::pending().await;
        };
        front::serve(listener, hostname, target, sockets).await
    };
    // If the certificate needs to be issued first, leave DNS and the TLS front running
    // while waiting for its public leaf. No account requests enter until then.
    let http = async {
        banner::announce(config, binds, Arc::clone(volume)).await?;
        axum::serve(
            listener,
            router.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await?;
        Ok(())
    };
    tokio::select! {
        answer = http => answer,
        answer = serve_front => answer,
        answer = stun::serve(stun, source_limit::SourceLimit::default()) => answer,
        answer = dns::run(dns) => answer,
        closed = database::listen(Arc::clone(volume), backups) => closed,
        () = stop.requested() => Ok(()),
    }
}

// Trust only the last address added by the configured TLS terminator. Never use an
// unauthenticated caller's forwarding or request-id headers to count requests or log errors.
async fn identify(
    State(proxy): State<Option<IpAddr>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    mut request: Request,
    next: Next,
) -> std::result::Result<Response, StatusCode> {
    let peer = peer.ip().to_canonical();
    let source = if let Some(proxy) = proxy {
        if peer != proxy
            || request
                .headers()
                .get("x-forwarded-proto")
                .is_none_or(|value| value != "https")
        {
            return Err(StatusCode::FORBIDDEN);
        }
        let address = request
            .headers()
            .get_all("x-forwarded-for")
            .iter()
            .next_back()
            .and_then(|header| header.to_str().ok())
            .and_then(|list| list.rsplit(',').next())
            .and_then(|ip| ip.trim().parse::<IpAddr>().ok())
            .ok_or(StatusCode::BAD_REQUEST)?;
        if let Some(id) = request
            .headers()
            .get("x-request-id")
            .and_then(|value| value.to_str().ok())
            .filter(|id| {
                !id.is_empty()
                    && id.len() <= 128
                    && id
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
            })
            .map(str::to_owned)
        {
            request.extensions_mut().insert(RequestId(id));
        }
        address.to_canonical()
    } else {
        peer
    };
    request
        .extensions_mut()
        .insert(SourceAddress(source.to_string()));
    Ok(next.run(request).await)
}
